//! An agent hook run inside a pane reports to the daemon over its socket, not
//! through the pane's tty — where the agent's own output can cut into it.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tty7_core::client::{PaneClient, PaneSession};
use tty7_core::core::cli_agent::AgentStatus;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tty7_core::core::cli_agent::CLIAgent;
use tty7_core::daemon::protocol::{DaemonMsg, ShellSpec, WinSize};

const READY_WITHIN: Duration = Duration::from_secs(30);
const STREAM_WITHIN: Duration = Duration::from_secs(30);

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Daemon {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7-server"));
        cmd.arg("--daemon")
            .arg("--config-dir")
            .arg(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("TTY7_DATA_DIR", dir.path())
            .env("TTY7_CONTROL_SOCK", dir.path().join("control.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(path) = std::env::var("PATH") {
            cmd.env("PATH", path);
        }
        let child = cmd.spawn().expect("start tty7-server --daemon");
        let daemon = Daemon { child, dir };
        let deadline = Instant::now() + READY_WITHIN;
        while daemon.panes().version().is_err() {
            assert!(Instant::now() < deadline, "the daemon never came up");
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    fn panes(&self) -> PaneClient {
        PaneClient::at(self.dir.path().join("daemon.sock"))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs `script` in a fresh pane of `daemon`, once this client is on it.
///
/// The daemon starts a pane's shell before it lists the pane and puts the
/// client on it. A hook that ran in between would be turned away, and the
/// status it reported could be over with the hook, and not be in what the
/// client is shown on arrival. So the script waits for a line, and the client
/// types it.
fn run_in_pane(daemon: &Daemon, script: &str) -> PaneSession {
    let shell = ShellSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("read go\n{script}")],
        args_are_tty7_defaults: false,
    };
    let size = WinSize {
        cols: 100,
        rows: 30,
        cell_w: 8,
        cell_h: 16,
    };
    let mut session = daemon
        .panes()
        .spawn(None, size, Some(shell), None, None)
        .expect("spawn the pane");
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session.input(b"\n").expect("let the script go on");
    session
}

/// What came over a pane's stream: its output as such, and the rest as text
/// for the message of a test that fails.
#[derive(Default)]
struct Seen {
    output: Vec<u8>,
    status: Option<AgentStatus>,
    others: Vec<String>,
}

impl Seen {
    fn take(&mut self, msg: DaemonMsg) {
        match msg {
            DaemonMsg::Output(bytes) | DaemonMsg::Snapshot(bytes) => self.output.extend(bytes),
            other => {
                if let DaemonMsg::AgentStatus(Some(s)) = &other {
                    self.status = Some(s.status);
                }
                self.others.push(format!("{other:?}"));
            }
        }
    }

    fn until_the_hook_ran(&mut self, session: &mut PaneSession) {
        while !self.output.windows(8).any(|w| w == b"hook_ran") {
            match session.recv() {
                Ok(msg) => self.take(msg),
                Err(e) => panic!("the pane stopped streaming: {e}; {self}"),
            }
        }
    }

    fn carries_the_sequence(&self) -> bool {
        self.output.windows(16).any(|w| w == b"tty7://cli-agent")
    }
}

impl std::fmt::Display for Seen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "output {:?}, other messages {:?}",
            String::from_utf8_lossy(&self.output),
            self.others
        )
    }
}

/// Runs the hook in a fresh pane and returns what came over the pane's stream
/// up to the hook finishing and the daemon reporting an agent status.
fn run_hook(pane_env: &str) -> Seen {
    let daemon = Daemon::start();
    let hook = PathBuf::from(env!("CARGO_BIN_EXE_tty7-server"));
    let mut session = run_in_pane(
        &daemon,
        &format!(
            "printf '%s' '{{\"session_id\":\"s-1\",\"permission_mode\":\"plan\"}}' \
             | {pane_env} '{}' agent-hook claude prompt-submit; echo hook_ran; exec cat",
            hook.display()
        ),
    );
    let mut seen = Seen::default();
    seen.until_the_hook_ran(&mut session);
    // A report over the tty is parsed off the same output, just before it.
    while seen.status.is_none() {
        match session.recv() {
            Ok(msg) => seen.take(msg),
            Err(e) => {
                seen.others.push(format!("then: {e}"));
                break;
            }
        }
    }
    let _ = session.kill();
    seen
}

#[test]
fn a_hook_reports_over_the_socket_and_leaves_the_tty_alone() {
    let seen = run_hook("");
    assert_eq!(seen.status, Some(AgentStatus::Working), "{seen}");
    assert!(
        !seen.carries_the_sequence(),
        "the report went through the tty: {seen}"
    );
}

#[test]
fn a_hook_the_daemon_turns_away_falls_back_to_the_tty() {
    // A pane id this daemon never handed out: the report is refused, and the
    // hook writes the sequence to its tty as before.
    let seen = run_hook("TTY7_PANE=999999");
    assert!(seen.carries_the_sequence(), "{seen}");
    assert_eq!(seen.status, Some(AgentStatus::Working), "{seen}");
}

#[test]
fn additive_hook_sentinels_are_accepted_without_a_tty_fallback() {
    let daemon = Daemon::start();
    let hook = PathBuf::from(env!("CARGO_BIN_EXE_tty7-server"));
    let command = format!(
        r#"H='{hook}'
printf '%s' '{{"session_id":"s-1","tool_name":"Run","tool_summary":"x"}}' | "$H" agent-hook pi tool-start
printf '%s' '{{"session_id":"s-1","tool_name":"Run","tool_summary":"x"}}' | "$H" agent-hook pi tool-end
printf '%s' '{{"session_id":"s-1","agent_id":"sub-1","agent_type":"Explore"}}' | "$H" agent-hook claude subagent-start
printf '%s' '{{"session_id":"s-1","agent_id":"sub-1","agent_type":"Explore"}}' | "$H" agent-hook claude subagent-stop
printf '%s' '{{"session_id":"s-1","kind":"confirm","tool_name":"Bash"}}' | "$H" agent-hook claude ui_prompt_start
printf '%s' '{{"session_id":"s-1","kind":"confirm"}}' | "$H" agent-hook claude ui_prompt_end
printf '%s' '{{"session_id":"s-1"}}' | "$H" agent-hook pi session_shutdown
printf '%s' '{{"session_id":"s-1"}}' | "$H" agent-hook pi future-sentinel
echo hook_ran; exec cat"#,
        hook = hook.display()
    );
    let mut session = run_in_pane(&daemon, &command);
    let mut seen = Seen::default();
    seen.until_the_hook_ran(&mut session);
    let _ = session.kill();
    assert!(
        !seen.carries_the_sequence(),
        "an additive sentinel fell back to the tty: {seen}"
    );
}

/// Types at the pane until the daemon says that `agent` runs in it: it looks
/// at what is in front only when the pane prints something, and the terminal
/// prints what is typed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn until_it_runs(session: &mut PaneSession, seen: &mut Seen, agent: CLIAgent) {
    let known = format!("{:?}", DaemonMsg::Agent(Some(agent)));
    let deadline = Instant::now() + READY_WITHIN;
    while !seen.others.contains(&known) {
        assert!(
            Instant::now() < deadline,
            "never seen to run {agent:?}: {seen}"
        );
        session.input(b".\n").expect("type at the pane");
        match session.recv() {
            Ok(msg) => seen.take(msg),
            Err(e) => panic!("the pane stopped streaming: {e}; {seen}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A `codex exec` runs its hooks itself, so its report is about the pane it
/// runs in. It was looked for by session and directory instead, and with no
/// match went to the one Codex pane there was: a review Claude had Codex do in
/// one project moved the Codex of another project into it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_codex_exec_in_one_pane_says_nothing_about_the_codex_in_another() {
    let daemon = Daemon::start();
    let hook = env!("CARGO_BIN_EXE_tty7-server");
    let script = |name: &str, body: String| {
        let path = daemon.dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        path.display().to_string()
    };
    // An agent is told by what its process is called, so these are shells and
    // a `cat` that go by an agent's name.
    let codex = script("codex-tui", "exec -a codex cat".into());
    let review = script(
        "codex-exec",
        format!(
            "printf '%s' '{{\"session_id\":\"s-review\",\"cwd\":\"/\"}}' \
             | '{hook}' agent-hook codex prompt-submit\n:\n"
        ),
    );
    let run_review = format!("(exec -a codex bash '{review}' exec)\necho hook_ran\n");
    let turn = script(
        "claude-turn",
        format!("while read -r typed && [ \"$typed\" != go ]; do :; done\n{run_review}read -r _\n"),
    );
    let claude = script("claude", format!("exec -a claude bash '{turn}'"));
    let by_hand = script("by-hand", format!("{run_review}exec cat"));

    let mut other = run_in_pane(&daemon, &format!("exec bash '{codex}'"));
    let mut others = Seen::default();
    until_it_runs(&mut other, &mut others, CLIAgent::Codex);

    // Under another agent, it is that agent's business, and not the pane's.
    let mut asking = run_in_pane(&daemon, &format!("exec bash '{claude}'"));
    let mut seen = Seen::default();
    until_it_runs(&mut asking, &mut seen, CLIAgent::Claude);
    asking.input(b"go\n").expect("have the review done");
    seen.until_the_hook_ran(&mut asking);
    assert!(!seen.carries_the_sequence(), "it was turned away: {seen}");
    assert_eq!(seen.status, None, "Claude's pane took it: {seen}");

    // The report was answered, so what the Codex pane was told of it comes
    // before the echo of this line.
    other.input(b"hook_ran\n").expect("type at the Codex pane");
    others.until_the_hook_ran(&mut other);
    assert_eq!(others.status, None, "the Codex pane took it: {others}");

    // Run by hand, it is what its own pane runs.
    let mut alone = run_in_pane(&daemon, &format!("exec bash '{by_hand}'"));
    let mut seen = Seen::default();
    seen.until_the_hook_ran(&mut alone);
    assert_eq!(seen.status, Some(AgentStatus::Working), "{seen}");

    for session in [other, asking, alone] {
        let _ = session.kill();
    }
}
