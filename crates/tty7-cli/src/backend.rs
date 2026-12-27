use anyhow::Result;
use tty7_core::core::agent_hooks::{HookAgent, HooksState};
use tty7_core::core::session::WorkspaceId;
use tty7_core::daemon::control::{ControlEvent, ControlHelloOk, ControlRequest, ReplyOk};
use tty7_core::daemon::protocol::{PaneInfo, PaneProcs, WinSize};

mod real;

pub use real::RealBackend;

/// One replayed snapshot together with the size it was recorded at.
///
/// The daemon's scrollback ring starts a new segment on every resize and sends
/// `Size` immediately before each `Snapshot`, so the two always arrive paired.
/// Keeping them paired is what lets `capture --plain` replay a segment through a
/// grid of the right width — parse 203 columns of output at 120 and every wrap
/// lands in the wrong place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSegment {
    pub size: WinSize,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSpec {
    pub workspace: Option<WorkspaceId>,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub keep: bool,
}

pub trait Backend {
    fn control(&mut self, req: ControlRequest) -> Result<ReplyOk> {
        self.control_by(req, None)
    }

    /// [`Self::control`], giving up on the answer at `until` if that is sooner
    /// than it would by itself.
    fn control_by(
        &mut self,
        req: ControlRequest,
        until: Option<std::time::Instant>,
    ) -> Result<ReplyOk>;

    fn hello(&mut self) -> Result<ControlHelloOk>;

    /// Lets go of every connection and makes them anew, to the machine they
    /// were to: a name that fits another one by now does not lead there. The
    /// answer has come by `within`, whatever the server does.
    fn reconnect(&mut self, within: std::time::Duration) -> Result<ControlHelloOk>;

    fn spawn_shell(&mut self, workspace: WorkspaceId, cwd: Option<String>) -> Result<u64>;

    /// Spawn a new pane that runs `command` directly (program + args, no
    /// shell keystrokes typed into an existing pane). Used by resume/fork.
    fn spawn_command(
        &mut self,
        workspace: WorkspaceId,
        cwd: Option<String>,
        command: &str,
    ) -> Result<u64>;

    /// Whether this backend addresses a linked remote machine rather than the
    /// local daemon. Resume/fork only open local panes.
    fn is_remote(&self) -> bool {
        false
    }

    fn send_input(&mut self, pane: u64, bytes: Vec<u8>) -> Result<()>;

    /// [`Self::send_input`], only if the pane's agent is in `session` and does
    /// not wait for the user when the input goes in. `Some` says why nothing of
    /// it did; after an error, some of it may have.
    fn send_input_to_session(
        &mut self,
        pane: u64,
        bytes: Vec<u8>,
        session: &str,
    ) -> Result<Option<String>>;

    /// The pane's replay: the newest segment, or every one with `scrollback`.
    fn capture(&mut self, pane: u64, scrollback: bool) -> Result<Vec<CaptureSegment>>;

    fn procs(&mut self, pane: u64) -> Result<PaneProcs>;

    /// The install state for an agent's status hooks on the machine this
    /// backend addresses. Routed machines return `None`: their config belongs
    /// to the remote host and must not be guessed from the local filesystem.
    fn agent_hooks_state(&mut self, agent: HookAgent) -> Option<HooksState>;

    /// Every pane the server is actually running, straight from its registry —
    /// including ones no workspace tree references. The machine tree cannot see
    /// those, so this is the only way an orphan becomes visible.
    fn list_panes(&mut self) -> Result<Vec<PaneInfo>>;

    /// Hang up a pane by id alone, with no workspace to route the request
    /// through. Orphans have no workspace, so `PaneClose` cannot reach them.
    fn kill_pane(&mut self, pane: u64) -> Result<()>;

    /// Ends a pane this command started for `workspace`, and none of another's
    /// that has its id: `Ok` once the server has let go of it.
    fn end_pane(&mut self, pane: u64, workspace: WorkspaceId) -> Result<()>;

    fn run_spawn(&mut self, spec: RunSpec) -> Result<u64>;

    fn run_wait(&mut self) -> Result<Option<i32>>;

    /// Type `line` at the pane's shell prompt and follow the pane until its
    /// prompt comes back, the deadline passes, or it exits. Refuses — sending
    /// nothing — a pane with no shell integration or one that is not at a
    /// prompt; see [`ExecEnd`](crate::exec::ExecEnd).
    fn exec(
        &mut self,
        pane: u64,
        line: Vec<u8>,
        timeout: Option<std::time::Duration>,
    ) -> Result<crate::exec::ExecRun>;

    /// Hands over events for as long as the server sends them. A server that
    /// is gone is an error: the caller has missed whatever came after.
    fn events(&mut self, on_event: &mut dyn FnMut(ControlEvent) -> Result<()>) -> Result<()>;
}

#[cfg(test)]
pub mod mock {
    use std::collections::VecDeque;

    use anyhow::Result;
    use tty7_core::core::agent_hooks::{HookAgent, HooksState};
    use tty7_core::core::machine::Machine;
    use tty7_core::core::session::WorkspaceId;
    use tty7_core::daemon::control::{
        CONTROL_VERSION, ControlEvent, ControlHelloOk, ControlRequest, ReplyOk, feature,
    };
    use tty7_core::daemon::protocol::{PROTOCOL_VERSION, PaneInfo, PaneProcs};

    use super::{Backend, CaptureSegment, RunSpec};
    use crate::exec::{ExecEnd, ExecRun};

    pub struct MockBackend {
        pub machine: Machine,
        pub replies: VecDeque<ReplyOk>,
        pub control_calls: Vec<ControlRequest>,
        pub spawned: Vec<(WorkspaceId, Option<String>)>,
        pub spawned_commands: Vec<(WorkspaceId, Option<String>, String, Vec<String>)>,
        pub remote: bool,
        pub next_spawn_id: u64,
        pub sent: Vec<(u64, Vec<u8>)>,
        /// What becomes of input to a session, one after the other; past the
        /// last of these, it goes in.
        pub to_session: VecDeque<Result<Option<String>>>,
        /// The sessions that input was sent to.
        pub sessions_asked: Vec<String>,
        /// When each of [`Self::sent`] went.
        pub sent_at: Vec<std::time::Instant>,
        pub captured: Vec<(u64, bool)>,
        pub capture_segments: Vec<CaptureSegment>,
        pub procs_calls: Vec<u64>,
        pub procs_reply: PaneProcs,
        /// Consumed one per call before falling back to `procs_reply`, so a
        /// test can script a pane going busy and then quiet again — which is
        /// the whole of what `wait --until free` watches for.
        pub procs_replies: VecDeque<PaneProcs>,
        pub agent_hooks_states: Vec<(HookAgent, HooksState)>,
        pub registry: Vec<PaneInfo>,
        pub killed: Vec<u64>,
        pub kill_failures: Vec<u64>,
        pub runs: Vec<RunSpec>,
        pub run_exit: Option<i32>,
        pub events: Vec<ControlEvent>,
        /// Set to make `hello` fail — doctor's unreachable-server branch.
        pub unreachable: bool,
        /// Features the mock daemon advertises in its hello.
        pub features: Vec<String>,
        pub execs: Vec<(u64, Vec<u8>, Option<std::time::Duration>)>,
        pub exec_run: ExecRun,
        /// Errors returned by successive non-tree `control` calls, before
        /// falling back to `replies`.
        pub control_errors: VecDeque<anyhow::Error>,
        /// The error a request gets, for a test in which the calls before it
        /// go through.
        pub failing: fn(&ControlRequest) -> Option<anyhow::Error>,
        /// What `run_wait` fails with instead of answering `run_exit`.
        pub run_lost: Option<anyhow::Error>,
        pub reconnects: u32,
        /// Errors for successive `reconnect` calls, before one goes through.
        pub reconnect_errors: VecDeque<anyhow::Error>,
    }

    impl Default for MockBackend {
        fn default() -> MockBackend {
            MockBackend {
                machine: Machine::default(),
                replies: VecDeque::new(),
                control_calls: Vec::new(),
                spawned: Vec::new(),
                spawned_commands: Vec::new(),
                remote: false,
                next_spawn_id: 6,
                sent: Vec::new(),
                sent_at: Vec::new(),
                to_session: VecDeque::new(),
                sessions_asked: Vec::new(),
                captured: Vec::new(),
                capture_segments: Vec::new(),
                procs_calls: Vec::new(),
                procs_reply: PaneProcs::default(),
                procs_replies: VecDeque::new(),
                agent_hooks_states: Vec::new(),
                registry: Vec::new(),
                killed: Vec::new(),
                kill_failures: Vec::new(),
                runs: Vec::new(),
                run_exit: Some(0),
                events: Vec::new(),
                unreachable: false,
                features: vec![
                    feature::CONTROL.into(),
                    feature::MACHINE_TREE.into(),
                    feature::AGENT_SESSIONS.into(),
                    feature::AGENT_SESSION_INPUT.into(),
                ],
                execs: Vec::new(),
                control_errors: VecDeque::new(),
                failing: |_| None,
                run_lost: None,
                reconnects: 0,
                reconnect_errors: VecDeque::new(),
                exec_run: ExecRun {
                    end: ExecEnd::Finished {
                        exit: Some(0),
                        ran: true,
                    },
                    output: Vec::new(),
                    dropped: 0,
                    size: tty7_core::daemon::protocol::WinSize {
                        cols: 80,
                        rows: 24,
                        cell_w: 8,
                        cell_h: 16,
                    },
                },
            }
        }
    }

    impl MockBackend {
        pub fn with_machine(machine: Machine) -> MockBackend {
            MockBackend {
                machine,
                ..MockBackend::default()
            }
        }
    }

    impl Backend for MockBackend {
        fn control_by(
            &mut self,
            req: ControlRequest,
            until: Option<std::time::Instant>,
        ) -> Result<ReplyOk> {
            if until.is_some_and(|until| std::time::Instant::now() >= until) {
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
            }
            if let ControlRequest::PaneProcs { pane_id } = req {
                return self.procs(pane_id).map(ReplyOk::PaneProcs);
            }
            let is_machine_get = req == ControlRequest::MachineGet;
            self.control_calls.push(req);
            if is_machine_get {
                return Ok(ReplyOk::MachineTree(Box::new(self.machine.clone())));
            }
            if let Some(error) = self.control_errors.pop_front() {
                return Err(error);
            }
            if let Some(error) = (self.failing)(self.control_calls.last().expect("just pushed")) {
                return Err(error);
            }
            Ok(self.replies.pop_front().unwrap_or(ReplyOk::Unit))
        }

        fn hello(&mut self) -> Result<ControlHelloOk> {
            if self.unreachable {
                anyhow::bail!("connect: no server is listening");
            }
            Ok(ControlHelloOk {
                control_version: CONTROL_VERSION,
                protocol_version: PROTOCOL_VERSION,
                build: "mock".into(),
                separator: '\\',
                home: "C:\\Users\\mock".into(),
                features: self.features.clone(),
                instance: "mock-instance".into(),
            })
        }

        fn reconnect(&mut self, _within: std::time::Duration) -> Result<ControlHelloOk> {
            self.reconnects += 1;
            if let Some(error) = self.reconnect_errors.pop_front() {
                return Err(error);
            }
            self.hello()
        }

        fn spawn_shell(&mut self, workspace: WorkspaceId, cwd: Option<String>) -> Result<u64> {
            self.spawned.push((workspace, cwd));
            let id = self.next_spawn_id;
            self.next_spawn_id += 1;
            Ok(id)
        }

        fn spawn_command(
            &mut self,
            workspace: WorkspaceId,
            cwd: Option<String>,
            command: &str,
        ) -> Result<u64> {
            let mut argv = tty7_core::core::cli_agent::command_argv(command);
            if argv.is_empty() {
                anyhow::bail!("empty command");
            }
            let program = argv.remove(0);
            self.spawned_commands.push((workspace, cwd, program, argv));
            let id = self.next_spawn_id;
            self.next_spawn_id += 1;
            Ok(id)
        }

        fn is_remote(&self) -> bool {
            self.remote
        }

        fn send_input(&mut self, pane: u64, bytes: Vec<u8>) -> Result<()> {
            self.sent.push((pane, bytes));
            self.sent_at.push(std::time::Instant::now());
            Ok(())
        }

        fn send_input_to_session(
            &mut self,
            pane: u64,
            bytes: Vec<u8>,
            session: &str,
        ) -> Result<Option<String>> {
            self.sessions_asked.push(session.to_string());
            match self.to_session.pop_front() {
                None | Some(Ok(None)) => self.send_input(pane, bytes).map(|()| None),
                Some(other) => other,
            }
        }

        fn capture(&mut self, pane: u64, scrollback: bool) -> Result<Vec<CaptureSegment>> {
            self.captured.push((pane, scrollback));
            Ok(self.capture_segments.clone())
        }

        fn procs(&mut self, pane: u64) -> Result<PaneProcs> {
            self.procs_calls.push(pane);
            Ok(self
                .procs_replies
                .pop_front()
                .unwrap_or_else(|| self.procs_reply.clone()))
        }

        fn agent_hooks_state(&mut self, agent: HookAgent) -> Option<HooksState> {
            self.agent_hooks_states
                .iter()
                .find_map(|(candidate, state)| (*candidate == agent).then_some(*state))
        }

        fn list_panes(&mut self) -> Result<Vec<PaneInfo>> {
            Ok(self.registry.clone())
        }

        fn kill_pane(&mut self, pane: u64) -> Result<()> {
            self.killed.push(pane);
            if self.kill_failures.contains(&pane) {
                anyhow::bail!("mock hangup failure for pane %{pane}");
            }
            Ok(())
        }

        fn end_pane(&mut self, pane: u64, _workspace: WorkspaceId) -> Result<()> {
            self.kill_pane(pane)
        }

        fn run_spawn(&mut self, spec: RunSpec) -> Result<u64> {
            self.runs.push(spec);
            let id = self.next_spawn_id;
            self.next_spawn_id += 1;
            Ok(id)
        }

        fn run_wait(&mut self) -> Result<Option<i32>> {
            if let Some(error) = self.run_lost.take() {
                return Err(error);
            }
            Ok(self.run_exit)
        }

        fn exec(
            &mut self,
            pane: u64,
            line: Vec<u8>,
            timeout: Option<std::time::Duration>,
        ) -> Result<ExecRun> {
            self.execs.push((pane, line, timeout));
            Ok(self.exec_run.clone())
        }

        fn events(&mut self, on_event: &mut dyn FnMut(ControlEvent) -> Result<()>) -> Result<()> {
            for event in self.events.drain(..) {
                on_event(event)?;
            }
            Ok(())
        }
    }
}
