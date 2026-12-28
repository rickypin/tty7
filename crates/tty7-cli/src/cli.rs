use clap::{ArgGroup, Args, Parser, Subcommand};
use tty7_core::core::bots::BotId;

use crate::address::given;

#[derive(Debug, Parser)]
#[command(
    name = "tty7",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("TTY7_COMMIT"), ")"),
    about = "A terminal workbench, from the command line",
    long_about = "One name, three artifacts: this CLI, the tty7 GUI (tty7-app), and\n\
                  tty7-server.\n\n\
                  The GUI and this CLI are both clients of the server on each machine —\n\
                  neither needs the other to be running. This CLI is built for coding\n\
                  agents: every verb is non-interactive, and --json makes the output\n\
                  machine-readable.\n\n\
                  An agent reaches the server through this binary, not through a wire\n\
                  protocol of its own. Inside a tty7 shell, $TTY7_CONFIG_DIR points at\n\
                  the server, and $TTY7_PANE / $TTY7_WS let the address-taking verbs run\n\
                  with no address given. With -m they need one: both are of this machine."
)]
pub struct Cli {
    #[arg(
        short = 'm',
        long,
        global = true,
        value_name = "MACHINE",
        value_parser = given,
        help = "Route to that machine over the local server's existing link"
    )]
    pub machine: Option<String>,

    #[arg(
        long,
        global = true,
        help = "Machine-readable output, one JSON object per command"
    )]
    pub json: bool,

    #[arg(short, long, global = true, help = "Quiet mode: no output on success")]
    pub quiet: bool,

    #[arg(
        value_name = "PATH",
        help = "Launch or activate the GUI, opening a new tab at PATH if given"
    )]
    pub path: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(about = "This machine on one screen (= tty7 ws ls)")]
    Ls,

    #[command(about = "Start a pane running a command, stream it, pass through the exit code")]
    Run(RunArgs),

    #[command(about = "Create a workspace and its first tab, print the id")]
    New {
        #[arg(value_name = "PATH", value_parser = given)]
        path: Option<String>,
        #[arg(
            long,
            help = "Also open a window on it, if a GUI is running on this machine"
        )]
        open: bool,
    },

    #[command(about = "Split a pane (= tty7 pane split)")]
    Split(SplitArgs),

    // The key list is built from the table it is a list *of*, rather than
    // written out here: a hand-copied vocabulary drifts the first time a key
    // is added, and this is the text a caller reaches for to learn the names.
    #[command(
        about = "Type text into a pane — from an argument, --stdin or --from-file — or send \
                 it keystrokes with --key",
        long_about = crate::keys::send_long_help()
    )]
    Send(SendArgs),

    // `run` is the other half of this pair, and the split is docker's: `run`
    // makes a new place for a command, `exec` uses one that already exists.
    // Not a flag on `run` — that verb execs an argv in a fresh pty, while this
    // types a line into a shell that is already sitting at its prompt, and
    // none of `run`'s flags (`--keep`, `--cwd`, `--ws`) mean anything here.
    #[command(
        about = "Run a command line in an existing pane's shell, wait for its prompt to \
                 come back, print what the command printed, and exit with its exit code",
        long_about = "Run a command line in an existing pane's shell, wait for its prompt to \
                      come back, print what the command printed, and exit with its exit code.\n\n\
                      The line is typed at the shell's prompt, exactly as `send … --enter` \
                      would, so it runs with that shell's cwd, environment and history. The \
                      pane's shell integration is what says where the command's output starts \
                      and ends and what its exit code was: a pane with none (no OSC 133 prompt \
                      marks yet) is refused rather than waited on, and so is a pane that is not \
                      at a prompt. The output is what the pane printed between the command \
                      starting and the prompt coming back, replayed through a terminal to \
                      text the way `capture --plain` does — or as raw bytes with `--raw`.\n\n\
                      A line the shell never runs — an unclosed quote waiting on a continuation \
                      prompt — has no end to wait for; pass --timeout in anything unattended."
    )]
    Exec(ExecArgs),

    #[command(
        about = "Print a pane's output — as text with `--plain`, otherwise with its ANSI \
                 escapes intact, decoded as UTF-8 (invalid bytes become U+FFFD): the \
                 newest scrollback segment by default"
    )]
    Capture(CaptureArgs),

    #[command(about = "Processes and listening ports inside a pane")]
    Procs {
        #[arg(value_name = "%PANE", value_parser = given)]
        target: Option<String>,
    },

    #[command(about = "Every agent on this machine: running, waiting for a reply, idle")]
    Agents,

    #[command(
        subcommand,
        about = "Virtual agent sessions: report, inspect, log, and dismiss them"
    )]
    AgentSession(AgentSessionCmd),

    #[command(
        about = "Wrap a headless command as a virtual agent session, transparently: \
                 stdout/stderr and exit status pass through"
    )]
    Trace(TraceArgs),

    #[command(
        about = "Block until a pane's agent needs input, finishes its turn, or the pane \
                 exits — the orchestration primitive: `tty7 wait %3 && tty7 capture %3 --plain`"
    )]
    Wait(WaitArgs),

    #[command(about = "Stream server events, one per line (NDJSON with --json)")]
    Events,

    #[command(about = "Server health at a glance (= tty7 server status)")]
    Status,

    #[command(
        about = "Check this install: socket, dialect, config, versions, agent hooks, links, \
                 context"
    )]
    Doctor,

    #[command(
        subcommand,
        about = "Standing bots: a program of yours that runs by itself says here what the \
                 user should know",
        long_about = "Standing bots: a program of yours that runs by itself says here what \
                      the user should know.\n\n\
                      What it says is kept in files under this machine's config directory, and \
                      shown in the sidebar of every tty7 window that is on this machine. No \
                      server has to be running. A bot needs three of these: `report` to say \
                      something, `done` when a question or a problem is over, and `state` to \
                      say that it is alive. It exits 0 once it is on disk, 1 if that is not \
                      certain, and 2 if the call would fail again as it is."
    )]
    Bot(BotCmd),

    #[command(
        subcommand,
        about = "Workspaces: the named trees of tabs and panes the server keeps alive"
    )]
    Ws(WsCmd),

    #[command(subcommand, about = "Tabs within a workspace (@N addresses)")]
    Tab(TabCmd),

    #[command(subcommand, about = "Panes: the terminals themselves (%N addresses)")]
    Pane(PaneCmd),

    #[command(
        subcommand,
        about = "Git worktrees tty7 makes: one per task, set up and handed to an agent"
    )]
    Worktree(WorktreeCmd),

    #[command(
        subcommand,
        about = "Machines: this one plus every remote the server has a link to"
    )]
    Machine(MachineCmd),

    #[command(subcommand, about = "The tty7-server process on this machine")]
    Server(ServerCmd),
}

#[derive(Debug, Subcommand)]
pub enum BotCmd {
    #[command(about = "Say something to the user; again with the same --key replaces it")]
    Report(BotReportArgs),

    #[command(about = "End a question or a problem, by its --key")]
    Done(BotDoneArgs),

    #[command(about = "Say that the bot is alive, and what it does next")]
    State(BotStateArgs),

    #[command(
        about = "What the user has said to the bot, until it is acknowledged",
        long_about = "What the user has said to the bot, and which buttons they pressed. \
                      Each comes again with every call until `ack`, so note it down before \
                      that. The user can say something to a bot once it has called this."
    )]
    Inbox {
        #[arg(value_name = "BOT")]
        bot: BotId,

        #[arg(
            long,
            help = "Go on, and print each as it comes: a line of JSON for each, with or \
                    without --json"
        )]
        follow: bool,
    },

    #[command(about = "Acknowledge what `inbox` gave: it does not come again")]
    Ack {
        #[arg(value_name = "BOT")]
        bot: BotId,

        #[arg(
            value_name = "ID",
            required = true,
            help = "Its id, as `inbox` gave it"
        )]
        ids: Vec<String>,
    },

    #[command(about = "Every bot on this machine")]
    Ls,

    #[command(about = "One bot and what it said")]
    Show {
        #[arg(value_name = "BOT")]
        bot: BotId,
    },

    #[command(about = "Forget a bot, with all that it said. The bot itself goes on running")]
    Rm {
        #[arg(value_name = "BOT")]
        bot: BotId,
    },
}

#[derive(Debug, Args)]
pub struct BotReportArgs {
    #[arg(
        value_name = "BOT",
        help = "Its id: lowercase letters, digits, '-' and '_', the first a letter or a \
                digit. The first call with a new one makes the bot"
    )]
    pub bot: BotId,

    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        required_unless_present = "stdin_json",
        help = "What it has to say"
    )]
    pub text: Option<String>,

    #[arg(
        long,
        value_enum,
        default_value_t = BotKindArg::Tell,
        help = "What it wants of the user by it"
    )]
    pub kind: BotKindArg,

    #[arg(
        long,
        value_name = "KEY",
        allow_hyphen_values = true,
        help = "The bot's own name for this message. While one with this key is there and not \
                done, it is replaced; the same words again change nothing. A question or a \
                problem needs one, to be ended by"
    )]
    pub key: Option<String>,

    #[arg(
        long = "option",
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "An answer to suggest, with --kind ask: a button for the user. Repeat for more"
    )]
    pub options: Vec<String>,

    #[arg(
        long = "fact",
        value_name = "LABEL=VALUE",
        allow_hyphen_values = true,
        help = "What is so, as a line of its own under the text. Repeat for more"
    )]
    pub facts: Vec<String>,

    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "What the bot makes of it, shown apart from the facts"
    )]
    pub advice: Option<String>,

    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "What made the bot say this"
    )]
    pub because: Option<String>,

    #[arg(
        long = "ref",
        value_name = "REF",
        allow_hyphen_values = true,
        help = "What this is about, by a name for the state it is in, such as a hash. The \
                answer brings it back, and tells what the user had before them"
    )]
    pub reference: Option<String>,

    #[arg(
        long,
        conflicts_with_all = [
            "text", "kind", "key", "options", "facts", "advice", "because", "reference"
        ],
        help = "Read it from stdin instead, as one JSON object: text, kind, key, options, \
                facts, advice, because, ref. Other users of the machine can see a command \
                line, but not this"
    )]
    pub stdin_json: bool,
}

#[derive(Debug, Args)]
pub struct BotDoneArgs {
    #[arg(value_name = "BOT")]
    pub bot: BotId,

    #[arg(
        long,
        value_name = "KEY",
        allow_hyphen_values = true,
        required_unless_present = "stdin_json",
        help = "The --key that it was reported with"
    )]
    pub key: Option<String>,

    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "How it ended"
    )]
    pub outcome: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["key", "outcome"],
        help = "Read them from stdin instead, as one JSON object: key, outcome"
    )]
    pub stdin_json: bool,
}

#[derive(Debug, Args)]
pub struct BotStateArgs {
    #[arg(value_name = "BOT")]
    pub bot: BotId,

    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "What it does next, and when: the line under its name. \"\" takes it away"
    )]
    pub next: Option<String>,

    #[arg(
        long,
        value_name = "NAME",
        allow_hyphen_values = true,
        help = "What the user calls it"
    )]
    pub name: Option<String>,

    #[arg(
        long,
        value_name = "URL",
        help = "Where it can be seen in a browser. \"\" takes it away"
    )]
    pub url: Option<String>,

    #[arg(
        long,
        value_name = "TIME",
        help = "Count it as lost after this long without a call: 90m, 26h, 2d. 0 for never, \
                which it is until this is given"
    )]
    pub stale_after: Option<String>,

    #[arg(
        long,
        value_name = "BOOL",
        help = "Whether it holds back for now. The user can pause a bot once it has said this, \
                with either"
    )]
    pub paused: Option<bool>,

    #[arg(
        long,
        conflicts_with_all = ["next", "name", "url", "stale_after", "paused"],
        help = "Read them from stdin instead, as one JSON object: next, name, url, stale_after, \
                paused, and rules, for which there is no option"
    )]
    pub stdin_json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum BotKindArg {
    /// For the user to know. Nothing pops up
    Tell,
    /// It needs an answer. Stays open until `done`
    Ask,
    /// Something is broken. Stays open until `done`
    Problem,
    /// Its answer to what the user said
    Reply,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[arg(long, help = "Keep the pane after the command exits")]
    pub keep: bool,

    #[arg(long, value_name = "DIR", help = "Working directory for the command", value_parser = given)]
    pub cwd: Option<String>,

    #[arg(
        long,
        value_name = "WORKSPACE",
        value_parser = given,
        help = "Sets the pane's TTY7_WS and, with --keep, the workspace the kept pane is \
                filed into; defaults to $TTY7_WS inside a tty7 shell, but not with -m"
    )]
    pub ws: Option<String>,

    #[arg(
        last = true,
        required = true,
        value_name = "CMD",
        help = "The command, after `--`: tty7 run -- cargo test"
    )]
    pub cmd: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[arg(
        value_name = "%PANE",
        value_parser = given,
        help = "Pane whose shell runs the command; defaults to $TTY7_PANE inside a tty7 shell, \
                but not with -m"
    )]
    pub target: Option<String>,

    #[arg(
        long,
        value_name = "SECS",
        help = "Give up after this many seconds, with exit code 124; the command is left \
                running in the pane"
    )]
    pub timeout: Option<u64>,

    // Text is the default here, unlike `capture`: what a caller of this verb
    // wants is the answer, and the raw bytes between the marks are not only
    // the command's — zsh draws its PROMPT_SP (the `%` that marks a missing
    // newline, then a row of spaces and a CR) *before* its precmd hooks run,
    // so before the `D` mark. Replayed through a grid that erases itself, as
    // it does on screen; left raw it is a line of noise after every command.
    #[arg(
        long,
        help = "Print the output as the pane received it, escapes intact, instead of \
                replaying it through a terminal to text (the `capture` default)"
    )]
    pub raw: bool,

    // Joined with spaces and handed to the pane's shell as one line, which is
    // what separates this from `run`: `tty7 exec %3 -- 'make && ls'` means the
    // shell's `&&`, where `run` would look for a program called `make && ls`.
    #[arg(
        last = true,
        required = true,
        value_name = "CMD",
        help = "The command line, after `--`: tty7 exec %3 -- cargo test"
    )]
    pub cmd: Vec<String>,
}

/// `nan` and `inf` read as numbers too. The server clamps a ratio that is out
/// of range, but these are no share at all.
fn finite(s: &str) -> Result<f32, String> {
    match s.parse::<f32>() {
        Ok(ratio) if ratio.is_finite() => Ok(ratio),
        Ok(_) => Err("not a finite number".into()),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(Debug, Args)]
#[command(group = ArgGroup::new("axis").required(true))]
pub struct SplitArgs {
    #[arg(
        value_name = "%PANE",
        value_parser = given,
        help = "Pane to split; defaults to $TTY7_PANE inside a tty7 shell, but not with -m"
    )]
    pub target: Option<String>,

    // Spelled out, with the one-letter forms kept as aliases: `--h` alone reads
    // like a typo for `-h`, and scripts written against it keep working.
    #[arg(
        long = "horizontal",
        visible_alias = "h",
        group = "axis",
        help = "Side by side: the new pane goes to the right"
    )]
    pub horizontal: bool,

    #[arg(
        long = "vertical",
        visible_alias = "v",
        group = "axis",
        help = "Stacked: the new pane goes below"
    )]
    pub vertical: bool,

    #[arg(
        long,
        default_value_t = 0.5,
        value_name = "RATIO",
        value_parser = finite,
        help = "Share kept by the existing pane"
    )]
    pub ratio: f32,
}

#[derive(Debug, Args)]
pub struct SendArgs {
    #[arg(value_name = "%PANE|TEXT")]
    pub first: Option<String>,

    #[arg(value_name = "TEXT")]
    pub second: Option<String>,

    #[arg(
        long,
        help = "Press Enter after the text, or on its own when there is none \
                (= --key enter)"
    )]
    pub enter: bool,

    // Text covers "type this command"; it cannot express the keystrokes a pane
    // asks for once something is already running — the arrow keys a permission
    // prompt is answered with, the Escape that closes a TUI, the Ctrl-C that
    // stops a runaway build. Repeatable, and delivered in the order given.
    #[arg(
        long = "key",
        value_name = "KEY",
        value_parser = crate::keys::parse,
        help = "Send a keystroke instead of text; repeat for a sequence \
                (C-c, escape, up, enter, …). See `tty7 send --help`"
    )]
    pub keys: Vec<crate::keys::Key>,

    // The other place the text can come from. A secret in an argument is in
    // this process's command line, where every local user can read it in
    // `ps`, and in the caller's own shell history; reading it from a pipe or a
    // file keeps it out of both. The bytes go to the pty exactly as read.
    #[arg(
        long,
        conflicts_with_all = ["from_file", "second"],
        help = "Send what stdin holds, byte for byte, instead of TEXT — keeps a secret \
                out of `ps` and your shell history"
    )]
    pub stdin: bool,

    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "second",
        help = "Send the file's contents, byte for byte, instead of TEXT"
    )]
    pub from_file: Option<std::path::PathBuf>,

    #[arg(
        long,
        help = "Send the text as a paste, the way the GUI pastes: framed in bracketed \
                paste when the pane has switched it on, so the lines of a multi-line text \
                arrive as text rather than each running on its own"
    )]
    pub paste: bool,

    // For a program that found the pane by its session a moment ago. By now the
    // agent may have ended, and its shell would run the text; or it may have
    // asked something, and Enter would answer that. Only the server can look right
    // before it types.
    #[arg(
        long,
        value_name = "ID",
        value_parser = given,
        help = "Send only while the agent in the pane is in the session with this id (see \
                `tty7 agents --json`) and does not wait for an answer. Exits 3 if nothing \
                was sent, and 1 if some of it was, or may have been"
    )]
    pub if_session: Option<String>,
}

/// One resting place a `wait` can end on. Three ontologies meet here, which is
/// why the list is longer than the agent ladder: `Idle`/`Working`/`Waiting`/
/// `Done` are the agent status the server keeps from hook events, `NoAgent`
/// and `Free` describe the pane itself, and `Exit` is the pane being gone.
///
/// `NoAgent` exists because the alternative was worse: a pane with nothing
/// reporting used to read as `idle`, so `--until idle` answered "yes, done"
/// about a shell that was midway through a build. Saying "no agent is
/// reporting here" is both true and the thing a caller needs in order to
/// switch to `Free`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum WaitState {
    Idle,
    Working,
    Waiting,
    Done,
    /// Nothing is reporting agent status in this pane — a plain shell, or an
    /// agent whose hooks are not installed. Watch `Free` for those.
    #[value(name = "no-agent")]
    NoAgent,
    /// The pane is back to its bare shell: the foreground command has exited.
    /// Costs one extra request per poll, so it is only checked when asked for.
    Free,
    Exit,
    /// Freeness could not be determined for this pane at all — the usual cause
    /// is a remote or SSH pane whose far shell sends no prompt marks, where
    /// the local process tree only describes this end of the connection.
    ///
    /// Also what a wait reports that lost its server for good, or found one it
    /// cannot tell whether it still has the pane: nothing is known then.
    ///
    /// Reported, never awaited: `#[value(skip)]` keeps it out of `--until`,
    /// because "wait until I cannot tell" is not a thing to wait for. It
    /// exists so `--json` has a `status` to name an outcome that says nothing
    /// about the pane.
    #[value(skip)]
    Unknown,
}

impl WaitState {
    /// The wire spelling: what `--until` accepts and what `--json` reports.
    /// Written out rather than derived from the variant name so renaming a
    /// variant cannot silently rewrite the JSON contract.
    pub fn name(self) -> &'static str {
        match self {
            WaitState::Idle => "idle",
            WaitState::Working => "working",
            WaitState::Waiting => "waiting",
            WaitState::Done => "done",
            WaitState::NoAgent => "no-agent",
            WaitState::Free => "free",
            WaitState::Exit => "exit",
            WaitState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    #[arg(
        value_name = "%PANE",
        value_parser = given,
        help = "Pane to watch; defaults to $TTY7_PANE inside a tty7 shell, but not with -m"
    )]
    pub target: Option<String>,

    // The default is the two states worth waking for plus the one nobody can
    // wait past: "my peer needs input", "my peer finished", "my peer died".
    // `free` is deliberately not in it — it is the answer for a pane running a
    // command rather than an agent, and it costs a second request per poll.
    #[arg(
        long,
        value_name = "STATE,…",
        value_delimiter = ',',
        default_values = ["waiting", "done", "exit"],
        help = "States that end the wait; `free` waits for a plain command to finish"
    )]
    pub until: Vec<WaitState>,

    #[arg(
        long,
        value_name = "SECS",
        help = "Give up after this many seconds, with exit code 124 (the `timeout(1)` \
                convention, so scripts can tell \"not yet\" from \"broken\")"
    )]
    pub timeout: Option<u64>,

    // The agent status the server keeps is a level, not an edge: `done` stands
    // until the next turn starts, `waiting` until the agent moves again. So a
    // wait issued right after a `send` would answer with last turn's status
    // before the agent has even read the input. `--changed` refuses the state
    // the pane was already in, which is what a delegation loop wants on every
    // round after the first.
    //
    // `free` is level-triggered the same way and needs the same guard, but a
    // shell that goes free → busy → free returns to the state it started in,
    // so comparing against a baseline would miss it. There the rule is instead
    // "we watched something run": `free` only counts once the pane has been
    // seen busy, which is exactly "the command I just sent has finished".
    #[arg(
        long,
        help = "Ignore the state the pane was already in — only wake on a state it \
                moved into after the wait began; with `free`, wait until something \
                has actually run (use this after `send`)"
    )]
    pub changed: bool,

    #[arg(
        long,
        value_name = "MS",
        default_value_t = 500,
        value_parser = clap::value_parser!(u64).range(50..=3_600_000),
        help = "Poll every this many milliseconds"
    )]
    pub interval: u64,
}

#[derive(Debug, Args)]
pub struct TraceArgs {
    #[arg(
        long,
        value_name = "NAME",
        default_value = "auto",
        help = "auto | generic | pi | claude | codex | gemini | qwen | opencode | <other \
                slug>; auto detects the wrapped command, otherwise falls back to generic"
    )]
    pub agent: String,

    #[arg(
        long,
        value_name = "NAME",
        help = "generic | pi | claude | codex | gemini | qwen | opencode; overrides the \
                adapter chosen from --agent"
    )]
    pub adapter: Option<TraceAdapterArg>,

    #[arg(
        long = "name",
        visible_alias = "title",
        value_name = "TITLE",
        help = "Human title for the session"
    )]
    pub name: Option<String>,

    #[arg(
        long,
        value_name = "REF",
        value_parser = given,
        help = "Parent: %N or N for a pane, or an agent-session UUID"
    )]
    pub parent: Option<String>,

    #[arg(
        long,
        value_name = "UUID",
        value_parser = given,
        help = "Shorthand for a virtual-session parent"
    )]
    pub session: Option<String>,

    #[arg(
        long,
        value_name = "DIR",
        help = "Explicit project root for the session"
    )]
    pub project: Option<String>,

    #[arg(
        long = "workspace",
        visible_alias = "ws",
        value_name = "ID",
        value_parser = given,
        help = "Workspace for the session"
    )]
    pub workspace: Option<String>,

    #[arg(
        long,
        value_name = "ID",
        help = "Explicit concurrency token; defaults to a fresh per-invocation token"
    )]
    pub instance: Option<String>,

    #[arg(
        long = "external-id",
        value_name = "ID",
        help = "Native host session id"
    )]
    pub external_id: Option<String>,

    #[arg(
        long = "external-sub-id",
        value_name = "ID",
        help = "Native host subagent id"
    )]
    pub external_sub_id: Option<String>,

    #[arg(long, help = "Mark the session resumable")]
    pub resumable: bool,

    #[arg(
        last = true,
        required = true,
        value_name = "CMD",
        help = "The command to wrap, after `--`: tty7 trace -- pi -p --mode json ..."
    )]
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TraceAdapterArg {
    Generic,
    Pi,
    Claude,
    Codex,
    Gemini,
    Qwen,
    #[value(name = "opencode")]
    OpenCode,
}

#[derive(Debug, Subcommand)]
pub enum AgentSessionCmd {
    #[command(about = "Start (or reattach) a virtual agent session and print its id")]
    Start(AgentSessionStartArgs),

    #[command(about = "Report one normalized event for a virtual agent session")]
    Event(AgentSessionEventArgs),

    #[command(about = "Report the end of a virtual agent session")]
    End(AgentSessionEndArgs),

    #[command(about = "List virtual agent sessions from the machine tree")]
    Ls(AgentSessionLsArgs),

    #[command(about = "Show one virtual agent session")]
    Show(AgentSessionShowArgs),

    #[command(about = "Read one virtual agent session's in-memory event log or local history")]
    Log(AgentSessionLogArgs),

    #[command(about = "Open a new real pane that resumes a resumable virtual session")]
    Resume(AgentSessionActionArgs),

    #[command(about = "Open a new real pane that forks a resumable virtual session")]
    Fork(AgentSessionActionArgs),

    #[command(about = "Dismiss an ended or lost virtual agent session")]
    Dismiss(AgentSessionDismissArgs),

    #[command(about = "Queue raw text for a virtual session's host input channel")]
    Input(AgentSessionInputArgs),

    #[command(about = "Read the queued/accepted/expired state of submitted input")]
    InputStatus(AgentSessionInputStatusArgs),
}

#[derive(Debug, Args)]
pub struct AgentSessionStartArgs {
    #[arg(
        long,
        value_name = "SLUG",
        help = "Agent key (aliases normalize canonically)"
    )]
    pub agent: String,

    #[arg(
        long = "name",
        visible_alias = "title",
        value_name = "TITLE",
        help = "Human title for the session"
    )]
    pub name: Option<String>,

    #[arg(
        long,
        value_name = "REF",
        value_parser = given,
        help = "Parent: %N or N for a pane, or an agent-session UUID"
    )]
    pub parent: Option<String>,

    #[arg(
        long,
        value_name = "UUID",
        value_parser = given,
        help = "Shorthand for a virtual-session parent"
    )]
    pub session: Option<String>,

    #[arg(
        long,
        value_name = "DIR",
        help = "Explicit project root for the session"
    )]
    pub project: Option<String>,

    #[arg(
        long = "workspace",
        visible_alias = "ws",
        value_name = "ID",
        value_parser = given,
        help = "Workspace for the session"
    )]
    pub workspace: Option<String>,

    #[arg(long, value_name = "DIR", help = "Working directory to record")]
    pub cwd: Option<String>,

    #[arg(
        long = "external-id",
        value_name = "ID",
        help = "Native host session id"
    )]
    pub external_id: Option<String>,

    #[arg(
        long = "external-sub-id",
        value_name = "ID",
        help = "Native host subagent id"
    )]
    pub external_sub_id: Option<String>,

    #[arg(long, value_name = "ID", help = "Explicit concurrency token")]
    pub instance: Option<String>,

    #[arg(long, help = "Mark the session resumable")]
    pub resumable: bool,

    #[arg(
        long = "reported-by",
        value_name = "SOURCE",
        help = "trace | hook | explicit (default explicit)"
    )]
    pub reported_by: Option<ReportedByArg>,
}

#[derive(Debug, Args)]
pub struct AgentSessionEventArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,

    #[arg(value_name = "KIND")]
    pub kind: AgentSessionEventArg,

    #[arg(long, value_name = "TEXT", help = "Prompt or reply text")]
    pub text: Option<String>,

    #[arg(long, value_name = "PHASE", help = "Activity phase: start | end")]
    pub phase: Option<ActivityPhaseArg>,

    #[arg(long, value_name = "NAME", help = "Activity tool name")]
    pub tool: Option<String>,

    #[arg(long, value_name = "TEXT", help = "Activity or waiting summary")]
    pub summary: Option<String>,

    #[arg(
        long = "waiting-kind",
        value_name = "KIND",
        help = "permission | question | input | other"
    )]
    pub waiting_kind: Option<WaitingKindArg>,

    #[arg(long = "request-id", value_name = "ID", help = "Waiting request id")]
    pub request_id: Option<String>,

    #[arg(long, value_name = "TEXT", help = "Error message")]
    pub message: Option<String>,

    #[arg(long, value_name = "OUTCOME", help = "End outcome (default unknown)")]
    pub outcome: Option<OutcomeArg>,
}

#[derive(Debug, Args)]
pub struct AgentSessionEndArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,

    #[arg(long, value_name = "OUTCOME", help = "End outcome (default unknown)")]
    pub outcome: Option<OutcomeArg>,

    #[arg(
        long,
        value_name = "TEXT",
        help = "Optional error message recorded before End"
    )]
    pub message: Option<String>,
}

#[derive(Debug, Args)]
pub struct AgentSessionLsArgs {
    #[arg(
        long = "workspace",
        visible_alias = "ws",
        value_name = "ID",
        value_parser = given,
        help = "Only sessions in this workspace"
    )]
    pub workspace: Option<String>,
}

#[derive(Debug, Args)]
pub struct AgentSessionShowArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,
}

#[derive(Debug, Args)]
pub struct AgentSessionLogArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,

    #[arg(
        long,
        value_name = "N",
        help = "Newest N entries (1..=200); all when omitted"
    )]
    pub limit: Option<u32>,

    #[arg(
        long,
        visible_alias = "history",
        help = "Read the bounded local history file instead of the daemon's in-memory ring"
    )]
    pub local: bool,
}

#[derive(Debug, Args)]
pub struct AgentSessionActionArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,
}

#[derive(Debug, Args)]
pub struct AgentSessionDismissArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,
}

#[derive(Debug, Args)]
pub struct AgentSessionInputArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,

    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help = "Raw text to queue; reads stdin when omitted"
    )]
    pub text: Option<String>,
}

#[derive(Debug, Args)]
pub struct AgentSessionInputStatusArgs {
    #[arg(value_name = "ID", value_parser = given)]
    pub id: String,

    #[arg(value_name = "MESSAGE_ID", value_parser = given)]
    pub message_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AgentSessionEventArg {
    Start,
    Prompt,
    Activity,
    Waiting,
    Reply,
    #[value(name = "turn-done")]
    TurnDone,
    Error,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ActivityPhaseArg {
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum WaitingKindArg {
    Permission,
    Question,
    Input,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutcomeArg {
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ReportedByArg {
    Trace,
    Hook,
    Explicit,
}

#[derive(Debug, Args)]
pub struct CaptureArgs {
    #[arg(
        value_name = "%PANE",
        value_parser = given,
        help = "Pane to read; defaults to $TTY7_PANE inside a tty7 shell, but not with -m"
    )]
    pub target: Option<String>,

    #[arg(
        long,
        help = "Print the whole scrollback ring; the ring splits into segments on resize, \
                and without this flag only the last segment is printed (for a \
                never-resized pane the two are identical)"
    )]
    pub scrollback: bool,

    #[arg(
        long,
        help = "Replay the output through a terminal and print the resulting text: no \
                escapes, wrapped lines rejoined, overwrites and cursor moves applied"
    )]
    pub plain: bool,

    // "How did the last command end?" is the common question, and answering it
    // meant `| tail -n 5` — a pipe that only exists to throw most of the answer
    // away, and one more thing a script has to have on PATH (Windows does not).
    // The trim is the last thing that happens, after `--plain` has decided what
    // a line even is: a wrapped line is one line to the grid and three to a
    // byte counter, so trimming earlier would answer a different question than
    // the one the flag composes with.
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Keep only the last N lines of the answer, the way `tail -n N` would"
    )]
    pub tail: Option<u64>,
}

#[derive(Debug, Subcommand)]
pub enum WsCmd {
    #[command(about = "Every workspace on this machine")]
    Ls,

    #[command(about = "One workspace as a tree: tabs, splits, panes")]
    Tree {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: Option<String>,
    },

    #[command(about = "Create an empty workspace")]
    New {
        #[arg(value_name = "NAME")]
        name: Option<String>,
    },

    #[command(about = "Name or rename a workspace")]
    Rename {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: String,
        #[arg(value_name = "NAME")]
        name: String,
    },

    #[command(about = "End the shells, keep the layout (not implemented yet)")]
    Stop {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: String,
    },

    #[command(about = "Delete the workspace and hang up its panes")]
    Rm {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: String,
    },

    // Hidden and refused. They stay for the scripts that still call them,
    // which are better told why than given a usage error.
    #[command(
        hide = true,
        about = "Refused: a command cannot hold a workspace; open it in a tty7 window"
    )]
    Attach {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: String,
    },

    #[command(
        hide = true,
        about = "Refused: only the client that has a workspace can let go of it"
    )]
    Detach {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum TabCmd {
    #[command(about = "Tabs of a workspace")]
    Ls {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: Option<String>,
    },

    #[command(about = "Add a tab with a fresh shell, or around a pane already running")]
    New {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: Option<String>,
        #[arg(
            long,
            value_name = "DIR",
            value_parser = given,
            help = "Working directory for the tab's shell"
        )]
        cwd: Option<String>,

        // The recovery half of `pane ls --all`. Until this existed, a pane that
        // came out from under its tab — an interrupted `run`, or a client that
        // closed tabs whose shells were still alive (#716) — could only be
        // listed and killed. The shell is fine; it just has no tab, and
        // `TabCreate` has always been able to take an existing pane id.
        #[arg(
            long,
            value_name = "%PANE",
            value_parser = given,
            help = "Re-home a pane that is already running instead of spawning a shell — \
                    for the orphans `tty7 pane ls --all` lists. Defaults the workspace to \
                    the one the pane was spawned for"
        )]
        pane: Option<String>,
    },

    #[command(about = "Close a tab and every pane in it")]
    Close {
        #[arg(value_name = "@TAB", value_parser = given)]
        tab: String,
    },

    #[command(about = "Name or rename a tab")]
    Rename {
        #[arg(value_name = "@TAB", value_parser = given)]
        tab: String,
        #[arg(value_name = "NAME")]
        name: String,
    },

    #[command(about = "Move a tab to another position in its workspace")]
    Move {
        #[arg(value_name = "@TAB", value_parser = given)]
        tab: String,
        #[arg(value_name = "INDEX")]
        index: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorktreeCmd {
    #[command(
        about = "Create a worktree under <repo>/.tty7/worktrees, open a tab there, and run \
                 .tty7/setup then the agent in it; print the path",
        long_about = "Create a worktree under <repo>/.tty7/worktrees, open a tab there, and \
                      run .tty7/setup then the agent in it; print the path.\n\n\
                      Gitignored files listed in .worktreeinclude are copied over first \
                      (copy-on-write where the filesystem can). The setup script gets \
                      TTY7_ROOT_PATH, TTY7_WORKTREE_PATH, TTY7_WORKTREE_NAME and TTY7_PORT, \
                      the first of ten ports this worktree has to itself."
    )]
    New {
        #[arg(
            value_name = "NAME",
            help = "Directory name (default: a fresh two-word name)"
        )]
        name: Option<String>,
        #[arg(long, value_name = "BRANCH", help = "Branch to create (default: NAME)")]
        branch: Option<String>,
        #[arg(
            long,
            value_name = "REF",
            value_parser = given,
            help = "Start point (default: the remote's default branch, fetched first)"
        )]
        from: Option<String>,
        #[arg(
            long,
            value_name = "AGENT",
            help = "Agent to start after setup: claude, codex, …"
        )]
        agent: Option<String>,
        #[arg(
            long,
            value_name = "TEXT",
            requires = "agent",
            help = "The agent's first message (claude, codex, gemini and pi take one)"
        )]
        task: Option<String>,
        #[arg(long, help = "Do not run .tty7/setup")]
        no_setup: bool,
        #[arg(
            long,
            value_name = "WORKSPACE",
            value_parser = given,
            help = "Workspace for the tab (default: this one)"
        )]
        ws: Option<String>,
        #[arg(
            long,
            value_name = "DIR",
            help = "Repository to branch (default: the current directory)"
        )]
        repo: Option<std::path::PathBuf>,
    },

    #[command(about = "Checkouts of the repository here; tty7's are marked")]
    Ls {
        #[arg(
            long,
            value_name = "DIR",
            help = "Repository (default: the current directory)"
        )]
        repo: Option<std::path::PathBuf>,
    },

    #[command(
        about = "Remove a tty7 worktree and its branch if merged; its last state, except for \
                 files git ignores, stays in a ref under refs/tty7/trash, which it prints. \
                 If that fails, a worktree with work that is nowhere else is kept"
    )]
    Rm {
        #[arg(value_name = "NAME|PATH", value_parser = given)]
        target: String,
        #[arg(
            long,
            help = "Remove even with uncommitted changes (they are still snapshotted)"
        )]
        force: bool,
        #[arg(long, help = "Close the panes still working in it first")]
        close_panes: bool,
        #[arg(
            long,
            value_name = "DIR",
            help = "Repository (default: the current directory)"
        )]
        repo: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PaneCmd {
    #[command(about = "Panes of a workspace, or of the whole machine")]
    Ls {
        #[arg(value_name = "WORKSPACE", value_parser = given)]
        ws: Option<String>,

        #[arg(
            long,
            conflicts_with = "ws",
            help = "Every pane the server runs, including ones no workspace holds \
                    (an interrupted `run` leaves those behind)"
        )]
        all: bool,
    },

    #[command(about = "Split a pane in two")]
    Split(SplitArgs),

    #[command(about = "Close panes; their shells are hung up")]
    Close {
        #[arg(
            value_name = "%PANE",
            value_parser = given,
            help = "Panes to close; defaults to $TTY7_PANE, but not with -m"
        )]
        targets: Vec<String>,

        // `pane ls --all` has been able to *show* the panes an interrupted
        // `run` leaves behind for a while, and the only way to act on that was
        // to read ids off the table and close them one at a time. The CLI
        // creates these; it should be able to clear them.
        #[arg(
            long,
            conflicts_with = "targets",
            help = "Close every pane no workspace holds — what an interrupted `run` \
                    leaves behind. Lists them; pass --json for the ids"
        )]
        orphans: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum MachineCmd {
    #[command(about = "This machine and every linked remote")]
    Ls,

    #[command(about = "Open a link to a machine from an SSH profile (not implemented yet)")]
    Connect {
        #[arg(value_name = "PROFILE")]
        profile: String,
    },

    #[command(about = "Drop the link; the remote server keeps running (not implemented yet)")]
    Disconnect {
        #[arg(value_name = "MACHINE", value_parser = given)]
        machine: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ServerCmd {
    #[command(about = "Start the server on this machine; one already there is left running")]
    Start,

    #[command(about = "Stop the server; sessions end")]
    Stop,

    #[command(about = "Restart in place; sessions keep running (--hard: stop, then start)")]
    Restart {
        #[arg(long, help = "Stop, then start — every session ends")]
        hard: bool,
    },

    #[command(about = "Version, uptime, panes, links")]
    Status,

    #[command(about = "Tail the server log")]
    Logs,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("this invocation is part of the documented grammar")
    }

    #[test]
    fn bare_tty7_is_the_gui_launcher() {
        let cli = parse(&["tty7"]);
        assert!(cli.command.is_none(), "no subcommand means launch the GUI");
        assert!(cli.path.is_none());
    }

    #[test]
    fn a_path_that_is_not_a_verb_still_launches_the_gui() {
        let cli = parse(&["tty7", "C:\\Users\\me\\proj"]);
        assert!(cli.command.is_none());
        assert_eq!(
            cli.path.as_deref(),
            Some(std::path::Path::new("C:\\Users\\me\\proj"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_gui_path_preserves_native_windows_arguments() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        let native_path =
            OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, 0xD800, b'x' as u16]);
        let cli = Cli::try_parse_from([OsString::from("tty7"), native_path.clone()])
            .expect("PathBuf arguments accept native Windows strings");

        assert_eq!(cli.path, Some(std::path::PathBuf::from(native_path)));
    }

    #[test]
    fn every_top_level_verb_parses() {
        assert!(matches!(parse(&["tty7", "ls"]).command, Some(Command::Ls)));
        assert!(matches!(
            parse(&["tty7", "new"]).command,
            Some(Command::New { path: None, .. })
        ));
        assert!(matches!(
            parse(&["tty7", "new", "C:\\proj"]).command,
            Some(Command::New { path: Some(p), .. }) if p == "C:\\proj"
        ));
        assert!(matches!(
            parse(&["tty7", "agents"]).command,
            Some(Command::Agents)
        ));
        assert!(matches!(
            parse(&["tty7", "bot", "show", "bills"]).command,
            Some(Command::Bot(BotCmd::Show { bot })) if bot.as_str() == "bills"
        ));
        assert!(matches!(
            parse(&["tty7", "events"]).command,
            Some(Command::Events)
        ));
        assert!(matches!(
            parse(&["tty7", "status"]).command,
            Some(Command::Status)
        ));
        assert!(matches!(
            parse(&["tty7", "doctor"]).command,
            Some(Command::Doctor)
        ));
        assert!(matches!(
            parse(&["tty7", "procs", "%3"]).command,
            Some(Command::Procs { target: Some(t) }) if t == "%3"
        ));
    }

    #[test]
    fn run_takes_the_command_after_a_double_dash() {
        let cli = parse(&["tty7", "run", "--", "cargo", "test", "--keep"]);
        let Some(Command::Run(args)) = cli.command else {
            panic!("run did not parse");
        };
        assert_eq!(args.cmd, vec!["cargo", "test", "--keep"]);
        assert!(
            !args.keep,
            "--keep after -- belongs to the child, not to tty7"
        );

        let cli = parse(&["tty7", "run", "--keep", "--cwd", "C:\\proj", "--", "make"]);
        let Some(Command::Run(args)) = cli.command else {
            panic!("run did not parse");
        };
        assert!(args.keep);
        assert_eq!(args.cwd.as_deref(), Some("C:\\proj"));
        assert_eq!(args.cmd, vec!["make"]);
    }

    #[test]
    fn run_without_a_command_is_a_usage_error() {
        let err = Cli::try_parse_from(["tty7", "run"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn split_requires_exactly_one_axis() {
        let cli = parse(&["tty7", "split", "--v"]);
        let Some(Command::Split(args)) = cli.command else {
            panic!("split did not parse");
        };
        assert!(args.vertical && !args.horizontal);
        assert!(args.target.is_none(), "the pane comes from $TTY7_PANE");
        assert_eq!(args.ratio, 0.5);

        let cli = parse(&["tty7", "pane", "split", "%42", "--h", "--ratio", "0.3"]);
        let Some(Command::Pane(PaneCmd::Split(args))) = cli.command else {
            panic!("pane split did not parse");
        };
        assert!(args.horizontal);
        assert_eq!(args.target.as_deref(), Some("%42"));
        assert_eq!(args.ratio, 0.3);

        let err = Cli::try_parse_from(["tty7", "split", "%1"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::MissingRequiredArgument,
            "an axis must be chosen"
        );
        let err = Cli::try_parse_from(["tty7", "split", "--h", "--v"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::ArgumentConflict,
            "the two axes exclude each other"
        );
    }

    #[test]
    fn send_takes_an_optional_address_then_text() {
        let cli = parse(&["tty7", "send", "%42", "make -j8", "--enter"]);
        let Some(Command::Send(args)) = cli.command else {
            panic!("send did not parse");
        };
        assert_eq!(args.first.as_deref(), Some("%42"));
        assert_eq!(args.second.as_deref(), Some("make -j8"));
        assert!(args.enter);

        let cli = parse(&["tty7", "send", "make -j8"]);
        let Some(Command::Send(args)) = cli.command else {
            panic!("send did not parse");
        };
        assert_eq!(args.first.as_deref(), Some("make -j8"));
        assert!(args.second.is_none());
    }

    /// `--key` is the reason TEXT became optional: `send %42 --key C-c` has an
    /// address and no text, which every other shape would read as a mistake.
    #[test]
    fn send_accepts_keys_with_or_without_text() {
        let cli = parse(&["tty7", "send", "%42", "--key", "C-c"]);
        let Some(Command::Send(args)) = cli.command else {
            panic!("send did not parse");
        };
        assert_eq!(args.first.as_deref(), Some("%42"));
        assert!(args.second.is_none());
        assert_eq!(args.keys.len(), 1);
        assert_eq!(args.keys[0].bytes, vec![0x03]);

        // A sequence keeps the order it was written in — that is the whole
        // point for a menu that has to be walked down and then confirmed.
        let cli = parse(&["tty7", "send", "--key", "down", "--key", "enter"]);
        let Some(Command::Send(args)) = cli.command else {
            panic!("send did not parse");
        };
        assert!(args.first.is_none(), "the pane comes from $TTY7_PANE");
        let names: Vec<&str> = args.keys.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, vec!["down", "enter"]);

        // An unknown key is a usage error, caught before anything is sent —
        // half a key sequence in a live pane is worse than none.
        let err = Cli::try_parse_from(["tty7", "send", "--key", "f7"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn every_ws_verb_parses() {
        assert!(matches!(
            parse(&["tty7", "ws", "ls"]).command,
            Some(Command::Ws(WsCmd::Ls))
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "tree", "api"]).command,
            Some(Command::Ws(WsCmd::Tree { ws: Some(w) })) if w == "api"
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "new", "api"]).command,
            Some(Command::Ws(WsCmd::New { name: Some(n) })) if n == "api"
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "rename", "api", "web"]).command,
            Some(Command::Ws(WsCmd::Rename { ws, name })) if ws == "api" && name == "web"
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "stop", "api"]).command,
            Some(Command::Ws(WsCmd::Stop { ws })) if ws == "api"
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "rm", "api"]).command,
            Some(Command::Ws(WsCmd::Rm { ws })) if ws == "api"
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "attach", "api"]).command,
            Some(Command::Ws(WsCmd::Attach { ws })) if ws == "api"
        ));
        assert!(matches!(
            parse(&["tty7", "ws", "detach", "api"]).command,
            Some(Command::Ws(WsCmd::Detach { ws })) if ws == "api"
        ));
    }

    #[test]
    fn the_help_for_ws_does_not_offer_what_it_refuses() {
        use clap::CommandFactory as _;
        let mut cli = Cli::command();
        let ws = cli.find_subcommand_mut("ws").expect("the ws verbs");
        let help = ws.render_long_help().to_string();
        assert!(help.contains("rename"), "{help}");
        for verb in ["attach", "detach"] {
            assert!(!help.contains(verb), "{help}");
        }
    }

    #[test]
    fn every_tab_verb_parses() {
        assert!(matches!(
            parse(&["tty7", "tab", "ls", "api"]).command,
            Some(Command::Tab(TabCmd::Ls { ws: Some(w) })) if w == "api"
        ));
        assert!(matches!(
            parse(&["tty7", "tab", "new", "api", "--cwd", "C:\\proj"]).command,
            Some(Command::Tab(TabCmd::New { ws: Some(w), cwd: Some(c), pane: None }))
                if w == "api" && c == "C:\\proj"
        ));
        assert!(matches!(
            parse(&["tty7", "tab", "new", "--pane", "%37"]).command,
            Some(Command::Tab(TabCmd::New { ws: None, cwd: None, pane: Some(p) })) if p == "%37"
        ));
        assert!(matches!(
            parse(&["tty7", "tab", "close", "@7"]).command,
            Some(Command::Tab(TabCmd::Close { tab })) if tab == "@7"
        ));
        assert!(matches!(
            parse(&["tty7", "tab", "rename", "@7", "build"]).command,
            Some(Command::Tab(TabCmd::Rename { tab, name })) if tab == "@7" && name == "build"
        ));
        assert!(matches!(
            parse(&["tty7", "tab", "move", "@7", "0"]).command,
            Some(Command::Tab(TabCmd::Move { tab, index: 0 })) if tab == "@7"
        ));
    }

    #[test]
    fn every_pane_verb_parses() {
        assert!(matches!(
            parse(&["tty7", "pane", "ls"]).command,
            Some(Command::Pane(PaneCmd::Ls {
                ws: None,
                all: false
            }))
        ));
        assert!(matches!(
            parse(&["tty7", "pane", "close", "%9"]).command,
            Some(Command::Pane(PaneCmd::Close { targets, orphans: false })) if targets == ["%9"]
        ));
        // Several at once, because a cleanup usually has more than one thing
        // to clean up — and the whole registry with `--orphans`.
        assert!(matches!(
            parse(&["tty7", "pane", "close", "%9", "%10"]).command,
            Some(Command::Pane(PaneCmd::Close { targets, .. })) if targets == ["%9", "%10"]
        ));
        assert!(matches!(
            parse(&["tty7", "pane", "close", "--orphans"]).command,
            Some(Command::Pane(PaneCmd::Close { targets, orphans: true })) if targets.is_empty()
        ));
        // Naming panes *and* asking for every orphan is a contradiction: which
        // set did the caller mean? Refuse rather than pick one.
        let err = Cli::try_parse_from(["tty7", "pane", "close", "%9", "--orphans"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn every_machine_and_server_verb_parses() {
        assert!(matches!(
            parse(&["tty7", "machine", "ls"]).command,
            Some(Command::Machine(MachineCmd::Ls))
        ));
        assert!(matches!(
            parse(&["tty7", "machine", "connect", "devbox"]).command,
            Some(Command::Machine(MachineCmd::Connect { profile })) if profile == "devbox"
        ));
        assert!(matches!(
            parse(&["tty7", "machine", "disconnect", "devbox"]).command,
            Some(Command::Machine(MachineCmd::Disconnect { machine })) if machine == "devbox"
        ));
        for (verb, want) in [
            ("start", ServerCmd::Start),
            ("stop", ServerCmd::Stop),
            ("restart", ServerCmd::Restart { hard: false }),
            ("status", ServerCmd::Status),
            ("logs", ServerCmd::Logs),
        ] {
            let cli = parse(&["tty7", "server", verb]);
            let Some(Command::Server(got)) = cli.command else {
                panic!("server {verb} did not parse");
            };
            assert_eq!(
                std::mem::discriminant(&got),
                std::mem::discriminant(&want),
                "server {verb} parsed as the wrong verb"
            );
        }
        assert!(matches!(
            parse(&["tty7", "server", "restart", "--hard"]).command,
            Some(Command::Server(ServerCmd::Restart { hard: true }))
        ));
    }

    #[test]
    fn global_flags_are_accepted_anywhere() {
        let cli = parse(&["tty7", "-m", "devbox", "ls", "--json"]);
        assert_eq!(cli.machine.as_deref(), Some("devbox"));
        assert!(cli.json);
        assert!(matches!(cli.command, Some(Command::Ls)));

        let cli = parse(&["tty7", "ws", "ls", "-q", "-m", "devbox"]);
        assert!(cli.quiet);
        assert_eq!(cli.machine.as_deref(), Some("devbox"));

        let cli = parse(&["tty7", "capture", "%3", "--scrollback", "--json"]);
        assert!(cli.json);
        let Some(Command::Capture(args)) = cli.command else {
            panic!("capture did not parse");
        };
        assert!(args.scrollback);
        assert!(!args.plain, "raw bytes stay the default");
        assert_eq!(args.target.as_deref(), Some("%3"));
    }

    #[test]
    fn capture_plain_is_its_own_flag_and_composes_with_scrollback() {
        // The two answer different questions — how much to replay, and whether
        // to replay it through a grid — so neither implies or excludes the other.
        let Some(Command::Capture(args)) = parse(&["tty7", "capture", "--plain"]).command else {
            panic!("capture did not parse");
        };
        assert!(args.plain && !args.scrollback);
        assert!(args.target.is_none(), "the pane comes from $TTY7_PANE");

        let Some(Command::Capture(args)) =
            parse(&["tty7", "capture", "%3", "--plain", "--scrollback"]).command
        else {
            panic!("capture did not parse");
        };
        assert!(args.plain && args.scrollback);
    }

    #[test]
    fn capture_tail_takes_a_count_and_refuses_zero() {
        let Some(Command::Capture(args)) = parse(&["tty7", "capture", "%3", "--tail", "5"]).command
        else {
            panic!("capture did not parse");
        };
        assert_eq!(args.tail, Some(5));

        let Some(Command::Capture(args)) = parse(&["tty7", "capture", "%3"]).command else {
            panic!("capture did not parse");
        };
        assert_eq!(args.tail, None, "the whole answer stays the default");

        // A tail of nothing is a mistake, not a request for an empty string —
        // and it would read as a blank pane, which is the very ambiguity #841
        // is about.
        for bad in [
            vec!["tty7", "capture", "%3", "--tail", "0"],
            vec!["tty7", "capture", "%3", "--tail", "-1"],
            vec!["tty7", "capture", "%3", "--tail", "lots"],
        ] {
            let err = Cli::try_parse_from(&bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad:?} should be a usage error");
        }
    }

    #[test]
    fn usage_errors_exit_with_code_2() {
        let err = Cli::try_parse_from(["tty7", "ws", "frobnicate"]).unwrap_err();
        assert_eq!(
            err.exit_code(),
            2,
            "clap's usage-error exit code is the CLI contract"
        );
        let err = Cli::try_parse_from(["tty7", "tab", "move", "@7", "not-a-number"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn exec_takes_an_address_then_the_command_after_the_separator() {
        let Some(Command::Exec(args)) = parse(&[
            "tty7",
            "exec",
            "%3",
            "--timeout",
            "5",
            "--",
            "make",
            "--raw",
        ])
        .command
        else {
            panic!("exec did not parse");
        };
        assert_eq!(args.target.as_deref(), Some("%3"));
        assert_eq!(args.timeout, Some(5));
        assert!(!args.raw, "after `--` a flag belongs to the command");
        assert_eq!(args.cmd, ["make", "--raw"]);

        let Some(Command::Exec(args)) = parse(&["tty7", "exec", "--", "ls"]).command else {
            panic!("exec without an address did not parse");
        };
        assert_eq!(args.target, None, "the pane then comes from $TTY7_PANE");

        let err = Cli::try_parse_from(["tty7", "exec", "%3"]).unwrap_err();
        assert_eq!(err.exit_code(), 2, "a command is required");
    }

    #[test]
    fn send_reads_its_text_from_one_place() {
        let Some(Command::Send(args)) =
            parse(&["tty7", "send", "%3", "--stdin", "--paste", "--enter"]).command
        else {
            panic!("send --stdin did not parse");
        };
        assert!(args.stdin && args.paste && args.enter);
        assert_eq!(args.first.as_deref(), Some("%3"));

        for bad in [
            vec!["tty7", "send", "%3", "text", "--stdin"],
            vec!["tty7", "send", "%3", "text", "--from-file", "f"],
            vec!["tty7", "send", "%3", "--stdin", "--from-file", "f"],
        ] {
            let err = Cli::try_parse_from(&bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad:?} should be a usage error");
        }
    }

    #[test]
    fn agent_session_verbs_parse_with_their_flags_and_aliases() {
        let Some(Command::AgentSession(AgentSessionCmd::Start(start))) = parse(&[
            "tty7",
            "agent-session",
            "start",
            "--agent",
            "Claude-Code",
            "--title",
            "fix parser",
            "--parent",
            "%7",
            "--project",
            "/tmp/proj",
            "--ws",
            "api",
            "--cwd",
            "/tmp/work",
            "--external-id",
            "ext-1",
            "--external-sub-id",
            "sub-1",
            "--instance",
            "inst-1",
            "--resumable",
            "--reported-by",
            "trace",
        ])
        .command
        else {
            panic!("agent-session start did not parse");
        };
        assert_eq!(start.agent, "Claude-Code");
        assert_eq!(start.name.as_deref(), Some("fix parser"));
        assert_eq!(start.parent.as_deref(), Some("%7"));
        assert_eq!(start.project.as_deref(), Some("/tmp/proj"));
        assert_eq!(start.workspace.as_deref(), Some("api"));
        assert_eq!(start.cwd.as_deref(), Some("/tmp/work"));
        assert_eq!(start.external_id.as_deref(), Some("ext-1"));
        assert_eq!(start.external_sub_id.as_deref(), Some("sub-1"));
        assert_eq!(start.instance.as_deref(), Some("inst-1"));
        assert!(start.resumable);
        assert!(matches!(start.reported_by, Some(ReportedByArg::Trace)));

        let Some(Command::AgentSession(AgentSessionCmd::Event(event))) = parse(&[
            "tty7",
            "agent-session",
            "event",
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "waiting",
            "--waiting-kind",
            "permission",
            "--summary",
            "Bash: ls",
            "--request-id",
            "r1",
        ])
        .command
        else {
            panic!("agent-session event did not parse");
        };
        assert_eq!(event.kind, AgentSessionEventArg::Waiting);
        assert_eq!(event.waiting_kind, Some(WaitingKindArg::Permission));
        assert_eq!(event.summary.as_deref(), Some("Bash: ls"));
        assert_eq!(event.request_id.as_deref(), Some("r1"));

        let Some(Command::AgentSession(AgentSessionCmd::Event(event))) = parse(&[
            "tty7",
            "agent-session",
            "event",
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "turn-done",
        ])
        .command
        else {
            panic!("agent-session event turn-done did not parse");
        };
        assert_eq!(event.kind, AgentSessionEventArg::TurnDone);

        let Some(Command::AgentSession(AgentSessionCmd::End(end))) = parse(&[
            "tty7",
            "agent-session",
            "end",
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "--outcome",
            "cancelled",
            "--message",
            "interrupted",
        ])
        .command
        else {
            panic!("agent-session end did not parse");
        };
        assert!(matches!(end.outcome, Some(OutcomeArg::Cancelled)));
        assert_eq!(end.message.as_deref(), Some("interrupted"));

        let Some(Command::AgentSession(AgentSessionCmd::Ls(ls))) =
            parse(&["tty7", "agent-session", "ls", "--workspace", "api"]).command
        else {
            panic!("agent-session ls did not parse");
        };
        assert_eq!(ls.workspace.as_deref(), Some("api"));

        let Some(Command::AgentSession(AgentSessionCmd::Log(log))) = parse(&[
            "tty7",
            "agent-session",
            "log",
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "--limit",
            "20",
        ])
        .command
        else {
            panic!("agent-session log did not parse");
        };
        assert_eq!(log.limit, Some(20));

        assert!(matches!(
            parse(&["tty7", "agent-session", "show", "id"]).command,
            Some(Command::AgentSession(AgentSessionCmd::Show(_)))
        ));
        assert!(matches!(
            parse(&["tty7", "agent-session", "dismiss", "id"]).command,
            Some(Command::AgentSession(AgentSessionCmd::Dismiss(_)))
        ));
        for bad in [
            vec!["tty7", "agent-session", "start"],
            vec!["tty7", "agent-session", "event", "id", "bogus"],
            vec![
                "tty7",
                "agent-session",
                "start",
                "--agent",
                "x",
                "--reported-by",
                "bogus",
            ],
        ] {
            let err = Cli::try_parse_from(&bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad:?} should be a usage error");
        }
    }

    #[test]
    fn trace_takes_options_then_the_command_after_a_separator() {
        let Some(Command::Trace(trace)) = parse(&[
            "tty7",
            "trace",
            "--agent",
            "auto",
            "--adapter",
            "generic",
            "--title",
            "run it",
            "--parent",
            "%3",
            "--project",
            "/tmp/p",
            "--ws",
            "api",
            "--instance",
            "i",
            "--external-id",
            "e",
            "--external-sub-id",
            "s",
            "--resumable",
            "--",
            "pi",
            "--mode",
            "json",
        ])
        .command
        else {
            panic!("trace did not parse");
        };
        assert_eq!(trace.agent, "auto");
        assert!(matches!(trace.adapter, Some(TraceAdapterArg::Generic)));
        assert_eq!(trace.name.as_deref(), Some("run it"));
        assert_eq!(trace.parent.as_deref(), Some("%3"));
        assert_eq!(trace.project.as_deref(), Some("/tmp/p"));
        assert_eq!(trace.workspace.as_deref(), Some("api"));
        assert_eq!(trace.instance.as_deref(), Some("i"));
        assert_eq!(trace.external_id.as_deref(), Some("e"));
        assert_eq!(trace.external_sub_id.as_deref(), Some("s"));
        assert!(trace.resumable);
        assert_eq!(trace.cmd, ["pi", "--mode", "json"]);

        let Some(Command::Trace(trace)) =
            parse(&["tty7", "trace", "--", "echo", "--agent"]).command
        else {
            panic!("trace did not parse");
        };
        assert_eq!(trace.agent, "auto", "default is auto");
        assert!(trace.adapter.is_none());
        assert_eq!(
            trace.cmd,
            ["echo", "--agent"],
            "flags after `--` belong to the child"
        );

        for bad in [
            vec!["tty7", "trace"],
            vec!["tty7", "trace", "--"],
            vec!["tty7", "trace", "echo", "hi"],
            vec!["tty7", "trace", "--adapter", "bogus", "--", "echo"],
        ] {
            let err = Cli::try_parse_from(&bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad:?} should be a usage error");
        }
    }

    /// `tty7 --version` names the build, as `tty7-server --version` does:
    /// the version and the commit (`tty7_core::core::build_info`).
    #[test]
    fn the_version_names_the_commit_too() {
        let err = Cli::try_parse_from(["tty7", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        let said = err.to_string();
        let commit = said
            .trim_end()
            .strip_prefix(&format!("tty7 {} (", env!("CARGO_PKG_VERSION")))
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("not `tty7 <version> (<commit>)`: {said:?}"));
        assert_eq!(commit, env!("TTY7_COMMIT"));
    }
}

#[cfg(test)]
mod blank_tests {
    use super::Cli;
    use clap::Parser;

    /// Every place an address goes, marked `?`.
    const ADDRESSES: &[&str] = &[
        "-m ? ls",
        "ls -m ?",
        "new ?",
        "run --ws ? -- true",
        "run --cwd ? -- true",
        "exec ? -- true",
        "split ? --h",
        "pane split ? --h",
        "capture ?",
        "procs ?",
        "wait ? --until free",
        "ws tree ?",
        "ws rename ? name",
        "ws stop ?",
        "ws rm ?",
        "ws attach ?",
        "ws detach ?",
        "tab ls ?",
        "tab new ?",
        "tab new --cwd ?",
        "tab new --pane ?",
        "tab close ?",
        "tab rename ? name",
        "tab move ? 1",
        "pane ls ?",
        "pane close ?",
        "pane close %1 ?",
        "worktree new --ws ?",
        "worktree new --from ?",
        "worktree rm ?",
        "send %1 text --if-session ?",
        "agent-session start --agent claude --parent ?",
        "agent-session start --agent claude --session ?",
        "agent-session start --agent claude --workspace ?",
        "agent-session ls --workspace ?",
        "agent-session event ? start",
        "agent-session end ?",
        "agent-session show ?",
        "agent-session log ?",
        "agent-session resume ?",
        "agent-session fork ?",
        "agent-session dismiss ?",
        "agent-session input ? --text hi",
        "agent-session input-status ? message",
        "agent-session input-status id ?",
        "trace --parent ? -- true",
        "trace --session ? -- true",
        "trace --workspace ? -- true",
        "machine disconnect ?",
    ];

    fn parse(line: &str, address: &str) -> Result<Cli, clap::Error> {
        let words = line.split(' ').map(|w| if w == "?" { address } else { w });
        Cli::try_parse_from(std::iter::once("tty7").chain(words))
    }

    #[test]
    fn no_address_may_be_blank() {
        let mut taken = Vec::new();
        for line in ADDRESSES {
            for blank in ["", " "] {
                match parse(line, blank) {
                    Ok(_) => taken.push((line, blank)),
                    Err(e) => assert_eq!(e.exit_code(), 2, "{line}: {e}"),
                }
            }
        }
        assert!(taken.is_empty(), "{taken:?}");
        for line in ADDRESSES {
            if let Err(e) = parse(line, "1") {
                panic!("the table is off, {line} does not parse at all: {e}");
            }
        }
    }

    /// clap's own rule for a path, which these are.
    #[test]
    fn a_repository_is_not_the_empty_path() {
        for line in [
            "worktree new --repo ?",
            "worktree ls --repo ?",
            "worktree rm name --repo ?",
        ] {
            assert!(parse(line, "").is_err(), "{line}");
            assert!(parse(line, "dir").is_ok(), "{line}");
        }
    }

    #[test]
    fn a_ratio_is_a_finite_number() {
        for ratio in ["nan", "inf", "-inf", "1e99", "half", ""] {
            let line = ["tty7", "split", "--h", &format!("--ratio={ratio}")].map(String::from);
            assert!(Cli::try_parse_from(line).is_err(), "{ratio}");
        }
        // Out of range is the server's to clamp, as the docs say.
        assert!(parse("split --h --ratio ?", "70").is_ok());
    }
}
