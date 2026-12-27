use std::io::{BufRead as _, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tty7_core::client::{ControlClient, PaneClient};
use tty7_core::core::agent_session::{AgentSessionIdentity, ReportedBy, SessionCapabilities};
use tty7_core::core::session::WorkspaceId;
use tty7_core::daemon::control::{AgentSessionReport, ControlEvent, ControlHello, ControlRequest};
use tty7_core::daemon::protocol::{DaemonMsg, PROTOCOL_VERSION, ShellSpec, WinSize};

const DAEMON_ENV: &str = "TTY7_CLI_E2E_DAEMON";
const PASTE_AWARE_FIXTURE_ARG: &str = "--tty7-e2e-paste-aware-fixture";
const TRACE_FIXTURE_ARG: &str = "--tty7-e2e-trace-fixture";
#[cfg(unix)]
const CONTRACT_AGENT_ARG: &str = "--tty7-e2e-contract-agent";
const PASTE_AWARE_TEXT: &str = "tty7 paste aware input";
const PI_FIXTURE: &str = include_str!("../../tty7-core/tests/fixtures/agent_stream/pi.jsonl");
const CLAUDE_FIXTURE: &str =
    include_str!("../../tty7-core/tests/fixtures/agent_stream/claude.jsonl");
/// The pid in the two fixtures below, which nothing is to repeat. A shorter one
/// turns up by chance, in a timestamp or an id.
const CLAUDE_PID: &str = "4004004004";
const CLAUDE_HOOKS_FIXTURE: &str =
    include_str!("../../tty7-core/tests/fixtures/agent_stream/claude_hooks.jsonl");
const CLAUDE_MAIN_PERMISSION_FIXTURE: &str =
    include_str!("../../tty7-core/tests/fixtures/agent_stream/claude_main_permission.jsonl");
const CLAUDE_BACKGROUND_FIXTURE: &str =
    include_str!("../../tty7-core/tests/fixtures/agent_stream/claude_subagent_background.jsonl");
const CODEX_FIXTURE: &str = include_str!("../../tty7-core/tests/fixtures/agent_stream/codex.jsonl");
const GEMINI_FIXTURE: &str =
    include_str!("../../tty7-core/tests/fixtures/agent_stream/gemini.jsonl");
const QWEN_FIXTURE: &str = include_str!("../../tty7-core/tests/fixtures/agent_stream/qwen.jsonl");
const OPENCODE_FIXTURE: &str =
    include_str!("../../tty7-core/tests/fixtures/agent_stream/opencode.jsonl");
const PASTE_BURST_WINDOW: Duration = Duration::from_millis(120);
const READY_WITHIN: Duration = Duration::from_secs(30);
const SETTLE_WITHIN: Duration = Duration::from_secs(60);
const CLOSE_WITHIN: Duration = Duration::from_secs(5);

fn main() {
    if std::env::args().any(|arg| arg == PASTE_AWARE_FIXTURE_ARG) {
        run_paste_aware_fixture();
        return;
    }
    if std::env::args().any(|arg| arg == TRACE_FIXTURE_ARG) {
        run_trace_fixture();
        return;
    }
    #[cfg(unix)]
    if let Some(dir) = std::env::args()
        .skip_while(|arg| arg != CONTRACT_AGENT_ARG)
        .nth(1)
    {
        run_contract_agent(std::path::Path::new(&dir));
        return;
    }
    if std::env::var(DAEMON_ENV).as_deref() == Ok("1") {
        if let Err(e) = tty7_core::daemon::server::run_daemon() {
            eprintln!("e2e daemon exited with error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let tests: &[(&str, fn(&Daemon))] = &[
        ("ls_on_an_empty_server", ls_on_an_empty_server),
        (
            "new_builds_a_workspace_with_a_live_pane",
            new_builds_a_workspace_with_a_live_pane,
        ),
        (
            "tab_close_terminates_every_pane_in_the_tab",
            tab_close_terminates_every_pane_in_the_tab,
        ),
        (
            "every_pane_the_cli_files_names_its_workspace_as_owner",
            every_pane_the_cli_files_names_its_workspace_as_owner,
        ),
        (
            "run_streams_output_and_passes_the_exit_code",
            run_streams_output_and_passes_the_exit_code,
        ),
        (
            "run_keep_files_the_pane_so_ls_shows_it",
            run_keep_files_the_pane_so_ls_shows_it,
        ),
        ("send_then_capture_round_trip", send_then_capture_round_trip),
        (
            "send_enter_submits_in_a_paste_aware_raw_mode_tui",
            send_enter_submits_in_a_paste_aware_raw_mode_tui,
        ),
        (
            "status_reports_the_live_server",
            status_reports_the_live_server,
        ),
        (
            "config_dir_alone_resolves_both_endpoints",
            config_dir_alone_resolves_both_endpoints,
        ),
        (
            "events_stream_reports_a_workspace_creation",
            events_stream_reports_a_workspace_creation,
        ),
        (
            "a_reader_that_hung_up_ends_the_pipeline_quietly",
            a_reader_that_hung_up_ends_the_pipeline_quietly,
        ),
        (
            "capture_plain_returns_text_not_escapes",
            capture_plain_returns_text_not_escapes,
        ),
        (
            "capture_still_answers_after_a_resize",
            capture_still_answers_after_a_resize,
        ),
        (
            "capture_tail_trims_a_real_panes_answer",
            capture_tail_trims_a_real_panes_answer,
        ),
        (
            "procs_says_where_the_panes_session_lives",
            procs_says_where_the_panes_session_lives,
        ),
        (
            "exec_returns_the_commands_output_and_exit_code",
            exec_returns_the_commands_output_and_exit_code,
        ),
        (
            "exec_refuses_a_pane_with_no_prompt_marks",
            exec_refuses_a_pane_with_no_prompt_marks,
        ),
        (
            "run_and_exec_end_when_their_pane_is_closed",
            run_and_exec_end_when_their_pane_is_closed,
        ),
        (
            "send_stdin_delivers_bytes_it_never_echoes",
            send_stdin_delivers_bytes_it_never_echoes,
        ),
        (
            "send_paste_asks_the_pane_for_its_bracketed_paste_mode",
            send_paste_asks_the_pane_for_its_bracketed_paste_mode,
        ),
        (
            "worktree_new_sets_up_the_checkout_and_rm_takes_it_down",
            worktree_new_sets_up_the_checkout_and_rm_takes_it_down,
        ),
        #[cfg(unix)]
        (
            "restart_in_place_names_every_pane_it_kept",
            restart_in_place_names_every_pane_it_kept,
        ),
        #[cfg(unix)]
        (
            "events_end_with_a_reason_when_their_server_goes",
            events_end_with_a_reason_when_their_server_goes,
        ),
        #[cfg(unix)]
        (
            "a_wait_outlives_a_restart_in_place",
            a_wait_outlives_a_restart_in_place,
        ),
        (
            "agent_session_commands_round_trip",
            agent_session_commands_round_trip,
        ),
        (
            "trace_is_transparent_and_reports_lifecycle",
            trace_is_transparent_and_reports_lifecycle,
        ),
        (
            "trace_defaults_ownership_and_merges_identity",
            trace_defaults_ownership_and_merges_identity,
        ),
        (
            "trace_agent_streams_report_events_and_pass_bytes_through",
            trace_agent_streams_report_events_and_pass_bytes_through,
        ),
        (
            "trace_claude_hooks_route_subagent_rows",
            trace_claude_hooks_route_subagent_rows,
        ),
        (
            "trace_claude_run_of_two_turns_ends_one_row",
            trace_claude_run_of_two_turns_ends_one_row,
        ),
        (
            "trace_claude_main_permission_request_sets_waiting",
            trace_claude_main_permission_request_sets_waiting,
        ),
        (
            "trace_auto_selects_adapters_and_tolerates_noisy_output",
            trace_auto_selects_adapters_and_tolerates_noisy_output,
        ),
        (
            "trace_streams_timely_and_maps_signals",
            trace_streams_timely_and_maps_signals,
        ),
        #[cfg(unix)]
        (
            "trace_in_a_pane_answers_to_its_terminal",
            trace_in_a_pane_answers_to_its_terminal,
        ),
        (
            "trace_adapter_fails_open_and_reports_flag_errors",
            trace_adapter_fails_open_and_reports_flag_errors,
        ),
        (
            "trace_ptrek_isolated_home_explicit_ownership",
            trace_ptrek_isolated_home_explicit_ownership,
        ),
        (
            "trace_fails_open_without_daemon",
            trace_fails_open_without_daemon,
        ),
        (
            "agents_json_merges_virtual_sessions",
            agents_json_merges_virtual_sessions,
        ),
        (
            "agent_session_limit_errors_through_cli",
            agent_session_limit_errors_through_cli,
        ),
        (
            "explicit_flag_diagnostics_and_start_cwd_rules",
            explicit_flag_diagnostics_and_start_cwd_rules,
        ),
        (
            "trace_gemini_qwen_and_opencode_adapters",
            trace_gemini_qwen_and_opencode_adapters,
        ),
        (
            "agent_session_local_history_is_opt_in_private_and_bounded",
            agent_session_local_history_is_opt_in_private_and_bounded,
        ),
        (
            "agent_session_resume_and_fork_open_real_panes",
            agent_session_resume_and_fork_open_real_panes,
        ),
        (
            "a_blank_address_is_refused_and_touches_nothing",
            a_blank_address_is_refused_and_touches_nothing,
        ),
        (
            "a_verb_that_cannot_work_starts_no_pane",
            a_verb_that_cannot_work_starts_no_pane,
        ),
        #[cfg(unix)]
        (
            "a_pane_that_finds_no_workspace_to_go_into_is_ended",
            a_pane_that_finds_no_workspace_to_go_into_is_ended,
        ),
        (
            "run_reports_on_a_line_of_its_own",
            run_reports_on_a_line_of_its_own,
        ),
        #[cfg(unix)]
        (
            "run_answers_what_a_terminal_would_and_once",
            run_answers_what_a_terminal_would_and_once,
        ),
        (
            "ws_attach_and_detach_refuse_and_leave_the_holder_its_workspace",
            ws_attach_and_detach_refuse_and_leave_the_holder_its_workspace,
        ),
        #[cfg(unix)]
        (
            "send_and_capture_say_what_is_missing",
            send_and_capture_say_what_is_missing,
        ),
        #[cfg(unix)]
        (
            "contract_agents_finds_the_pane_of_a_session",
            contract_agents_finds_the_pane_of_a_session,
        ),
        #[cfg(unix)]
        (
            "contract_send_presses_a_key_and_pastes_a_text",
            contract_send_presses_a_key_and_pastes_a_text,
        ),
        #[cfg(unix)]
        (
            "contract_send_if_session_sends_to_that_session_alone",
            contract_send_if_session_sends_to_that_session_alone,
        ),
        #[cfg(unix)]
        (
            "contract_send_fails_when_the_text_goes_in_only_in_part",
            contract_send_fails_when_the_text_goes_in_only_in_part,
        ),
        #[cfg(unix)]
        (
            "contract_exit_codes_tell_a_wrong_call_from_a_failed_one",
            contract_exit_codes_tell_a_wrong_call_from_a_failed_one,
        ),
    ];

    let mut failed = 0;
    for (name, test) in tests {
        // Print the name before running so a hung case is identifiable in the
        // CI log when the step's timeout stops the whole harness.
        eprintln!("test {name} ...");
        let daemon = Daemon::start();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&daemon)));
        drop(daemon);
        match outcome {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                failed += 1;
                println!("test {name} ... FAILED");
            }
        }
    }
    if failed > 0 {
        eprintln!("{failed} e2e test(s) failed");
        std::process::exit(1);
    }
}

fn run_paste_aware_fixture() {
    let _raw = raw_mode::enable();
    println!("TTY7_PASTE_AWARE_READY");
    std::io::stdout().flush().expect("flush fixture readiness");

    let mut input = Vec::new();
    let mut last_text_at = None;
    let mut chunk = [0_u8; 256];
    loop {
        let read = std::io::stdin()
            .read(&mut chunk)
            .expect("read fixture input");
        assert_ne!(read, 0, "fixture input ended before Enter");
        let read_at = Instant::now();
        for &byte in &chunk[..read] {
            if byte == b'\r' {
                let submitted = input == PASTE_AWARE_TEXT.as_bytes()
                    && last_text_at.is_some_and(|at| {
                        read_at.saturating_duration_since(at) > PASTE_BURST_WINDOW
                    });
                if submitted {
                    println!("TTY7_PASTE_AWARE_SUBMITTED");
                } else {
                    println!("TTY7_PASTE_AWARE_NOT_SUBMITTED");
                }
                std::io::stdout().flush().expect("flush fixture verdict");
                return;
            }
            input.push(byte);
            last_text_at = Some(read_at);
        }
    }
}

fn trace_fixture_stdout() -> Vec<u8> {
    let mut out = Vec::with_capacity(256 * 1024 + 32);
    out.extend_from_slice(b"\x00\xffTRACE-FIXTURE\r\n");
    for i in 0..(256 * 1024usize) {
        out.push((i % 256) as u8);
    }
    out.extend_from_slice(&[0x80, 0x81, 0xfe, 0xff]);
    out
}

fn trace_fixture_stderr() -> Vec<u8> {
    b"\xfe\x00TRACE-FIXTURE-STDERR".to_vec()
}

fn run_trace_fixture() {
    let args: Vec<String> = std::env::args()
        .skip_while(|arg| arg != TRACE_FIXTURE_ARG)
        .skip(1)
        .collect();
    match args.first().map(String::as_str).unwrap_or("noop") {
        "bytes" => {
            let code = args
                .get(1)
                .and_then(|value| value.parse::<i32>().ok())
                .unwrap_or(0);
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&trace_fixture_stdout()).unwrap();
            stdout.flush().unwrap();
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(&trace_fixture_stderr()).unwrap();
            stderr.flush().unwrap();
            std::process::exit(code);
        }
        "signal" => {
            #[cfg(unix)]
            {
                let signal = args
                    .get(1)
                    .and_then(|value| value.parse::<i32>().ok())
                    .unwrap_or(libc::SIGTERM);
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
            }
            std::process::exit(1);
        }
        "env" => {
            let traced = std::env::var("TTY7_TRACED").unwrap_or_default();
            let kept = std::env::var("TRACE_KEEP").unwrap_or_default();
            println!("{traced}|{kept}");
        }
        "stdin" => {
            let mut bytes = Vec::new();
            std::io::stdin().read_to_end(&mut bytes).unwrap();
            std::io::stdout().write_all(&bytes).unwrap();
            std::io::stdout().flush().unwrap();
        }
        "agent" => {
            let which = args.get(1).map(String::as_str).unwrap_or("pi");
            let code = args
                .get(2)
                .and_then(|value| value.parse::<i32>().ok())
                .unwrap_or(0);
            let signal = args.get(3).map(String::as_str) == Some("signal");
            let bytes: &[u8] = match which {
                "pi" => PI_FIXTURE.as_bytes(),
                "claude" => CLAUDE_FIXTURE.as_bytes(),
                "claude_hooks" => CLAUDE_HOOKS_FIXTURE.as_bytes(),
                "claude_background" => CLAUDE_BACKGROUND_FIXTURE.as_bytes(),
                "codex" => CODEX_FIXTURE.as_bytes(),
                "gemini" => GEMINI_FIXTURE.as_bytes(),
                "qwen" => QWEN_FIXTURE.as_bytes(),
                "opencode" => OPENCODE_FIXTURE.as_bytes(),
                other => panic!("unknown agent fixture {other}"),
            };
            let mut stdout = std::io::stdout().lock();
            for chunk in bytes.chunks(11) {
                stdout.write_all(chunk).unwrap();
                stdout.flush().unwrap();
            }
            let mut stderr = std::io::stderr().lock();
            stderr
                .write_all(format!("AGENT-STDERR:{which}").as_bytes())
                .unwrap();
            stderr.flush().unwrap();
            if signal {
                #[cfg(unix)]
                unsafe {
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::raise(libc::SIGTERM);
                }
                std::process::exit(1);
            }
            std::process::exit(code);
        }
        "agent_claude_main_permission" => {
            let release = args.get(1).expect("release path");
            let fixture = CLAUDE_MAIN_PERMISSION_FIXTURE;
            let split = fixture
                .find("{\"type\":\"assistant\"")
                .expect("assistant line in main permission fixture");
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(fixture[..split].as_bytes()).unwrap();
            stdout.flush().unwrap();
            let release = std::path::Path::new(release);
            let deadline = Instant::now() + Duration::from_secs(60);
            while !release.exists() {
                assert!(Instant::now() < deadline, "gate was never released");
                std::thread::sleep(Duration::from_millis(10));
            }
            stdout.write_all(fixture[split..].as_bytes()).unwrap();
            stdout.flush().unwrap();
            let mut stderr = std::io::stderr().lock();
            stderr
                .write_all(b"AGENT-STDERR:claude_main_permission")
                .unwrap();
            stderr.flush().unwrap();
        }
        "agent_gated" => {
            let release = args.get(1).expect("release path");
            let first = concat!(
                "{\"type\":\"session\",\"id\":\"pi-gated-001\",\"cwd\":\"/workspace/gated\"}\n",
                "GATED-READY\n"
            );
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(first.as_bytes()).unwrap();
            stdout.flush().unwrap();
            let release = std::path::Path::new(release);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !release.exists() {
                assert!(Instant::now() < deadline, "gate was never released");
                std::thread::sleep(Duration::from_millis(10));
            }
            let rest = concat!(
                "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"after release\"}}\n",
                "{\"type\":\"agent_settled\"}\n"
            );
            stdout.write_all(rest.as_bytes()).unwrap();
            stdout.flush().unwrap();
        }
        "agent_noise" => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&trace_noise_stdout()).unwrap();
            stdout.flush().unwrap();
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(b"NOISE-STDERR").unwrap();
            stderr.flush().unwrap();
            std::process::exit(3);
        }
        "agent_open_signal" => {
            let records = concat!(
                "{\"type\":\"session\",\"id\":\"pi-sig-001\",\"cwd\":\"/workspace/sig\"}\n",
                "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"signal me\"}}\n"
            );
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(records.as_bytes()).unwrap();
            stdout.flush().unwrap();
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(b"SIGNAL-STDERR").unwrap();
            stderr.flush().unwrap();
            #[cfg(unix)]
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::raise(libc::SIGTERM);
            }
            std::process::exit(1);
        }
        "noop" => {}
        other => panic!("unknown trace fixture mode {other}"),
    }
}

fn trace_noise_stdout() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x00\xffbinary\r\n");
    out.extend_from_slice(b"[]\n42\nnot-json\n");
    out.extend_from_slice(b"{\"type\":");
    out.extend(std::iter::repeat_n(b'x', 1024 * 1024 + 1024));
    out.extend_from_slice(b"\n");
    out.extend_from_slice(
        b"{\"type\":\"session\",\"id\":\"pi-noise-001\",\"cwd\":\"/workspace/noise\"}\r\n",
    );
    out.extend_from_slice(
        b"{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"after noise\"}}\n",
    );
    out.extend_from_slice(b"\xfe\xff tail");
    // A valid final line without LF after binary noise is not a JSON line;
    // the adapter flushes it harmlessly at EOF.
    out.extend_from_slice(
        b"\n{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":\"last line\"}}",
    );
    out
}

#[cfg(unix)]
mod raw_mode {
    pub struct Guard(libc::termios);

    pub fn enable() -> Guard {
        let mut original = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut original) },
            0,
            "read fixture terminal mode"
        );
        let mut raw = original;
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) },
            0,
            "enable fixture raw mode"
        );
        Guard(original)
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0);
            }
        }
    }
}

#[cfg(windows)]
mod raw_mode {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    pub struct Guard {
        input: HANDLE,
        mode: u32,
    }

    pub fn enable() -> Guard {
        let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut mode = 0;
        assert_ne!(
            unsafe { GetConsoleMode(input, &mut mode) },
            0,
            "read fixture terminal mode"
        );
        let raw = (mode & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        assert_ne!(
            unsafe { SetConsoleMode(input, raw) },
            0,
            "enable fixture raw mode"
        );
        Guard { input, mode }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.input, self.mode);
            }
        }
    }
}

struct ReleaseGate {
    path: PathBuf,
    released: bool,
}

impl ReleaseGate {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            released: false,
        }
    }

    fn release(&mut self) {
        if !self.released {
            let _ = std::fs::write(&self.path, b"go");
            self.released = true;
        }
    }
}

impl Drop for ReleaseGate {
    fn drop(&mut self) {
        self.release();
    }
}

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
    #[cfg(windows)]
    _job: job::Job,
}

impl Daemon {
    fn start() -> Daemon {
        Daemon::start_with_setup(None, None)
    }

    fn start_with_config(config: &str) -> Daemon {
        Daemon::start_with_setup(Some(config), None)
    }

    fn start_with_setup(config: Option<&str>, extra_path: Option<&std::path::Path>) -> Daemon {
        let dir = tempfile::TempDir::new().expect("a temp dir for the isolated server");
        if let Some(config) = config {
            std::fs::write(dir.path().join("config.json"), config).expect("write isolated config");
        }
        let own = std::env::current_exe().expect("own test binary path");
        let mut command = Command::new(own);
        command
            .env(DAEMON_ENV, "1")
            .env("TTY7_CONFIG_DIR", dir.path())
            .env("TTY7_DATA_DIR", dir.path())
            // The shell integration's re-entrancy guard. A test run started
            // from inside a tty7 pane would otherwise hand it to every pane
            // this daemon spawns, and each of them would skip its own setup —
            // no prompt marks anywhere, and any assertion about them green for
            // the wrong reason. The injection blanks it per pane too; this is
            // the belt to that's braces, and it also covers the panes the
            // injection declines to touch.
            .env_remove("TTY7_SHELL_INTEGRATION")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(extra) = extra_path {
            command.env("PATH", path_with_prepended(extra));
        }
        let child = command.spawn().expect("start the in-test tty7 server");
        #[cfg(windows)]
        let _job = job::Job::kill_on_close(&child);
        let daemon = Daemon {
            child,
            dir,
            #[cfg(windows)]
            _job,
        };
        daemon.await_ready();
        daemon
    }

    fn control_endpoint(&self) -> PathBuf {
        let file = if cfg!(windows) {
            "control.port"
        } else {
            "control.sock"
        };
        self.dir.path().join(file)
    }

    fn pane_endpoint(&self) -> PathBuf {
        let file = if cfg!(windows) {
            "daemon.port"
        } else {
            "daemon.sock"
        };
        self.dir.path().join(file)
    }

    fn await_ready(&self) {
        let hello = ControlHello::host_rpc("e2e-probe", "e2e-probe");
        let deadline = Instant::now() + READY_WITHIN;
        loop {
            let control_up = ControlClient::connect_at(&self.control_endpoint(), &hello).is_ok();
            let panes_up = PaneClient::at(self.pane_endpoint()).version().is_ok();
            if control_up && panes_up {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the isolated server did not open its endpoints within {READY_WITHIN:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7"));
        cmd.args(args)
            .env("TTY7_CONFIG_DIR", self.dir.path())
            .env("TTY7_DATA_DIR", self.dir.path())
            .env_remove("TTY7_PANE")
            .env_remove("TTY7_WS")
            .env_remove("TTY7_SOCKET");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cli(args)
            .output()
            .unwrap_or_else(|e| panic!("could not run tty7 {args:?}: {e}"))
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "tty7 {args:?} failed ({}): {}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn run_json(&self, args: &[&str]) -> serde_json::Value {
        let mut with_json: Vec<&str> = args.to_vec();
        with_json.push("--json");
        let out = self.run_ok(&with_json);
        serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("tty7 {args:?} --json printed no JSON ({e}): {out}"))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle as _;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    pub struct Job(HANDLE);

    impl Job {
        pub fn kill_on_close(child: &Child) -> Job {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                assert!(!handle.is_null(), "CreateJobObjectW failed");
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                assert_ne!(
                    SetInformationJobObject(
                        handle,
                        JobObjectExtendedLimitInformation,
                        (&raw const info).cast(),
                        size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    ),
                    0,
                    "SetInformationJobObject failed"
                );
                assert_ne!(
                    AssignProcessToJobObject(handle, child.as_raw_handle()),
                    0,
                    "AssignProcessToJobObject failed"
                );
                Job(handle)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn workdir() -> String {
    std::env::temp_dir().display().to_string()
}

fn path_with_prepended(dir: &std::path::Path) -> std::ffi::OsString {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).expect("join PATH")
}

fn one_shot(command: &str) -> Vec<String> {
    if cfg!(windows) {
        vec!["cmd.exe".into(), "/d".into(), "/c".into(), command.into()]
    } else {
        vec!["/bin/sh".into(), "-c".into(), command.into()]
    }
}

fn ls_on_an_empty_server(daemon: &Daemon) {
    let out = daemon.run_ok(&["ls"]);
    assert!(out.contains("no workspaces"), "{out}");
}

fn new_builds_a_workspace_with_a_live_pane(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let ws_id = created["id"].as_str().expect("new prints the workspace id");
    let pane = created["pane"].as_u64().expect("new prints the pane id");
    assert!(pane >= 1, "the daemon names panes from 1, got {pane}");

    let listed = daemon.run_json(&["ls"]);
    let workspaces = listed["workspaces"]
        .as_array()
        .expect("ls --json lists workspaces");
    assert_eq!(workspaces.len(), 1, "{listed}");
    assert_eq!(workspaces[0]["id"].as_str(), Some(ws_id), "{listed}");
    assert_eq!(workspaces[0]["panes"].as_u64(), Some(1), "{listed}");

    let panes = daemon.run_ok(&["pane", "ls"]);
    assert!(panes.contains(&format!("%{pane}")), "{panes}");
}

/// `wait --until free` reads freeness off this object, and its whole point is
/// that a process list alone cannot say whether it covers the pane. A real
/// daemon, a real pty: the context has to come back filled, and say this
/// machine holds the pane (#840).
fn procs_says_where_the_panes_session_lives(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let pane = created["pane"].as_u64().expect("new prints the pane id");

    let procs = daemon.run_json(&["procs", &format!("%{pane}")]);
    let context = &procs["context"];
    assert!(
        context.is_object(),
        "a current server always answers with a context: {procs}"
    );
    assert_eq!(
        context["local_pty"].as_bool(),
        Some(true),
        "a pane this daemon spawned itself is backed by a pty here: {procs}"
    );
    assert!(
        context.get("remote").is_none(),
        "and it is not the near end of anything: {procs}"
    );
}

fn tab_close_terminates_every_pane_in_the_tab(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let ws_id = created["id"].as_str().expect("new prints the workspace id");
    let tab = daemon.run_json(&["tab", "new", ws_id, "--cwd", &workdir()]);
    let tab_id = tab["tab"].as_str().expect("tab new prints the tab id");
    let first = tab["pane"].as_u64().expect("tab new prints the pane id");
    let first_addr = format!("%{first}");
    let split = daemon.run_json(&["split", &first_addr, "--horizontal"]);
    let second = split["pane"]
        .as_u64()
        .expect("split prints the new pane id");

    let tab_addr = format!("@{tab_id}");
    daemon.run_ok(&["tab", "close", &tab_addr]);

    let deadline = Instant::now() + CLOSE_WITHIN;
    loop {
        let listed = daemon.run_json(&["pane", "ls", "--all"]);
        let running = listed["panes"]
            .as_array()
            .expect("pane ls --all prints the daemon registry");
        let closed_are_gone = running
            .iter()
            .all(|pane| !matches!(pane["pane"].as_u64(), Some(id) if id == first || id == second));
        if closed_are_gone {
            assert_eq!(listed["orphans"].as_u64(), Some(0), "{listed}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "tab close left one of panes %{first} and %{second} live: {listed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A pane's owner is the workspace allowed to attach to it, and the GUI
/// respawns over anything else — so every way the CLI makes a pane has to
/// stamp that id, not a name of its own. It used to write a literal
/// "tty7-cli", which left a CLI-built workspace rebuilt from scratch the
/// first time a window opened on it: fresh shells, the live ones orphaned.
fn every_pane_the_cli_files_names_its_workspace_as_owner(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let ws_id = created["id"]
        .as_str()
        .expect("new prints the workspace id")
        .to_string();

    let tab = daemon.run_json(&["tab", "new", &ws_id, "--cwd", &workdir()]);
    let tabbed = tab["pane"].as_u64().expect("tab new prints the pane id");
    daemon.run_json(&["split", &format!("%{tabbed}"), "--horizontal"]);

    let listed = daemon.run_json(&["pane", "ls", "--all"]);
    let panes = listed["panes"]
        .as_array()
        .expect("pane ls --all prints the daemon registry");
    let ours: Vec<&serde_json::Value> = panes
        .iter()
        .filter(|p| p["workspace"].as_str() == Some(ws_id.as_str()))
        .collect();
    // `run --keep` files a pane the same way, but its command has to exit for
    // the CLI to return, and the registry drops the pane with it — so the
    // three that outlive their command are what can be read back here.
    assert_eq!(
        ours.len(),
        3,
        "new, tab new and split each filed one pane: {listed}"
    );
    for pane in ours {
        assert_eq!(
            pane["owner"].as_str(),
            Some(ws_id.as_str()),
            "a pane its workspace holds must name that workspace as owner: {pane}"
        );
    }
}

fn run_streams_output_and_passes_the_exit_code(daemon: &Daemon) {
    let echo = one_shot("echo tty7_e2e_run_marker");
    let mut args: Vec<&str> = vec!["run", "--"];
    args.extend(echo.iter().map(String::as_str));
    let out = daemon.run(&args);
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("tty7_e2e_run_marker"), "{stdout}");

    let exit = one_shot("exit 7");
    let mut args: Vec<&str> = vec!["run", "--"];
    args.extend(exit.iter().map(String::as_str));
    let out = daemon.run(&args);
    assert_eq!(
        out.status.code(),
        Some(7),
        "the child's exit code must pass through: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_keep_files_the_pane_so_ls_shows_it(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "runws"]);
    let ws_id = ws["id"].as_str().expect("ws new prints the id").to_string();

    let mut args: Vec<String> = vec![
        "run".into(),
        "--keep".into(),
        "--ws".into(),
        ws_id.clone(),
        "--".into(),
    ];
    args.extend(one_shot("echo tty7_e2e_keep_marker"));
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = daemon.run(&arg_refs);
    assert!(
        out.status.success(),
        "run --keep failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let listed = daemon.run_json(&["ls"]);
    let workspaces = listed["workspaces"]
        .as_array()
        .expect("ls --json lists workspaces");
    let ours = workspaces
        .iter()
        .find(|w| w["id"].as_str() == Some(ws_id.as_str()))
        .unwrap_or_else(|| panic!("the target workspace is missing from ls: {listed}"));
    assert_eq!(
        ours["panes"].as_u64(),
        Some(1),
        "the kept pane must be filed where every listing sees it: {listed}"
    );

    let panes = daemon.run_json(&["pane", "ls", &ws_id]);
    let filed = panes["panes"]
        .as_array()
        .expect("pane ls --json lists panes");
    assert_eq!(filed.len(), 1, "{panes}");
    assert!(filed[0]["pane"].as_u64().is_some_and(|p| p >= 1), "{panes}");
}

fn config_dir_alone_resolves_both_endpoints(daemon: &Daemon) {
    let out = Command::new(env!("CARGO_BIN_EXE_tty7"))
        .args(["status", "--json"])
        .env_remove("TTY7_DATA_DIR")
        .env_remove("TTY7_CONTROL_SOCK")
        .env_remove("TTY7_PANE")
        .env_remove("TTY7_WS")
        .env_remove("TTY7_SOCKET")
        .env("TTY7_CONFIG_DIR", daemon.dir.path())
        .output()
        .expect("run tty7 status with only TTY7_CONFIG_DIR");
    assert!(
        out.status.success(),
        "status over TTY7_CONFIG_DIR failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let status: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout))
        .expect("status --json prints one JSON object");
    assert_eq!(
        status["pid"].as_u64(),
        Some(u64::from(daemon.child.id())),
        "the answer must come from the daemon TTY7_CONFIG_DIR names: {status}"
    );

    // The control endpoint alone proves nothing: the bug this pins had `status`
    // working while every pane verb reached the wrong socket, because the two
    // endpoints were derived by different rules. Exercise a pane verb over the
    // same lone variable.
    let out = Command::new(env!("CARGO_BIN_EXE_tty7"))
        .args(["run", "--json", "--", "sh", "-c", "exit 9"])
        .env_remove("TTY7_DATA_DIR")
        .env_remove("TTY7_CONTROL_SOCK")
        .env_remove("TTY7_PANE")
        .env_remove("TTY7_WS")
        .env_remove("TTY7_SOCKET")
        .env("TTY7_CONFIG_DIR", daemon.dir.path())
        .output()
        .expect("run tty7 run with only TTY7_CONFIG_DIR");
    assert_eq!(
        out.status.code(),
        Some(9),
        "a pane verb must reach the same server the control verb did: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn send_then_capture_round_trip(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let pane = created["pane"].as_u64().expect("new prints the pane id");
    let address = format!("%{pane}");

    daemon.run_ok(&["send", &address, "echo tty7_e2e_capture_marker", "--enter"]);

    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        let seen = daemon.run_ok(&["capture", &address, "--scrollback"]);
        if seen.contains("tty7_e2e_capture_marker") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the sent text never showed up in the capture; last capture:\n{seen}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn send_enter_submits_in_a_paste_aware_raw_mode_tui(daemon: &Daemon) {
    let fixture = std::env::current_exe().expect("locate the paste-aware fixture");
    let shell = ShellSpec {
        program: fixture.display().to_string(),
        args: vec![PASTE_AWARE_FIXTURE_ARG.into()],
        args_are_tty7_defaults: false,
    };
    let mut pane = PaneClient::at(daemon.pane_endpoint())
        .spawn(
            None,
            WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 16,
            },
            Some(shell),
            Some("paste-aware-e2e".into()),
            None,
        )
        .expect("spawn the paste-aware raw-mode fixture");
    pane.set_recv_timeout(Some(SETTLE_WITHIN))
        .expect("bound fixture output reads");
    collect_pane_output_until(&mut pane, b"TTY7_PASTE_AWARE_READY");

    let address = format!("%{}", pane.pane_id());
    daemon.run_ok(&["send", &address, PASTE_AWARE_TEXT, "--enter"]);

    collect_pane_output_until(&mut pane, b"TTY7_PASTE_AWARE_SUBMITTED");
}

fn collect_pane_output_until(session: &mut tty7_core::client::PaneSession, marker: &[u8]) {
    let mut seen = Vec::new();
    loop {
        match session.recv() {
            Ok(DaemonMsg::Output(bytes)) | Ok(DaemonMsg::Snapshot(bytes)) => {
                seen.extend_from_slice(&bytes);
                if seen.windows(marker.len()).any(|window| window == marker) {
                    return;
                }
            }
            Ok(DaemonMsg::Exited { code }) => panic!(
                "paste-aware fixture exited ({code:?}) before {:?}; saw {:?}",
                String::from_utf8_lossy(marker),
                String::from_utf8_lossy(&seen)
            ),
            Ok(_) => {}
            Err(error) => panic!(
                "paste-aware fixture ended before {:?}: {error}; saw {:?}",
                String::from_utf8_lossy(marker),
                String::from_utf8_lossy(&seen)
            ),
        }
    }
}

fn status_reports_the_live_server(daemon: &Daemon) {
    let status = daemon.run_json(&["status"]);
    assert!(
        status["pid"].as_u64().is_some_and(|pid| pid > 0),
        "{status}"
    );
    assert_eq!(
        status["protocol_version"].as_u64(),
        Some(u64::from(PROTOCOL_VERSION)),
        "{status}"
    );

    let human = daemon.run_ok(&["server", "status"]);
    assert!(human.contains("pid"), "{human}");
}

fn events_stream_reports_a_workspace_creation(daemon: &Daemon) {
    let mut watcher = daemon
        .cli(&["events", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start tty7 events");
    let stdout = watcher.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + SETTLE_WITHIN;
    let mut seen = Vec::new();
    let verdict = 'outer: loop {
        if Instant::now() >= deadline {
            break false;
        }
        daemon.run_ok(&["ws", "new", "evtws"]);
        let round = Instant::now() + Duration::from_secs(5);
        while let Ok(line) = rx.recv_timeout(round.saturating_duration_since(Instant::now())) {
            let is_event = serde_json::from_str::<serde_json::Value>(&line).is_ok();
            seen.push(line);
            if is_event {
                break 'outer true;
            }
        }
    };
    let _ = watcher.kill();
    let _ = watcher.wait();
    assert!(
        verdict,
        "no event line arrived within {SETTLE_WITHIN:?}; saw {seen:?}"
    );
}

/// `tty7 … | head -1` must end the way `cat … | head -1` ends. Rust ignores
/// SIGPIPE and `println!` panics on the resulting error, so without the fix
/// this printed a panic and a backtrace note on a correct invocation.
///
/// Both write paths are covered: `ls` goes through the report emitter, `run`
/// through the loop that streams a child's output. The reader is dropped
/// immediately, long before either has anything to say, so the very first
/// write lands on a pipe with no other end — no need to guess at a buffer size.
fn a_reader_that_hung_up_ends_the_pipeline_quietly(daemon: &Daemon) {
    daemon.run_ok(&["ws", "new", "pipews"]);

    let printer = one_shot("echo tty7_e2e_pipe_marker");
    let mut streaming: Vec<&str> = vec!["run", "--"];
    streaming.extend(printer.iter().map(String::as_str));

    for args in [vec!["ls"], streaming] {
        let mut child = daemon
            .cli(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("could not spawn tty7 {args:?}: {e}"));
        drop(child.stdout.take().expect("stdout was piped"));

        let mut stderr = String::new();
        child
            .stderr
            .take()
            .expect("stderr was piped")
            .read_to_string(&mut stderr)
            .expect("reading tty7's stderr");
        let status = child.wait().expect("waiting for tty7");

        assert!(
            !stderr.contains("panicked"),
            "tty7 {args:?} panicked when its reader hung up: {stderr}"
        );
        assert!(
            !stderr.to_lowercase().contains("broken pipe"),
            "a hung-up reader is how a pipeline ends, not something to report: \
             tty7 {args:?} said {stderr}"
        );
        // Unix dies of SIGPIPE, so there is no code at all; Windows exits 0.
        // Either way it must not be the failure exit, which is what the error
        // path used to produce.
        assert_ne!(
            status.code(),
            Some(1),
            "tty7 {args:?} treated a hung-up reader as a failure: {stderr}"
        );
    }
}

/// `--plain` against a real pane, end to end through a real daemon.
///
/// The discriminator is the PTY's own line ending: a terminal ends lines with
/// CRLF, so every raw capture carries `\r`, and a rendered one carries none —
/// that CR was an instruction to the grid, not text. It holds whatever the test
/// machine's shell decorates its prompt with, which a check for escape bytes
/// would not: the isolated daemon's shell prints no colour at all.
///
/// What the grid *does* with those bytes (wraps, overwrites, cursor moves) is
/// pinned by the unit tests in `screen.rs`, which can craft the byte stream
/// exactly. This one proves the flag reaches them.
fn capture_plain_returns_text_not_escapes(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let pane = created["pane"].as_u64().expect("new prints the pane id");
    let address = format!("%{pane}");

    daemon.run_ok(&["send", &address, "echo tty7_e2e_plain_marker", "--enter"]);

    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        let raw = daemon.run_ok(&["capture", &address, "--scrollback"]);
        let plain = daemon.run_ok(&["capture", &address, "--scrollback", "--plain"]);
        // The marker renders as soon as the shell echoes the typed command,
        // which can be before the pane has seen a single CR — ConPTY repaints
        // the input line in escape-laden bursts, and `raw` is a separate,
        // slightly earlier snapshot besides. The CR is part of what must
        // settle, not something the marker's arrival already proves.
        if plain.contains("tty7_e2e_plain_marker") && raw.contains('\r') {
            assert!(
                !plain.contains('\r'),
                "a carriage return is an instruction to the grid, not text:\n{plain:?}"
            );
            assert!(
                !plain.contains('\u{1b}'),
                "an escape survived the grid:\n{plain:?}"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the captures never settled (marker rendered, CRLF in the raw \
             bytes); last plain was:\n{plain}\nlast raw was:\n{raw:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether `newest` is what the default `capture` form makes of the last
/// segment of `whole`.
///
/// That form is not a bare slice of the ring. It puts the newest segment
/// behind the bytes that restore the modes the segments before it left on, so
/// a segment opened inside `vim` still replays on the alternate screen. A
/// shell at its prompt has modes on too — bash's bracketed paste `?2004h`,
/// ConPTY's focus reporting `?1004h` — so whenever the resize opened a segment
/// that is not empty, the answer starts with a restore that sits nowhere at
/// that spot in `whole`, and `whole.ends_with(newest)` fails on a correct
/// capture.
///
/// So this looks for the split that explains `newest` exactly: some tail of
/// it is the tail of `whole`, and what comes before that tail is the restore
/// the rest of `whole` folds to. The segment boundary is not in the CLI's
/// output, which is why every split is tried rather than one being assumed.
fn is_newest_segment_of(newest: &str, whole: &str) -> bool {
    let (newest, whole) = (newest.as_bytes(), whole.as_bytes());
    (0..=newest.len()).any(|split| {
        let (restore, segment) = newest.split_at(split);
        if !whole.ends_with(segment) {
            return false;
        }
        let mut modes = tty7_core::core::term_modes::TerminalModes::new();
        modes.feed(&whole[..whole.len() - segment.len()]);
        modes.restore_bytes().unwrap_or_default() == restore
    })
}

/// A resize must not empty `capture`.
///
/// The daemon's replay ring seals its segment on every resize and opens a new
/// one at the new geometry, and it replays every segment it holds. The default
/// form keeps "the newest segment", which on a pane that has printed nothing
/// since the resize is the empty placeholder — so `capture` answered a live
/// pane with zero bytes and exit `0`, indistinguishable from a blank one
/// (#841). Dropping byte-less segments is what fixes that.
///
/// What is asserted here is shaped by how much of that is portable. On Unix a
/// resize raises SIGWINCH and the shell repaints its prompt, so the segment the
/// resize opened is *not* empty — it holds the repaint, and the newest
/// non-empty segment is that prompt rather than the one holding the pane's
/// output. On Windows whether anything answers depends on the ConPTY build:
/// where the segment stays empty the fix reaches back to the output, and where
/// ConPTY repaints it is the prompt again. So "the default form still carries
/// the marker" holds on some hosts and not others for reasons that have
/// nothing to do with the fix, and asserting it would be asserting an accident.
///
/// What holds everywhere is the pair the fix actually guarantees: the default
/// form comes back with bytes rather than with the resize's placeholder, and it
/// is the end of what `--scrollback` returns, behind the mode restore
/// [`is_newest_segment_of`] accounts for — that second one is what would catch
/// a fix reaching for the wrong segment. The marker itself is pinned
/// against `--scrollback`, the form that promises to hold it. The segment
/// picking is pinned exactly, on every platform, by the `what_was_asked_for`
/// tests in `backend/real.rs`.
fn capture_still_answers_after_a_resize(daemon: &Daemon) {
    let mut pane = PaneClient::at(daemon.pane_endpoint())
        .spawn(
            None,
            WinSize {
                cols: 100,
                rows: 24,
                cell_w: 8,
                cell_h: 16,
            },
            None,
            Some("resize-capture-e2e".into()),
            None,
        )
        .expect("spawn a pane to resize");
    let address = format!("%{}", pane.pane_id());

    daemon.run_ok(&["send", &address, "echo tty7_e2e_resize_marker", "--enter"]);
    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        if daemon
            .run_ok(&["capture", &address, "--scrollback"])
            .contains("tty7_e2e_resize_marker")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the marker never reached the pane's replay"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    pane.resize(WinSize {
        cols: 80,
        rows: 24,
        cell_w: 8,
        cell_h: 16,
    })
    .expect("resize the pane");

    // Each capture below is its own call, so a pane still moving would have
    // them disagree for reasons that are not the fix. Reading the whole ring on
    // either side of the others and requiring the two readings to match is what
    // says the pane held still while they were taken.
    loop {
        let before = daemon.run_json(&["capture", &address, "--scrollback"]);
        let newest = daemon.run_json(&["capture", &address]);
        let plain = daemon.run_ok(&["capture", &address, "--plain", "--scrollback"]);
        let after = daemon.run_json(&["capture", &address, "--scrollback"]);

        let whole = before["text"].as_str().unwrap_or_default();
        let newest_text = newest["text"].as_str().unwrap_or_default();
        let held_still = before["text"] == after["text"]
            && whole.contains("tty7_e2e_resize_marker")
            && plain.contains("tty7_e2e_resize_marker");
        if held_still {
            assert!(
                !newest_text.is_empty(),
                "the default form answered with the empty segment the resize \
                 opened instead of the newest one holding output: {newest}"
            );
            assert!(
                newest["bytes"].as_u64().is_some_and(|n| n > 0),
                "a capture that carried text has to report the bytes it \
                 carried: {newest}"
            );
            assert!(
                is_newest_segment_of(newest_text, whole),
                "the newest segment has to be the end of the ring it came from, \
                 behind only the modes the segments before it left on, or the \
                 default form is answering with some other segment:\n\
                 newest: {newest_text:?}\nwhole: {whole:?}"
            );
            let _ = pane.detach();
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the pane never held still after the resize; last ring was:\n{whole}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `--tail` against a real pane, whose replay carries a shell prompt, escapes
/// and CRLF rather than the tidy fixtures the unit tests craft.
///
/// The contract is only "the last N lines of what the command would have
/// printed", so what is pinned is that the tail is the end of the whole answer,
/// that it holds the marker the pane printed last, and that it dropped the one
/// the pane printed first — not the exact line count, which depends on how the
/// test machine's shell decorates its prompt, and on macOS on the zsh banner
/// the runner's bash prints at startup.
///
/// The tail and the whole are separate calls, so they have to be taken while
/// the pane is holding still or they describe different moments — which is what
/// made the first version of this test flake on CI, with a tail carrying a
/// prompt line the whole capture had not caught up to yet. Reading the whole
/// answer on either side of the tail and requiring the two to match is what
/// makes the comparison a statement about `--tail`.
fn capture_tail_trims_a_real_panes_answer(daemon: &Daemon) {
    let created = daemon.run_json(&["new", &workdir()]);
    let pane = created["pane"].as_u64().expect("new prints the pane id");
    let address = format!("%{pane}");

    for n in 1..=6 {
        let line = format!("echo tty7_e2e_tail_line_{n}");
        daemon.run_ok(&["send", &address, &line, "--enter"]);
    }

    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        let before = daemon.run_ok(&["capture", &address, "--plain", "--scrollback"]);
        let tail = daemon.run_json(&[
            "capture",
            &address,
            "--plain",
            "--scrollback",
            "--tail",
            "2",
        ]);
        let after = daemon.run_ok(&["capture", &address, "--plain", "--scrollback"]);

        let tail_text = tail["text"].as_str().unwrap_or_default();
        let settled = before == after
            && before.contains("tty7_e2e_tail_line_1")
            && before.contains("tty7_e2e_tail_line_6")
            && tail_text.contains("tty7_e2e_tail_line_6");
        if settled {
            assert!(
                before.trim_end().ends_with(tail_text.trim_end()),
                "a tail has to be the end of the answer it was cut from:\n\
                 tail: {tail_text:?}\nwhole: {before:?}"
            );
            assert!(
                !tail_text.contains("tty7_e2e_tail_line_1"),
                "two lines cannot still hold the first of six:\n{tail_text:?}"
            );
            // The byte count stays the size of the replay, not of the tail —
            // that is what says a tail was taken rather than a short capture.
            assert!(
                tail["bytes"]
                    .as_u64()
                    .is_some_and(|n| n as usize > tail_text.len()),
                "--tail must not shrink the reported replay size: {tail}"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the six echoes never settled; last capture was:\n{before}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The daemon becomes a new image of itself and keeps its panes; the receipt
/// says which, by id. The new image is this test binary, which serves as the
/// daemon whenever `DAEMON_ENV` is set, as it still is across the exec.
#[cfg(unix)]
fn restart_in_place_names_every_pane_it_kept(daemon: &Daemon) {
    let first = bare_pane(daemon, "/bin/cat");
    let second = bare_pane(daemon, "/bin/cat");
    let own = std::env::current_exe().expect("own test binary path");
    let out = daemon
        .cli(&["server", "restart", "--json"])
        .env("TTY7_SERVER_EXE", &own)
        .output()
        .expect("run tty7 server restart");
    assert!(
        out.status.success(),
        "tty7 server restart failed ({}): {}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let receipt: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("tty7 server restart --json printed JSON");
    assert_eq!(receipt["in_place"], true, "{receipt}");
    assert_eq!(receipt["sessions_kept"], true, "{receipt}");
    let mut kept: Vec<u64> = receipt["panes"]["kept"]
        .as_array()
        .unwrap_or_else(|| panic!("no kept panes in {receipt}"))
        .iter()
        .map(|id| id.as_u64().expect("a pane id"))
        .collect();
    kept.sort_unstable();
    assert_eq!(kept, vec![first, second], "{receipt}");
    for list in ["lost", "unverified"] {
        assert_eq!(receipt["panes"][list], serde_json::json!([]), "{receipt}");
    }
    let running: Vec<u64> = PaneClient::at(daemon.pane_endpoint())
        .list()
        .expect("the new image answers")
        .into_iter()
        .filter(|pane| pane.alive)
        .map(|pane| pane.pane_id)
        .collect();
    assert!(
        running.contains(&first) && running.contains(&second),
        "the receipt says kept, the daemon lists {running:?}"
    );
}

/// `tty7 server` asked to do `what` with this test's own server. A server it
/// starts is this test binary, as in `restart_in_place_names_every_pane_it_kept`.
#[cfg(unix)]
fn tell_the_server(daemon: &Daemon, what: &str) {
    let own = std::env::current_exe().expect("own test binary path");
    let mut cmd = daemon.cli(&["server", what]);
    cmd.env("TTY7_SERVER_EXE", &own);
    let out = output_in_time(cmd);
    assert!(out.status.success(), "tty7 server {what}: {out:?}");
}

/// The stream has no end of its own. One that ends all the same leaves a gap,
/// and a watcher told nothing of it would take what it saw for everything.
#[cfg(unix)]
fn events_end_with_a_reason_when_their_server_goes(daemon: &Daemon) {
    for what in ["restart", "stop"] {
        let mut watcher = start(daemon, &["events", "--json"]);
        let stdout = watcher.stdout.take().expect("piped stdout");
        let (tx, lines) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                let _ = tx.send(line);
            }
        });
        // It watches once it has seen something.
        let deadline = Instant::now() + SETTLE_WITHIN;
        loop {
            assert!(Instant::now() < deadline, "no event ever arrived");
            daemon.run_ok(&["ws", "new", "evtws"]);
            if lines.recv_timeout(Duration::from_millis(500)).is_ok() {
                break;
            }
        }
        tell_the_server(daemon, what);
        let out = ended(watcher, "events");
        assert_eq!(out.status.code(), Some(1), "server {what}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("lost the server"), "{what}: {stderr}");
    }
}

/// Stands between a tty7 and the control socket of the test's server, and
/// counts how often it is asked for the agent states on each connection. That
/// is how far a wait has got, which nothing it prints says.
#[cfg(unix)]
struct Relay {
    socket: PathBuf,
    asked: std::sync::Arc<(std::sync::Mutex<Vec<usize>>, std::sync::Condvar)>,
}

#[cfg(unix)]
impl Relay {
    fn to(daemon: &Daemon) -> Relay {
        use std::os::unix::net::{UnixListener, UnixStream};
        use tty7_core::daemon::control::{ControlClientMsg, ControlRequest};

        let socket = daemon.dir.path().join("relay.sock");
        let listener = UnixListener::bind(&socket).expect("bind the relay");
        let server = daemon.control_endpoint();
        let asked = <std::sync::Arc<(std::sync::Mutex<Vec<usize>>, std::sync::Condvar)>>::default();
        let counts = asked.clone();
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                // Not there: the client is hung up on, and tries again.
                let Ok(mut server) = UnixStream::connect(&server) else {
                    continue;
                };
                let nth = {
                    let mut asked = counts.0.lock().unwrap();
                    asked.push(0);
                    asked.len() - 1
                };
                let mut answers = server.try_clone().expect("clone");
                let mut back = client.try_clone().expect("clone");
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut answers, &mut back);
                    let _ = back.shutdown(std::net::Shutdown::Both);
                });
                let counts = counts.clone();
                std::thread::spawn(move || {
                    while let Ok(msg) = ControlClientMsg::read(&mut client) {
                        if let ControlClientMsg::Request { req, .. } = &msg
                            && *req == ControlRequest::AgentStates
                        {
                            counts.0.lock().unwrap()[nth] += 1;
                            counts.1.notify_all();
                        }
                        if msg.encode(&mut server).is_err() {
                            break;
                        }
                    }
                    let _ = server.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        Relay { socket, asked }
    }

    fn until(&self, what: &str, enough: impl Fn(&[usize]) -> bool) {
        let (asked, timeout) = self
            .asked
            .1
            .wait_timeout_while(self.asked.0.lock().unwrap(), SETTLE_WITHIN, |asked| {
                !enough(asked)
            })
            .unwrap();
        assert!(!timeout.timed_out(), "{what}: {asked:?}");
    }
}

/// The server a wait asks is replaced under it, and the pane is the same one.
#[cfg(unix)]
fn a_wait_outlives_a_restart_in_place(daemon: &Daemon) {
    let pane = bare_pane(daemon, "/bin/cat");
    let address = format!("%{pane}");
    let wait = [
        "wait",
        &address,
        "--until",
        "exit",
        "--json",
        "--interval",
        "50",
    ];
    let relay = Relay::to(daemon);
    let waiting = daemon
        .cli(&wait)
        .env("TTY7_CONTROL_SOCK", &relay.socket)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run tty7 wait");
    // Which process is the pane's, it asks before the second time.
    relay.until("the wait never looked twice", |asked| {
        asked.first().is_some_and(|times| *times >= 2)
    });
    tell_the_server(daemon, "restart");
    // Only a wait that has found its pane on the new server asks for more.
    relay.until("the wait never came back", |asked| {
        asked.iter().skip(1).any(|times| *times > 0)
    });
    PaneClient::at(daemon.pane_endpoint())
        .kill(pane)
        .expect("the new server has the pane");
    let out = ended(waiting, "wait");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a report");
    assert_eq!(json["status"], "exit", "{json}");
    assert_eq!(json["matched"], true, "{json}");
}

/// A pane running `program` with no shell in front of it — so no prompt marks
/// and no line editor, just the pty's own echo. What the tests below type into
/// it comes back exactly as the pane received it.
fn bare_pane(daemon: &Daemon, program: &str) -> u64 {
    let shell = ShellSpec {
        program: program.into(),
        args: Vec::new(),
        args_are_tty7_defaults: false,
    };
    let session = PaneClient::at(daemon.pane_endpoint())
        .spawn(
            None,
            WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 16,
            },
            Some(shell),
            Some("bare-pane-e2e".into()),
            None,
        )
        .unwrap_or_else(|e| panic!("spawn {program}: {e}"));
    let pane = session.pane_id();
    session.detach().expect("leave the bare pane running");
    pane
}

/// Block until the pane's shell has drawn its first prompt: before that there
/// are no marks for `exec` to follow, and it refuses rather than guesses.
fn await_prompt(daemon: &Daemon, address: &str) {
    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        let procs = daemon.run_json(&["procs", address]);
        if procs["context"]["at_prompt"].as_bool() == Some(true) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the shell never reported a prompt; last procs: {procs}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn exec_returns_the_commands_output_and_exit_code(daemon: &Daemon) {
    // The marks come from tty7's integration for zsh/bash/fish/nushell/pwsh;
    // the shell a Windows runner defaults to is not one this can count on.
    if cfg!(windows) {
        return;
    }
    let created = daemon.run_json(&["new", &workdir()]);
    let pane = created["pane"].as_u64().expect("new prints the pane id");
    let address = format!("%{pane}");
    await_prompt(daemon, &address);

    // `sh -c` so the exit code does not depend on which shell the pane runs.
    let out = daemon.run(&[
        "exec",
        &address,
        "--timeout",
        "60",
        "--",
        "sh",
        "-c",
        "'echo tty7_e2e_exec_$((6*7)); exit 3'",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "exec exits with the command's code; stdout {stdout:?}, stderr {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("tty7_e2e_exec_42"), "{stdout:?}");
    assert!(
        !stdout.contains("6*7") && !stdout.contains("exit 3"),
        "the typed line is not the command's output: {stdout:?}"
    );

    // From the first line on, however many came after it.
    let out = daemon.run_ok(&["exec", &address, "--timeout", "60", "--", "seq", "12000"]);
    let said: Vec<&str> = out.lines().map(str::trim_end).collect();
    assert_eq!((said.len(), said[0]), (12_000, "1"), "{:?}", said.last());

    // The pane is back at its prompt, so it takes the next one straight away.
    // `--json` ahead of `--`: after it, it would be an argument to `true`.
    let out = daemon.run_ok(&["exec", &address, "--json", "--timeout", "60", "--", "true"]);
    let json: serde_json::Value = serde_json::from_str(&out).expect("--json prints JSON");
    assert_eq!(json["exit"], 0, "{json}");
    assert_eq!(json["exit_code_known"], true, "{json}");
    assert_eq!(json["pane"], pane, "{json}");
    assert_eq!(
        json["output"], "",
        "a command that prints nothing has nothing to show — not the shell's \
         prompt preparation: {json}"
    );
}

fn exec_refuses_a_pane_with_no_prompt_marks(daemon: &Daemon) {
    if cfg!(windows) {
        return;
    }
    let pane = bare_pane(daemon, "/bin/cat");
    let out = daemon.run(&["exec", &format!("%{pane}"), "--", "echo", "never"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("shell-integration"), "{stderr}");
    // Refused before typing: nothing reached the pane.
    let seen = daemon.run_ok(&["capture", &format!("%{pane}"), "--scrollback"]);
    assert!(!seen.contains("never"), "{seen:?}");
}

/// `tty7 args` started, its output kept for [`ended`].
fn start(daemon: &Daemon, args: &[&str]) -> Child {
    daemon
        .cli(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("could not run tty7 {args:?}: {e}"))
}

/// What `child` came to, once the pane it was following has been closed.
fn ended(mut child: Child, what: &str) -> Output {
    let deadline = Instant::now() + CLOSE_WITHIN;
    while child.try_wait().expect("ask after tty7").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} still waits {CLOSE_WITHIN:?} after its pane was closed");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().expect("tty7's output")
}

/// Both follow a command in a pane until it is over. The pane being closed
/// under them, by a window or by `tty7 pane close`, is over too: before,
/// neither heard of it, and both waited for good.
fn run_and_exec_end_when_their_pane_is_closed(daemon: &Daemon) {
    let listed = || -> Vec<u64> {
        daemon.run_json(&["pane", "ls", "--all"])["panes"]
            .as_array()
            .expect("pane ls --json lists panes")
            .iter()
            .filter_map(|p| p["pane"].as_u64())
            .collect()
    };
    let before = listed();
    let command = one_shot(if cfg!(windows) {
        "ping -n 600 127.0.0.1 >nul"
    } else {
        "sleep 600"
    });
    let mut args: Vec<&str> = vec!["run", "--json", "--"];
    args.extend(command.iter().map(String::as_str));
    let run = start(daemon, &args);
    let deadline = Instant::now() + SETTLE_WITHIN;
    let pane = loop {
        if let Some(new) = listed().into_iter().find(|p| !before.contains(p)) {
            break new;
        }
        assert!(Instant::now() < deadline, "run never opened its pane");
        std::thread::sleep(Duration::from_millis(100));
    };
    daemon.run_ok(&["pane", "close", &format!("%{pane}")]);
    let out = ended(run, "run");
    assert_eq!(
        out.status.code(),
        Some(1),
        "run fails with the code of its command: {out:?}",
    );
    // After what the pane printed, which on Windows a console does unasked.
    let report = out.stdout.windows(2).rposition(|two| two == b"{\"");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout[report.unwrap_or(0)..]).expect("run --json prints JSON");
    assert_eq!(json["pane"], pane, "{json}");

    // `exec` needs a shell with prompt marks; see
    // `exec_returns_the_commands_output_and_exit_code`.
    if cfg!(windows) {
        return;
    }
    let created = daemon.run_json(&["new", &workdir()]);
    let pane = created["pane"].as_u64().expect("new prints the pane id");
    let address = format!("%{pane}");
    await_prompt(daemon, &address);
    let exec = start(daemon, &["exec", &address, "--json", "--", "sleep", "600"]);
    let deadline = Instant::now() + SETTLE_WITHIN;
    while daemon.run_json(&["procs", &address])["context"]["at_prompt"] != false {
        assert!(Instant::now() < deadline, "exec never typed its command");
        std::thread::sleep(Duration::from_millis(100));
    }
    daemon.run_ok(&["pane", "close", &address]);
    let out = ended(exec, "exec");
    assert_eq!(out.status.code(), Some(1), "exec reports it: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("exited before its shell"), "{stderr}");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("exec --json prints JSON");
    assert_eq!(json["pane_exited"], true, "{json}");
}

fn send_via_stdin(daemon: &Daemon, args: &[&str], input: &[u8]) -> Output {
    let mut child = daemon
        .cli(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("could not run tty7 {args:?}: {e}"));
    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(input)
        .expect("feed tty7's stdin");
    child.wait_with_output().expect("tty7 ran to completion")
}

fn await_capture(daemon: &Daemon, address: &str, marker: &str) -> String {
    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        let seen = daemon.run_ok(&["capture", address, "--scrollback"]);
        if seen.contains(marker) {
            return seen;
        }
        assert!(
            Instant::now() < deadline,
            "{marker:?} never showed up; last capture:\n{seen}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn send_stdin_delivers_bytes_it_never_echoes(daemon: &Daemon) {
    if cfg!(windows) {
        return;
    }
    let pane = bare_pane(daemon, "/bin/cat");
    let address = format!("%{pane}");
    let out = send_via_stdin(
        daemon,
        &["send", &address, "--stdin", "--json"],
        b"tty7_e2e_stdin_secret\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !stdout.contains("tty7_e2e_stdin_secret"),
        "the payload must not come back in the report: {stdout}"
    );
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("--json prints JSON");
    assert_eq!(json["source"], "stdin", "{json}");
    assert_eq!(json["bytes"], 22, "{json}");
    await_capture(daemon, &address, "tty7_e2e_stdin_secret");
}

fn send_paste_asks_the_pane_for_its_bracketed_paste_mode(daemon: &Daemon) {
    if cfg!(windows) {
        return;
    }
    let pane = bare_pane(daemon, "/bin/cat");
    let address = format!("%{pane}");

    // Off to begin with: nothing in the pane has asked for it.
    let two_lines = "tty7_e2e_one\ntty7_e2e_two";
    let out = daemon.run(&["send", &address, two_lines, "--paste", "--json"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("the text went unframed"), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(json["bracketed_paste_mode"], false, "{json}");
    assert_eq!(json["bracketed"], false, "{json}");
    await_capture(daemon, &address, "tty7_e2e_two");

    // `cat` hands back what it reads, so the program in the pane is now the
    // one that switched mode 2004 on — the daemon sees it in the output.
    let out = send_via_stdin(daemon, &["send", &address, "--stdin"], b"\x1b[?2004h\n");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + SETTLE_WITHIN;
    loop {
        let procs = daemon.run_json(&["procs", &address]);
        if procs["context"]["bracketed_paste"].as_bool() == Some(true) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the pane never reported bracketed paste on: {procs}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let json = daemon.run_json(&["send", &address, "tty7_e2e_framed", "--paste"]);
    assert_eq!(json["bracketed"], true, "{json}");
    // The frame reached the pty: cat's echo of it carries the opener's tail.
    let seen = await_capture(daemon, &address, "tty7_e2e_framed");
    assert!(seen.contains("[200~"), "{seen:?}");
}

/// `worktree new` end to end against a real server: the checkout, its
/// `.worktreeinclude` copy, the tab, and `.tty7/setup` actually running in
/// that tab with its variables; then `ls` sees the pane in it, and `rm` will
/// not take the checkout from under the pane unless told to.
fn worktree_new_sets_up_the_checkout_and_rm_takes_it_down(daemon: &Daemon) {
    // The setup script is a POSIX executable; Windows has no `env` to run it.
    if cfg!(windows) {
        return;
    }
    let repo_dir = tempfile::tempdir().expect("temp repo");
    let repo = repo_dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::write(repo.join(".gitignore"), ".env\nsetup-ran\n").unwrap();
    std::fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
    std::fs::create_dir(repo.join(".tty7")).unwrap();
    let script = repo.join(".tty7/setup");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"$TTY7_PORT $TTY7_WORKTREE_NAME\" > setup-ran\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    std::fs::write(repo.join(".env"), "SECRET=1\n").unwrap();

    let ws = daemon.run_json(&["new", &workdir()]);
    let ws = ws["id"].as_str().expect("new prints the workspace id");
    let repo_arg = repo.to_str().unwrap();
    let untypeable = daemon.run(&[
        "worktree", "new", "e2e-tab", "--ws", ws, "--repo", repo_arg, "--agent", "claude",
        "--task", "a\tb",
    ]);
    assert!(!untypeable.status.success(), "a tab was typed at a prompt");
    assert!(
        !repo.join(".tty7/worktrees").exists(),
        "and a worktree made for it"
    );
    let made = daemon.run_json(&["worktree", "new", "e2e-wt", "--ws", ws, "--repo", repo_arg]);
    let path = std::path::PathBuf::from(made["path"].as_str().expect("new prints the path"));
    let pane = made["pane"].as_u64().expect("worktree new prints the pane");
    let port = made["port"].as_u64().expect("worktree new prints the port");
    assert_eq!(made["setup"], true, "{made}");
    assert_eq!(
        std::fs::read_to_string(path.join(".env")).unwrap(),
        "SECRET=1\n"
    );

    let ran = path.join("setup-ran");
    let deadline = Instant::now() + SETTLE_WITHIN;
    let written = loop {
        let text = std::fs::read_to_string(&ran).unwrap_or_default();
        if text.ends_with('\n') {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "setup never ran; the pane shows:\n{}",
            daemon.run_ok(&["capture", &format!("%{pane}"), "--scrollback"])
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(written, format!("{port} e2e-wt\n"));

    let listed = daemon.run_json(&["worktree", "ls", "--repo", repo_arg]);
    let rows = listed["worktrees"].as_array().expect("ls lists worktrees");
    assert_eq!(rows.len(), 2, "{listed}");
    assert_eq!(rows[1]["managed"], true, "{listed}");
    assert_eq!(rows[1]["panes"][0].as_u64(), Some(pane), "{listed}");

    let refused = daemon.run(&["worktree", "rm", "e2e-wt", "--repo", repo_arg]);
    assert!(
        !refused.status.success(),
        "rm took the checkout from under its pane"
    );
    assert!(path.exists());

    let rm = [
        "worktree",
        "rm",
        "e2e-wt",
        "--repo",
        repo_arg,
        "--close-panes",
    ];
    // A repository of its own is in no snapshot. Refusing over it leaves the
    // pane alone too.
    let own = path.join("own");
    git(&["init", "-q", own.to_str().unwrap()]);
    let refused = daemon.run(&[&rm[..], &["--force"]].concat());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("own (a git"),
        "{said}"
    );
    let listed = daemon.run_json(&["worktree", "ls", "--repo", repo_arg]);
    assert_eq!(
        listed["worktrees"][1]["panes"][0].as_u64(),
        Some(pane),
        "{listed}"
    );
    std::fs::remove_dir_all(own).unwrap();

    // Nor does a change git was told not to look at, which shows only once
    // the removal is under way.
    let hidden = ".worktreeinclude";
    let tracked = path.join(hidden);
    let before = std::fs::read(&tracked).unwrap();
    git(&[
        "-C",
        path.to_str().unwrap(),
        "update-index",
        "--skip-worktree",
        hidden,
    ]);
    std::fs::write(&tracked, "mine").unwrap();
    let refused = daemon.run(&rm);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("uncommitted"),
        "{said}"
    );
    let listed = daemon.run_json(&["worktree", "ls", "--repo", repo_arg]);
    assert_eq!(
        listed["worktrees"][1]["panes"][0].as_u64(),
        Some(pane),
        "{listed}"
    );
    std::fs::write(&tracked, before).unwrap();

    let holds = |daemon: &Daemon| {
        let panes = daemon.run_json(&["pane", "ls", ws]);
        let mut held = panes["panes"].as_array().expect("pane ls lists").iter();
        held.any(|p| p["pane"].as_u64() == Some(pane))
    };
    assert!(holds(daemon), "the tab of the worktree is in the layout");
    let removed = daemon.run_json(&rm);
    assert_eq!(removed["snapshot"], "refs/tty7/trash/e2e-wt", "{removed}");
    assert!(!path.exists());
    assert!(!holds(daemon), "a window would put the tab up again");
}

fn run_owned(daemon: &Daemon, args: &[String]) -> Output {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    daemon.run(&refs)
}

fn run_owned_json(daemon: &Daemon, args: &[String]) -> serde_json::Value {
    let mut full = args.to_vec();
    full.push("--json".into());
    let out = run_owned(daemon, &full);
    assert!(
        out.status.success(),
        "tty7 {args:?} --json failed ({}): {}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "tty7 {args:?} --json printed no JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn trace_fixture_path() -> String {
    std::env::current_exe()
        .expect("own fixture path")
        .to_string_lossy()
        .into_owned()
}

fn session_by_id<'a>(listed: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    listed["agent_sessions"]
        .as_array()
        .expect("agent_sessions list")
        .iter()
        .find(|session| session["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("no session {id} in {listed}"))
}

fn session_by_title<'a>(listed: &'a serde_json::Value, title: &str) -> &'a serde_json::Value {
    listed["agent_sessions"]
        .as_array()
        .expect("agent_sessions list")
        .iter()
        .find(|session| session["title"].as_str() == Some(title))
        .unwrap_or_else(|| panic!("no session titled {title:?} in {listed}"))
}

fn agent_session_commands_round_trip(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "agentws"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let project_dir = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(project_dir.path()).unwrap();
    let project_str = project.to_string_lossy().into_owned();

    let started = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "start".into(),
            "--agent".into(),
            "Claude-Code".into(),
            "--title".into(),
            "parser fix".into(),
            "--workspace".into(),
            ws_id.clone(),
            "--project".into(),
            project_str.clone(),
            "--cwd".into(),
            project_str.clone(),
            "--external-id".into(),
            " ext-1 ".into(),
            "--external-sub-id".into(),
            "sub-1".into(),
            "--instance".into(),
            " inst-1 ".into(),
            "--resumable".into(),
            "--reported-by".into(),
            "trace".into(),
        ],
    );
    let id = started["id"].as_str().expect("id").to_string();
    assert_eq!(started["revision"], 1);
    assert_eq!(started["created"], true);
    assert_eq!(started["applied"], true);
    assert!(
        id.parse::<tty7_core::core::agent_session::AgentSessionId>()
            .is_ok(),
        "daemon id is a UUID: {id}"
    );

    let show = run_owned_json(daemon, &["agent-session".into(), "show".into(), id.clone()]);
    let summary = &show["agent_session"];
    assert_eq!(summary["id"], id);
    assert_eq!(summary["workspace"], ws_id);
    assert_eq!(summary["agent"], "claude");
    assert_eq!(summary["title"], "parser fix");
    assert_eq!(summary["project_root"], project_str);
    assert_eq!(
        summary["group"],
        serde_json::json!({"kind": "repo", "root": project_str})
    );
    assert_eq!(summary["cwd"], project_str);
    assert_eq!(summary["external_id"], "ext-1");
    assert_eq!(summary["external_sub_id"], "sub-1");
    assert_eq!(summary["instance"], "inst-1");
    assert_eq!(summary["resumable"], true);
    assert_eq!(summary["reported_by"], "trace");
    assert_eq!(summary["phase"], "starting");
    assert_eq!(summary["status"], "idle");
    assert!(summary.get("parent").is_none());

    // Events cover the frozen vocabulary and update summary fields.
    let prompt = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "prompt".into(),
            "--text".into(),
            "do the work".into(),
        ],
    );
    assert_eq!(prompt["applied"], true);
    assert_eq!(prompt["created"], false);

    let activity = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "activity".into(),
            "--phase".into(),
            "start".into(),
            "--tool".into(),
            "Bash".into(),
            "--summary".into(),
            "cargo test".into(),
        ],
    );
    assert_eq!(activity["applied"], true);
    let show = run_owned_json(daemon, &["agent-session".into(), "show".into(), id.clone()]);
    assert_eq!(show["agent_session"]["phase"], "running");
    assert_eq!(show["agent_session"]["status"], "working");
    assert_eq!(show["agent_session"]["current"], "cargo test");

    let waiting = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "waiting".into(),
            "--waiting-kind".into(),
            "permission".into(),
            "--summary".into(),
            "allow bash?".into(),
            "--request-id".into(),
            "req-1".into(),
        ],
    );
    assert_eq!(waiting["applied"], true);
    let show = run_owned_json(daemon, &["agent-session".into(), "show".into(), id.clone()]);
    assert_eq!(show["agent_session"]["status"], "waiting");
    assert_eq!(show["agent_session"]["waiting"]["kind"], "permission");
    assert_eq!(show["agent_session"]["waiting"]["request_id"], "req-1");

    // An active session rejects dismiss with the frozen reason.
    let refused = daemon.run(&["agent-session", "dismiss", &id]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("agent session is active; only ended or lost sessions can be dismissed"),
        "{stderr}"
    );

    let reply = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "reply".into(),
            "--text".into(),
            "finished".into(),
        ],
    );
    assert_eq!(reply["applied"], true);
    let turn_done = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "turn-done".into(),
        ],
    );
    assert_eq!(turn_done["applied"], true);

    // A duplicate Start event is ignored, not applied.
    let duplicate_start = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "start".into(),
        ],
    );
    assert_eq!(duplicate_start["applied"], false);

    let ended = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "end".into(),
            id.clone(),
            "--outcome".into(),
            "succeeded".into(),
            "--message".into(),
            "wrapped up".into(),
        ],
    );
    assert_eq!(ended["applied"], true);
    let stale_event = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            id.clone(),
            "error".into(),
            "--message".into(),
            "late".into(),
        ],
    );
    assert_eq!(stale_event["applied"], false);

    let show = run_owned_json(daemon, &["agent-session".into(), "show".into(), id.clone()]);
    assert_eq!(show["agent_session"]["phase"], "ended");
    assert_eq!(show["agent_session"]["status"], "done");
    assert_eq!(show["agent_session"]["outcome"], "succeeded");
    assert!(show["agent_session"].get("current").is_none());

    let log = run_owned_json(daemon, &["agent-session".into(), "log".into(), id.clone()]);
    assert_eq!(log["id"], id);
    assert_eq!(log["truncated"], false);
    let entries = log["entries"].as_array().expect("entries");
    let kinds: Vec<&str> = entries
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "start",
            "prompt",
            "activity",
            "waiting",
            "reply",
            "turn_done",
            "error",
            "end"
        ],
        "{log}"
    );
    assert_eq!(entries[6]["message"], "wrapped up");
    assert_eq!(entries[7]["outcome"], "succeeded");

    let tail = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "log".into(),
            id.clone(),
            "--limit".into(),
            "2".into(),
        ],
    );
    let tail_entries = tail["entries"].as_array().expect("tail entries");
    assert_eq!(tail_entries.len(), 2);
    assert_eq!(tail["truncated"], true);
    assert_eq!(tail_entries[1]["seq"], entries[7]["seq"]);

    // The dedicated `event ... end` path also finalizes a session.
    let second = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "start".into(),
            "--agent".into(),
            "pi".into(),
            "--workspace".into(),
            ws_id.clone(),
            "--title".into(),
            "event ended".into(),
        ],
    );
    let second_id = second["id"].as_str().unwrap().to_string();
    let event_end = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            second_id.clone(),
            "end".into(),
        ],
    );
    assert_eq!(event_end["applied"], true);
    let show = run_owned_json(
        daemon,
        &["agent-session".into(), "show".into(), second_id.clone()],
    );
    assert_eq!(show["agent_session"]["phase"], "ended");
    assert_eq!(show["agent_session"]["outcome"], "unknown");

    // ls reads the machine tree and filters by workspace.
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let listed_ids: Vec<&str> = listed["agent_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["id"].as_str().unwrap())
        .collect();
    assert!(listed_ids.contains(&id.as_str()), "{listed}");
    assert!(listed_ids.contains(&second_id.as_str()), "{listed}");
    let filtered = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "ls".into(),
            "--workspace".into(),
            ws_id.clone(),
        ],
    );
    assert_eq!(filtered["agent_sessions"].as_array().unwrap().len(), 2);

    // A parent/session conflict is a usage error (exit 2), not a daemon error.
    let conflict = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--parent",
        "%1",
        "--session",
        "00000000-0000-4000-8000-000000000001",
    ]);
    assert_eq!(conflict.status.code(), Some(2), "{conflict:?}");
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("different parents"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    // Dismiss is JSON-visible and removes the row.
    let dismissed = run_owned_json(
        daemon,
        &["agent-session".into(), "dismiss".into(), id.clone()],
    );
    assert_eq!(dismissed, serde_json::json!({"id": id, "dismissed": true}));
    let gone = daemon.run(&["agent-session", "show", &id]);
    assert_eq!(gone.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&gone.stderr).contains("no such agent session"),
        "{}",
        String::from_utf8_lossy(&gone.stderr)
    );

    // Human start prints the session id; --quiet suppresses success output.
    let human_start = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
    ]);
    assert!(human_start.status.success(), "{human_start:?}");
    let human_id = String::from_utf8_lossy(&human_start.stdout)
        .trim()
        .to_string();
    assert!(
        human_id
            .parse::<tty7_core::core::agent_session::AgentSessionId>()
            .is_ok(),
        "{human_id:?}"
    );
    assert!(human_start.stderr.is_empty());
    let quiet_start = daemon.run(&[
        "--quiet",
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
    ]);
    assert!(quiet_start.status.success());
    assert!(quiet_start.stdout.is_empty());
}

fn trace_is_transparent_and_reports_lifecycle(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "tracews"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let expected_out = trace_fixture_stdout();
    let expected_err = trace_fixture_stderr();

    // Binary/large stdout with no trailing newline, stderr bytes, exit code 7.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "generic",
        "--workspace",
        &ws_id,
        "--name",
        "bytes",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "7",
    ]);
    let out = cmd.output().expect("run trace");
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(
        out.stdout, expected_out,
        "stdout bytes must pass through unchanged"
    );
    assert_eq!(out.stderr, expected_err, "normal mode adds no tty7 bytes");

    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let summary = session_by_title(&listed, "bytes");
    assert_eq!(summary["agent"], "generic");
    assert_eq!(summary["phase"], "ended");
    assert_eq!(summary["outcome"], "failed");
    assert_eq!(summary["reported_by"], "trace");
    assert_eq!(summary["workspace"], ws_id);
    assert!(
        summary["instance"]
            .as_str()
            .is_some_and(|instance| instance.starts_with("trace-")),
        "{summary}"
    );

    // --json and --quiet do not change child stdout/stderr or the exit code.
    for flag in ["--json", "--quiet"] {
        let out = daemon
            .cli(&[
                flag,
                "trace",
                "--agent",
                "generic",
                "--workspace",
                &ws_id,
                "--",
                &fixture,
                TRACE_FIXTURE_ARG,
                "bytes",
                "0",
            ])
            .output()
            .expect("run trace bytes 0");
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(out.stdout, expected_out);
        assert_eq!(out.stderr, expected_err, "{flag}");
    }
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let zero = listed["agent_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|session| session["outcome"] == "succeeded")
        .expect("successful trace row");
    assert_eq!(zero["phase"], "ended");

    // Signal termination exits 128+signal and maps to cancelled.
    #[cfg(unix)]
    {
        let out = daemon
            .cli(&[
                "trace",
                "--agent",
                "generic",
                "--workspace",
                &ws_id,
                "--name",
                "signalled",
                "--",
                &fixture,
                TRACE_FIXTURE_ARG,
                "signal",
                "15",
            ])
            .output()
            .expect("run signalled trace");
        assert_eq!(out.status.code(), Some(143), "{out:?}");
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let signal = session_by_title(&listed, "signalled");
        assert_eq!(signal["outcome"], "cancelled");
        assert_eq!(signal["phase"], "ended");
    }

    // Spawn failure exits 127 after Start succeeded, and reports End(failed).
    let out = daemon.run(&[
        "trace",
        "--agent",
        "generic",
        "--workspace",
        &ws_id,
        "--name",
        "spawn fail",
        "--",
        "/definitely/not/a/real/tty7-trace-program",
    ]);
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let spawn_fail = session_by_title(&listed, "spawn fail");
    assert_eq!(spawn_fail["phase"], "ended", "{spawn_fail}");
    assert_eq!(spawn_fail["outcome"], "failed", "{spawn_fail}");
    assert_eq!(spawn_fail["reported_by"], "trace", "{spawn_fail}");
    assert_eq!(spawn_fail["workspace"], ws_id, "{spawn_fail}");

    // Environment: TTY7_TRACED=1 is set and the rest is preserved.
    let out = daemon
        .cli(&[
            "trace",
            "--agent",
            "generic",
            "--workspace",
            &ws_id,
            "--",
            &fixture,
            TRACE_FIXTURE_ARG,
            "env",
        ])
        .env("TRACE_KEEP", "kept")
        .output()
        .expect("run env fixture");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1|kept\n");
    assert!(out.stderr.is_empty());

    // Trace hands a new Pi session the same reserved id the daemon stores,
    // plus the opt-in input env and private queue directory.
    let script = r#"printf '%s|%s|%s|%s' "$TTY7_TRACED" "$TTY7_AGENT_INPUT" "$TTY7_AGENT_SESSION_ID" "$TTY7_AGENT_INPUT_QUEUE_DIR""#;
    let out = daemon
        .cli(&[
            "trace",
            "--agent",
            "pi",
            "--workspace",
            &ws_id,
            "--name",
            "input env",
            "--",
            "/bin/sh",
            "-c",
            script,
        ])
        .output()
        .expect("run input env trace");
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let printed = String::from_utf8(out.stdout).expect("utf8 env output");
    let fields: Vec<&str> = printed.split('|').collect();
    assert_eq!(fields.len(), 4, "{printed}");
    assert_eq!(fields[0], "1");
    assert_eq!(fields[1], "1");
    let env_id = fields[2];
    env_id
        .parse::<tty7_core::core::agent_session::AgentSessionId>()
        .expect("canonical session id");
    assert_eq!(
        fields[3],
        daemon
            .dir
            .path()
            .join("agent-session-input")
            .to_string_lossy()
    );
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let input_env = session_by_title(&listed, "input env");
    assert_eq!(input_env["id"], env_id, "{listed}");

    // Another known agent gets none, neither its own nor the one of the session
    // that this trace runs in: a Pi which it starts would inherit it. What is
    // not known may be a Pi, and gets its own.
    let inside = |flags: &[&str]| {
        let mut args = vec!["trace", "--workspace", &ws_id];
        args.extend(flags);
        args.extend(["--", "/bin/sh", "-c", script]);
        let out = daemon
            .cli(&args)
            .env("TTY7_AGENT_INPUT", "1")
            .env("TTY7_AGENT_SESSION_ID", env_id)
            .env("TTY7_AGENT_INPUT_QUEUE_DIR", "/of/another/session")
            .output()
            .expect("run trace inside a traced session");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).expect("utf8 env output")
    };
    assert_eq!(inside(&["--agent", "claude"]), "1|||");
    assert_eq!(inside(&["--agent", "claude", "--adapter", "pi"]), "1|||");
    // Nor when the command itself is called `pi`: the session is Claude's.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let pi = daemon.dir.path().join("pi");
        std::fs::write(&pi, format!("#!/bin/sh\n{script}\n")).expect("write a pi");
        std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pi = pi.to_string_lossy();
        let args = [
            "trace",
            "--agent",
            "claude",
            "--workspace",
            &ws_id,
            "--",
            &pi,
        ];
        let out = daemon.cli(&args).output().expect("run a pi as claude");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "1|||", "{out:?}");
    }
    for flags in [&[][..], &["--agent", "reviewer"]] {
        let printed = inside(flags);
        let own: Vec<&str> = printed.split('|').collect();
        assert_eq!((own[1], own[3]), ("1", fields[3]), "{flags:?}: {printed}");
        assert_ne!(own[2], env_id, "{flags:?}");
        assert!(!own[2].is_empty(), "{flags:?}: {printed}");
    }

    // stdin is inherited by the child unchanged.
    let payload = b"\x00stdin-\xff-payload\nno-newline";
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "generic",
        "--workspace",
        &ws_id,
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "stdin",
    ]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn trace stdin");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload)
        .expect("write child stdin");
    let out = child.wait_with_output().expect("wait trace stdin");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, payload);
    assert!(out.stderr.is_empty());
}

fn trace_defaults_ownership_and_merges_identity(daemon: &Daemon) {
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();
    let neutral_str = neutral.to_string_lossy().into_owned();
    let project_dir = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(project_dir.path()).unwrap();
    let project_str = project.to_string_lossy().into_owned();
    let fixture = trace_fixture_path();

    let created = daemon.run_json(&["new", &neutral_str]);
    let ws_id = created["id"].as_str().expect("ws id").to_string();
    let pane = created["pane"].as_u64().expect("pane");

    // ptrek-style: isolated home/neutral cwd, parent and workspace from
    // TTY7_PANE/TTY7_WS, project supplied explicitly.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "pi",
        "--project",
        &project_str,
        "--name",
        "orchestrated",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "noop",
    ]);
    cmd.current_dir(&neutral)
        .env("TTY7_PANE", pane.to_string())
        .env("TTY7_WS", ws_id.clone());
    let out = cmd.output().expect("run trace ptrek");
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());

    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let orchestrated = session_by_title(&listed, "orchestrated");
    let orchestrated_id = orchestrated["id"].as_str().unwrap().to_string();
    assert_eq!(orchestrated["agent"], "pi");
    assert_eq!(
        orchestrated["parent"],
        serde_json::json!({"kind": "pane", "pane": pane})
    );
    assert_eq!(orchestrated["workspace"], ws_id);
    assert_eq!(orchestrated["project_root"], project_str);
    assert_eq!(
        orchestrated["group"],
        serde_json::json!({"kind": "repo", "root": project_str})
    );
    assert_eq!(orchestrated["cwd"], neutral_str);
    assert_eq!(orchestrated["phase"], "ended");
    assert_eq!(orchestrated["outcome"], "succeeded");

    // Explicit --workspace/--session override env defaults; a session parent
    // inherits its project/group.
    let ws2 = daemon.run_json(&["ws", "new", "override"]);
    let ws2_id = ws2["id"].as_str().expect("ws2 id").to_string();
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "claude-code",
        "--workspace",
        &ws2_id,
        "--session",
        &orchestrated_id,
        "--name",
        "child",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "noop",
    ]);
    cmd.current_dir(&neutral)
        .env("TTY7_PANE", pane.to_string())
        .env("TTY7_WS", ws_id.clone());
    let out = cmd.output().expect("run trace child");
    assert!(out.status.success(), "{out:?}");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let child = session_by_title(&listed, "child");
    assert_eq!(child["agent"], "claude");
    assert_eq!(child["workspace"], ws2_id);
    assert_eq!(
        child["parent"],
        serde_json::json!({"kind": "session", "id": orchestrated_id})
    );
    assert_eq!(child["project_root"], project_str);
    assert_eq!(
        child["group"],
        serde_json::json!({"kind": "repo", "root": project_str})
    );

    // --external-id without --instance merges wrappers on the same key.
    let run_trace = |extra: &[&str], name: &str| {
        let mut args: Vec<&str> = vec![
            "trace",
            "--agent",
            "generic",
            "--workspace",
            &ws_id,
            "--name",
            name,
        ];
        args.extend_from_slice(extra);
        args.push("--");
        args.push(&fixture);
        args.push(TRACE_FIXTURE_ARG);
        args.push("noop");
        let out = daemon.cli(&args).current_dir(&neutral).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    run_trace(&["--external-id", "ext-merge"], "merge one");
    run_trace(&["--external-id", "ext-merge"], "merge two");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let merged: Vec<&serde_json::Value> = listed["agent_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|session| session["external_id"] == "ext-merge")
        .collect();
    assert_eq!(merged.len(), 1, "same external id merges: {listed}");
    assert!(merged[0].get("instance").is_none(), "{listed}");
    assert_eq!(merged[0]["title"], "merge two");

    run_trace(&["--external-id", "ext-sep", "--instance", "a"], "sep a");
    run_trace(&["--external-id", "ext-sep", "--instance", "b"], "sep b");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let separate: Vec<&serde_json::Value> = listed["agent_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|session| session["external_id"] == "ext-sep")
        .collect();
    assert_eq!(
        separate.len(),
        2,
        "distinct instances never merge: {listed}"
    );
    let instances: Vec<&str> = separate
        .iter()
        .map(|session| session["instance"].as_str().unwrap())
        .collect();
    assert!(
        instances.contains(&"a") && instances.contains(&"b"),
        "{listed}"
    );

    // Fresh wrappers without --external-id get distinct generated instances.
    run_trace(&[], "fresh one");
    run_trace(&[], "fresh two");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let fresh: Vec<&serde_json::Value> = listed["agent_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|session| matches!(session["title"].as_str(), Some("fresh one" | "fresh two")))
        .collect();
    assert_eq!(fresh.len(), 2, "{listed}");
    assert_ne!(fresh[0]["instance"], fresh[1]["instance"]);

    // cwd inside a repository resolves its project root and Repo group.
    let repo_dir = tempfile::tempdir().unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo_dir.path())
        .output()
        .expect("run git init");
    assert!(git.status.success(), "{git:?}");
    let commit = Command::new("git")
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "init",
        ])
        .current_dir(repo_dir.path())
        .output()
        .expect("run git commit");
    assert!(commit.status.success(), "{commit:?}");
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();
    let out = daemon
        .cli(&[
            "trace",
            "--agent",
            "generic",
            "--workspace",
            &ws_id,
            "--name",
            "repo cwd",
            "--",
            &fixture,
            TRACE_FIXTURE_ARG,
            "noop",
        ])
        .current_dir(&repo)
        .output()
        .expect("run trace repo cwd");
    assert!(out.status.success(), "{out:?}");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let repo_session = session_by_title(&listed, "repo cwd");
    assert_eq!(repo_session["project_root"], repo_str);
    assert_eq!(
        repo_session["group"],
        serde_json::json!({"kind": "repo", "root": repo_str})
    );
}

fn log_kinds(log: &serde_json::Value) -> Vec<&str> {
    log["entries"]
        .as_array()
        .expect("log entries")
        .iter()
        .map(|entry| entry["kind"].as_str().expect("entry kind"))
        .collect()
}

fn log_events<'a>(log: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
    log["entries"]
        .as_array()
        .expect("log entries")
        .iter()
        .filter(|entry| entry["kind"].as_str() == Some(kind))
        .collect()
}

#[cfg(unix)]
fn fake_agent(dir: &std::path::Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::os::unix::fs::symlink(std::env::current_exe().expect("fixture path"), &path)
        .expect("symlink fake agent");
    path
}

fn trace_agent_streams_report_events_and_pass_bytes_through(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "streamws"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();

    // Pi --mode json: metadata, prompt, tool start/end, error, reply, settled.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--name",
        "pi stream",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent",
        "pi",
        "0",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run pi trace");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        out.stdout,
        PI_FIXTURE.as_bytes(),
        "pi stdout bytes unchanged"
    );
    assert_eq!(out.stderr, b"AGENT-STDERR:pi", "pi stderr passed through");

    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let pi = session_by_title(&listed, "pi stream");
    let pi_id = pi["id"].as_str().unwrap().to_string();
    assert_eq!(pi["agent"], "pi");
    assert_eq!(pi["workspace"], ws_id);
    assert_eq!(pi["external_id"], "pi-session-001");
    assert_eq!(pi["cwd"], "/workspace/demo");
    assert_eq!(pi["phase"], "ended");
    assert_eq!(pi["outcome"], "succeeded");
    assert_eq!(pi["reported_by"], "trace");
    assert_eq!(pi["revision"], 11, "{pi}");
    let pi_log = run_owned_json(daemon, &["agent-session".into(), "log".into(), pi_id]);
    assert_eq!(
        log_kinds(&pi_log),
        vec![
            "start",
            "prompt",
            "activity",
            "activity",
            "activity",
            "activity",
            "error",
            "reply",
            "turn_done",
            "end"
        ],
        "{pi_log}"
    );
    assert_eq!(
        log_events(&pi_log, "prompt")[0]["text"],
        "修复 parser 🚀\nand run tests"
    );
    let activities = log_events(&pi_log, "activity");
    assert_eq!(activities[0]["phase"], "start");
    assert_eq!(activities[0]["tool"], "bash");
    assert_eq!(activities[0]["summary"], "cargo test");
    assert_eq!(activities[1]["phase"], "end");
    assert_eq!(activities[2]["summary"], "/workspace/demo/src/parser.rs");
    assert_eq!(activities[3]["phase"], "end");
    assert_eq!(log_events(&pi_log, "error")[0]["message"], "No such file");
    assert_eq!(log_events(&pi_log, "reply")[0]["text"], "All tests pass.");
    assert_eq!(log_events(&pi_log, "end")[0]["outcome"], "succeeded");
    let pi_log_text = pi_log.to_string();
    assert!(!pi_log_text.contains("do-not-copy"), "{pi_log_text}");
    assert!(!pi_log_text.contains("TOKEN"), "{pi_log_text}");

    // Claude stream-json: exit code preserved and mapped to failed.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "claude",
        "--workspace",
        &ws_id,
        "--name",
        "claude stream",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent",
        "claude",
        "7",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run claude trace");
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(out.stdout, CLAUDE_FIXTURE.as_bytes());
    assert_eq!(out.stderr, b"AGENT-STDERR:claude");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let claude = session_by_title(&listed, "claude stream");
    let claude_id = claude["id"].as_str().unwrap().to_string();
    assert_eq!(claude["agent"], "claude");
    assert_eq!(claude["external_id"], "claude-session-001");
    assert_eq!(claude["cwd"], "/workspace/demo");
    assert_eq!(claude["phase"], "ended");
    assert_eq!(claude["outcome"], "failed");
    assert_eq!(claude["revision"], 8, "{claude}");
    let claude_log = run_owned_json(daemon, &["agent-session".into(), "log".into(), claude_id]);
    assert_eq!(
        log_kinds(&claude_log),
        vec![
            "start",
            "prompt",
            "activity",
            "activity",
            "reply",
            "turn_done",
            "end"
        ],
        "{claude_log}"
    );
    let claude_activities = log_events(&claude_log, "activity");
    assert_eq!(claude_activities[0]["tool"], "Bash");
    assert_eq!(claude_activities[0]["summary"], "ls");
    assert_eq!(claude_activities[1]["phase"], "end");
    assert_eq!(claude_activities[1]["summary"], "README.md");
    assert_eq!(
        log_events(&claude_log, "reply")[0]["text"],
        "Listed the workspace."
    );
    assert!(!claude_log.to_string().contains("do-not-copy"));

    // Codex exec --json: thread metadata, item activities, error, reply.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "codex",
        "--workspace",
        &ws_id,
        "--name",
        "codex stream",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent",
        "codex",
        "0",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run codex trace");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(out.stdout, CODEX_FIXTURE.as_bytes());
    assert_eq!(out.stderr, b"AGENT-STDERR:codex");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let codex = session_by_title(&listed, "codex stream");
    let codex_id = codex["id"].as_str().unwrap().to_string();
    assert_eq!(codex["agent"], "codex");
    assert_eq!(codex["external_id"], "thread-001");
    assert_eq!(codex["phase"], "ended");
    assert_eq!(codex["outcome"], "succeeded");
    assert_eq!(codex["revision"], 14, "{codex}");
    let codex_log = run_owned_json(daemon, &["agent-session".into(), "log".into(), codex_id]);
    let kinds = log_kinds(&codex_log);
    assert_eq!(kinds.first(), Some(&"start"));
    assert_eq!(kinds.last(), Some(&"end"));
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "activity").count(),
        8,
        "{codex_log}"
    );
    assert_eq!(
        log_events(&codex_log, "error")[0]["message"],
        "command failed"
    );
    assert_eq!(
        log_events(&codex_log, "reply")[0]["text"],
        "Everything is done."
    );
    assert_eq!(log_events(&codex_log, "end")[0]["outcome"], "succeeded");
}

fn trace_claude_hooks_route_subagent_rows(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "hookws"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let project_dir = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(project_dir.path()).unwrap();
    let project_str = project.to_string_lossy().into_owned();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();

    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "claude",
        "--workspace",
        &ws_id,
        "--project",
        &project_str,
        "--name",
        "claude hooks",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent",
        "claude_hooks",
        "0",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run claude hooks trace");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(out.stdout, CLAUDE_HOOKS_FIXTURE.as_bytes());
    assert_eq!(out.stderr, b"AGENT-STDERR:claude_hooks");

    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let main = session_by_title(&listed, "claude hooks");
    let main_id = main["id"].as_str().unwrap().to_string();
    assert_eq!(main["agent"], "claude");
    assert_eq!(main["external_id"], "claude-hook-001");
    assert_eq!(main["cwd"], "/workspace/demo");
    assert_eq!(main["project_root"], project_str);
    assert_eq!(main["phase"], "ended");
    assert_eq!(main["outcome"], "succeeded");
    let main_log = run_owned_json(
        daemon,
        &["agent-session".into(), "log".into(), main_id.clone()],
    );
    assert_eq!(
        log_kinds(&main_log),
        vec!["start", "prompt", "reply", "turn_done", "end"],
        "{main_log}"
    );
    assert_eq!(log_events(&main_log, "prompt")[0]["text"], "Use a subagent");
    assert_eq!(log_events(&main_log, "reply")[0]["text"], "Done.");

    let child = listed["agent_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["external_sub_id"] == "agent-001")
        .expect("subagent row");
    let child_id = child["id"].as_str().unwrap().to_string();
    assert_eq!(child["agent"], "claude");
    assert_eq!(child["title"], "Explore");
    assert_eq!(child["workspace"], ws_id);
    assert_eq!(child["external_id"], "claude-hook-001");
    assert_eq!(
        child["parent"],
        serde_json::json!({"kind": "session", "id": main_id})
    );
    assert_eq!(child["project_root"], project_str);
    assert_eq!(child["phase"], "ended");
    assert_eq!(child["outcome"], "unknown");
    let child_log = run_owned_json(daemon, &["agent-session".into(), "log".into(), child_id]);
    assert_eq!(
        log_kinds(&child_log),
        vec!["start", "activity", "activity", "reply", "waiting", "end"],
        "{child_log}"
    );
    let child_activities = log_events(&child_log, "activity");
    assert_eq!(child_activities[0]["phase"], "start");
    assert_eq!(child_activities[0]["tool"], "Read");
    assert_eq!(child_activities[0]["summary"], "/workspace/demo/src/lib.rs");
    assert_eq!(child_activities[1]["phase"], "end");
    assert_eq!(child_activities[1]["summary"], "pub fn demo() {}");
    assert_eq!(log_events(&child_log, "reply")[0]["text"], "Subagent reply");
    let waiting = log_events(&child_log, "waiting")[0];
    assert_eq!(waiting["waiting_kind"], "permission");
    assert_eq!(waiting["summary"], "Bash: rm -rf /workspace/demo/old");
    assert_eq!(waiting["request_id"], "toolu_child_2");
    assert_eq!(log_events(&child_log, "end")[0]["outcome"], "unknown");
    let all_logs = format!("{main_log} {child_log}");
    assert!(!all_logs.contains("do-not-copy"));
    assert!(CLAUDE_HOOKS_FIXTURE.contains(CLAUDE_PID));
    assert!(!all_logs.contains(CLAUDE_PID));
    assert!(!all_logs.contains("ignored sidechain without id"));
}

/// Two `init` records and two `result` records, with a subagent in between.
fn trace_claude_run_of_two_turns_ends_one_row(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "twoturns"]);
    let ws_id = ws["id"].as_str().expect("ws id");
    let out = daemon
        .cli(&["trace", "--agent", "claude", "--workspace", ws_id])
        .args(["--name", "two turns", "--", &trace_fixture_path()])
        .args([TRACE_FIXTURE_ARG, "agent", "claude_background"])
        .output()
        .expect("run trace");
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    let listed = daemon.run_json(&["agent-session", "ls"]);
    assert_eq!(listed["agent_sessions"].as_array().unwrap().len(), 2);
    let log = |session: &serde_json::Value| {
        let id = session["id"].as_str().expect("session id");
        daemon.run_json(&["agent-session", "log", id])
    };
    let main = session_by_title(&listed, "two turns");
    assert_eq!(main["phase"], "ended", "{main}");
    assert_eq!(main["status"], "done", "{main}");
    assert_eq!(main["outcome"], "succeeded", "{main}");
    let main_log = log(main);
    let kinds = [
        "start",
        "activity",
        "activity",
        "reply",
        "reply",
        "turn_done",
        "end",
    ];
    assert_eq!(log_kinds(&main_log), kinds, "{main_log}");

    let sessions = listed["agent_sessions"].as_array().unwrap();
    let subagent = sessions
        .iter()
        .find(|session| session["external_sub_id"] == "agent-1")
        .expect("the row of the subagent");
    let subagent_log = log(subagent);
    let kinds = ["start", "activity", "activity", "reply", "end"];
    assert_eq!(log_kinds(&subagent_log), kinds, "{subagent_log}");
}

fn trace_claude_main_permission_request_sets_waiting(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "mainpermws"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let project_dir = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(project_dir.path()).unwrap();
    let project_str = project.to_string_lossy().into_owned();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();
    let gate_dir = tempfile::tempdir().unwrap();
    let mut gate = ReleaseGate::new(gate_dir.path().join("release"));

    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "claude",
        "--workspace",
        &ws_id,
        "--project",
        &project_str,
        "--name",
        "claude main permission",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent_claude_main_permission",
        gate.path.to_str().unwrap(),
    ]);
    cmd.current_dir(&neutral)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut trace = cmd.spawn().expect("spawn claude main permission trace");

    // Keep the wrapped process alive after emitting the main-session hook so
    // the live summary can be observed in Waiting, then release it to finish.
    let deadline = Instant::now() + READY_WITHIN;
    let (listed, live) = loop {
        if let Ok(Some(status)) = trace.try_wait() {
            panic!("trace exited before main permission waiting was visible: {status:?}");
        }
        let listed = daemon.run_json(&["agent-session", "ls"]);
        if let Some(session) = listed["agent_sessions"].as_array().and_then(|sessions| {
            sessions
                .iter()
                .find(|session| {
                    session["title"].as_str() == Some("claude main permission")
                        && session["waiting"]["kind"].as_str() == Some("permission")
                        && session["waiting"]["request_id"].as_str() == Some("toolu_main_1")
                })
                .cloned()
        }) {
            break (listed, session);
        }
        assert!(
            Instant::now() < deadline,
            "main session never entered permission waiting: {listed}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    assert_eq!(live["agent"], "claude");
    assert_eq!(live["external_id"], "claude-main-perm-001");
    assert_eq!(live["workspace"], ws_id);
    assert_eq!(live["cwd"], "/workspace/demo");
    assert_eq!(live["project_root"], project_str);
    assert_eq!(live["reported_by"], "trace");
    assert_eq!(live["phase"], "running");
    assert_eq!(live["status"], "waiting");
    assert_eq!(live["waiting"]["kind"], "permission");
    assert_eq!(live["waiting"]["summary"], "Bash: cargo test --all");
    assert_eq!(live["waiting"]["request_id"], "toolu_main_1");
    assert!(live.get("external_sub_id").is_none(), "{live}");
    assert_eq!(
        listed["agent_sessions"].as_array().unwrap().len(),
        1,
        "a main-session PermissionRequest must not create a subagent row: {listed}"
    );
    let id = live["id"].as_str().unwrap().to_string();
    let show = run_owned_json(daemon, &["agent-session".into(), "show".into(), id.clone()]);
    assert_eq!(show["agent_session"]["waiting"], live["waiting"]);
    let live_text = format!("{listed} {show}");
    assert!(
        !live_text.contains("MAIN_PERMISSION_SECRET_DO_NOT_LEAK"),
        "{live_text}"
    );
    assert!(CLAUDE_MAIN_PERMISSION_FIXTURE.contains(CLAUDE_PID));
    assert!(!live_text.contains(CLAUDE_PID), "{live_text}");

    gate.release();
    let out = trace
        .wait_with_output()
        .expect("wait claude main permission trace");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(out.stdout, CLAUDE_MAIN_PERMISSION_FIXTURE.as_bytes());
    assert_eq!(out.stderr, b"AGENT-STDERR:claude_main_permission");

    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    assert_eq!(
        listed["agent_sessions"].as_array().unwrap().len(),
        1,
        "{listed}"
    );
    let ended = session_by_id(&listed, &id);
    assert_eq!(ended["phase"], "ended");
    assert_eq!(ended["status"], "done");
    assert_eq!(ended["outcome"], "succeeded");
    assert!(ended.get("waiting").is_none(), "{ended}");
    let log = run_owned_json(daemon, &["agent-session".into(), "log".into(), id.clone()]);
    assert_eq!(
        log_kinds(&log),
        vec!["start", "prompt", "waiting", "reply", "turn_done", "end"],
        "{log}"
    );
    let waiting = log_events(&log, "waiting")[0];
    assert_eq!(waiting["waiting_kind"], "permission");
    assert_eq!(waiting["summary"], "Bash: cargo test --all");
    assert_eq!(waiting["request_id"], "toolu_main_1");
    assert_eq!(log_events(&log, "prompt")[0]["text"], "check the workspace");
    assert_eq!(log_events(&log, "reply")[0]["text"], "Approved and done.");
    assert_eq!(log_events(&log, "end")[0]["outcome"], "succeeded");
    let final_text = format!("{listed} {log}");
    assert!(
        !final_text.contains("MAIN_PERMISSION_SECRET_DO_NOT_LEAK"),
        "{final_text}"
    );
    assert!(!final_text.contains(CLAUDE_PID), "{final_text}");
}

fn trace_auto_selects_adapters_and_tolerates_noisy_output(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "autows"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();

    #[cfg(unix)]
    let agents_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let pi = fake_agent(agents_dir.path(), "pi");
    #[cfg(unix)]
    let unknown = fake_agent(agents_dir.path(), "mywrap");
    #[cfg(unix)]
    let codex = fake_agent(agents_dir.path(), "codex");

    // --agent auto detects pi from the wrapped command basename.
    #[cfg(unix)]
    {
        let mut cmd = daemon.cli(&[
            "trace",
            "--workspace",
            &ws_id,
            "--name",
            "auto pi",
            "--",
            pi.to_str().unwrap(),
            TRACE_FIXTURE_ARG,
            "agent",
            "pi",
            "0",
        ]);
        cmd.current_dir(&neutral);
        let out = cmd.output().expect("run auto pi");
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(out.stdout, PI_FIXTURE.as_bytes());
        assert_eq!(out.stderr, b"AGENT-STDERR:pi");
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let session = session_by_title(&listed, "auto pi");
        assert_eq!(session["agent"], "pi");
        assert_eq!(session["external_id"], "pi-session-001");
        let log = run_owned_json(
            daemon,
            &[
                "agent-session".into(),
                "log".into(),
                session["id"].as_str().unwrap().into(),
            ],
        );
        assert!(log_kinds(&log).contains(&"prompt"));

        // Unknown basename falls back to generic and parses no stdout.
        let mut cmd = daemon.cli(&[
            "trace",
            "--workspace",
            &ws_id,
            "--name",
            "auto generic",
            "--",
            unknown.to_str().unwrap(),
            TRACE_FIXTURE_ARG,
            "agent",
            "pi",
            "0",
        ]);
        cmd.current_dir(&neutral);
        let out = cmd.output().expect("run auto unknown");
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(out.stdout, PI_FIXTURE.as_bytes());
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let generic = session_by_title(&listed, "auto generic");
        assert_eq!(generic["agent"], "generic");
        assert!(generic.get("external_id").is_none(), "{generic}");
        let log = run_owned_json(
            daemon,
            &[
                "agent-session".into(),
                "log".into(),
                generic["id"].as_str().unwrap().into(),
            ],
        );
        assert_eq!(log_kinds(&log), vec!["start", "end"], "{log}");

        // Explicit --adapter overrides the adapter but keeps the resolved
        // agent key; a pi command parsed by the claude adapter reports it.
        let mut cmd = daemon.cli(&[
            "trace",
            "--adapter",
            "claude",
            "--workspace",
            &ws_id,
            "--name",
            "override",
            "--",
            pi.to_str().unwrap(),
            TRACE_FIXTURE_ARG,
            "agent",
            "claude",
            "0",
        ]);
        cmd.current_dir(&neutral);
        let out = cmd.output().expect("run adapter override");
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(out.stdout, CLAUDE_FIXTURE.as_bytes());
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let override_session = session_by_title(&listed, "override");
        assert_eq!(override_session["agent"], "pi");
        assert_eq!(override_session["external_id"], "claude-session-001");
        let log = run_owned_json(
            daemon,
            &[
                "agent-session".into(),
                "log".into(),
                override_session["id"].as_str().unwrap().into(),
            ],
        );
        assert!(log_kinds(&log).contains(&"reply"));

        // Auto detects codex too.
        let mut cmd = daemon.cli(&[
            "trace",
            "--workspace",
            &ws_id,
            "--name",
            "auto codex",
            "--",
            codex.to_str().unwrap(),
            TRACE_FIXTURE_ARG,
            "agent",
            "codex",
            "0",
        ]);
        cmd.current_dir(&neutral);
        let out = cmd.output().expect("run auto codex");
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(out.stdout, CODEX_FIXTURE.as_bytes());
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let codex_session = session_by_title(&listed, "auto codex");
        assert_eq!(codex_session["agent"], "codex");
        assert_eq!(codex_session["external_id"], "thread-001");
    }

    // Oversized line, non-JSON, CRLF and an unterminated final line all pass
    // through unchanged while the adapter resumes after the bad line.
    let expected_noise = trace_noise_stdout();
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--name",
        "noise",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent_noise",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run noisy trace");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(out.stdout, expected_noise, "noisy stdout bytes unchanged");
    assert_eq!(out.stderr, b"NOISE-STDERR");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let noise = session_by_title(&listed, "noise");
    assert_eq!(noise["agent"], "pi");
    assert_eq!(noise["external_id"], "pi-noise-001");
    assert_eq!(noise["cwd"], "/workspace/noise");
    assert_eq!(noise["outcome"], "failed");
    let log = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "log".into(),
            noise["id"].as_str().unwrap().into(),
        ],
    );
    assert_eq!(
        log_kinds(&log),
        vec!["start", "prompt", "reply", "turn_done", "end"],
        "{log}"
    );
    assert_eq!(log_events(&log, "prompt")[0]["text"], "after noise");
    assert_eq!(log_events(&log, "reply")[0]["text"], "last line");
    assert!(
        log.to_string().len() < 16 * 1024,
        "oversized line must not enter the ring"
    );
}

fn trace_streams_timely_and_maps_signals(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "timews"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();
    let gate_dir = tempfile::tempdir().unwrap();
    let release = gate_dir.path().join("release");

    // The first bytes must reach the caller before the child exits; waiting
    // for EOF would deadlock this gate.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--name",
        "gated",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent_gated",
        release.to_str().unwrap(),
    ]);
    cmd.current_dir(&neutral)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn gated trace");
    let mut stdout = child.stdout.take().expect("trace stdout");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut all = Vec::new();
        let mut sent = false;
        let mut buf = [0u8; 4096];
        loop {
            let n = stdout.read(&mut buf).expect("read trace stdout");
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
            if !sent && all.windows(11).any(|w| w == b"GATED-READY") {
                sent = true;
                let _ = ready_tx.send(());
            }
        }
        all
    });
    ready_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("first bytes were buffered until process exit");
    std::fs::write(&release, b"go").unwrap();
    let status = child.wait().expect("wait gated trace");
    assert!(status.success(), "{status:?}");
    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    assert!(stderr.is_empty());
    let expected_gated = concat!(
        "{\"type\":\"session\",\"id\":\"pi-gated-001\",\"cwd\":\"/workspace/gated\"}\n",
        "GATED-READY\n",
        "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"after release\"}}\n",
        "{\"type\":\"agent_settled\"}\n"
    );
    assert_eq!(reader.join().unwrap(), expected_gated.as_bytes());

    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let gated = session_by_title(&listed, "gated");
    assert_eq!(gated["external_id"], "pi-gated-001");
    assert_eq!(gated["cwd"], "/workspace/gated");
    let log = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "log".into(),
            gated["id"].as_str().unwrap().into(),
        ],
    );
    assert_eq!(
        log_kinds(&log),
        vec!["start", "prompt", "turn_done", "end"],
        "{log}"
    );
    assert_eq!(log_events(&log, "prompt")[0]["text"], "after release");

    // A signalled child exits 128+signal and ends cancelled; an open turn is
    // closed with TurnDone first.
    #[cfg(unix)]
    {
        let mut cmd = daemon.cli(&[
            "trace",
            "--agent",
            "pi",
            "--workspace",
            &ws_id,
            "--name",
            "signalled",
            "--",
            &fixture,
            TRACE_FIXTURE_ARG,
            "agent_open_signal",
        ]);
        cmd.current_dir(&neutral);
        let out = cmd.output().expect("run signalled trace");
        assert_eq!(out.status.code(), Some(143), "{out:?}");
        let expected_signal = concat!(
            "{\"type\":\"session\",\"id\":\"pi-sig-001\",\"cwd\":\"/workspace/sig\"}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"signal me\"}}\n"
        );
        assert_eq!(out.stdout, expected_signal.as_bytes());
        assert_eq!(out.stderr, b"SIGNAL-STDERR");
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let session = session_by_title(&listed, "signalled");
        assert_eq!(session["phase"], "ended");
        assert_eq!(session["outcome"], "cancelled");
        let log = run_owned_json(
            daemon,
            &[
                "agent-session".into(),
                "log".into(),
                session["id"].as_str().unwrap().into(),
            ],
        );
        assert_eq!(
            log_kinds(&log),
            vec!["start", "prompt", "turn_done", "end"],
            "{log}"
        );
        assert_eq!(log_events(&log, "end")[0]["outcome"], "cancelled");
    }
}

/// Ctrl-Z and `fg` as with any other program, Ctrl-C to what `trace` wraps, and
/// a session that has ended once that has, also when its pane was closed.
#[cfg(unix)]
fn trace_in_a_pane_answers_to_its_terminal(daemon: &Daemon) {
    let session = |name: &str, wanted: &dyn Fn(&serde_json::Value) -> bool| {
        let deadline = Instant::now() + SETTLE_WITHIN;
        loop {
            let listed = daemon.run_json(&["agent-session", "ls"]);
            let sessions = listed["agent_sessions"].as_array().expect("sessions");
            let session = sessions.iter().find(|session| session["title"] == name);
            if let Some(session) = session.filter(|session| wanted(session)) {
                return session.clone();
            }
            assert!(Instant::now() < deadline, "{name}: {listed}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let ended = |session: &serde_json::Value| session["phase"] == "ended";
    let open = |name: &str, script: &str| {
        let created = daemon.run_json(&["new", &workdir()]);
        let address = format!("%{}", created["pane"].as_u64().expect("the pane id"));
        await_prompt(daemon, &address);
        let line = format!(
            "'{}' trace --name {name} -- sh -c '{script}'; echo code=$?",
            env!("CARGO_BIN_EXE_tty7"),
        );
        daemon.run_ok(&["send", &address, &line, "--enter"]);
        session(name, &|session| !ended(session));
        address
    };
    let type_key = |address: &str, key: &str| {
        daemon.run_ok(&["send", address, "--key", key]);
    };

    let address = open(
        "stopped",
        "trap \"exit 7\" INT; echo up-$((1+1)); while :; do sleep 0.05; done",
    );
    await_capture(daemon, &address, "up-2");
    type_key(&address, "C-z");
    // 128 and the number of SIGTSTP, which is not the same everywhere.
    await_capture(daemon, &address, &format!("code={}", 128 + libc::SIGTSTP));
    assert!(!ended(&session("stopped", &|_| true)));
    daemon.run_ok(&["send", &address, "fg; echo then=$?", "--enter"]);
    let deadline = Instant::now() + SETTLE_WITHIN;
    while daemon.run_json(&["procs", &address])["context"]["at_prompt"] != false {
        assert!(Instant::now() < deadline, "fg never ran");
        std::thread::sleep(Duration::from_millis(100));
    }
    type_key(&address, "C-c");
    await_capture(daemon, &address, "then=7");
    assert_eq!(session("stopped", &ended)["outcome"], "failed");

    let address = open("closed", "echo up-$((1+1)); exec sleep 600");
    await_capture(daemon, &address, "up-2");
    daemon.run_ok(&["pane", "close", &address]);
    assert_eq!(session("closed", &ended)["outcome"], "cancelled");
}

fn trace_adapter_fails_open_and_reports_flag_errors(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "flagws"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();

    // Explicit invalid --workspace: the child still runs transparently and
    // exits with its own code, and normal mode says why on stderr.
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "generic",
        "--workspace",
        "no-such-workspace",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "4",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run flag error trace");
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert_eq!(out.stdout, trace_fixture_stdout());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("tty7: trace:"), "{stderr}");
    assert!(stderr.contains("resolving trace placement"), "{stderr}");

    // --json turns it into a JSON diagnostic on stderr (with the child's own
    // stderr still passed through), never stdout.
    let mut cmd = daemon.cli(&[
        "--json",
        "trace",
        "--agent",
        "generic",
        "--workspace",
        "no-such-workspace",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "4",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run flag error trace json");
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert_eq!(out.stdout, trace_fixture_stdout());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("tty7: trace:"), "{stderr}");
    assert!(stderr.contains("\"kind\":\"trace\""), "{stderr}");
    assert!(
        stderr.contains("no-such-workspace") || stderr.contains("resolving trace placement"),
        "{stderr}"
    );

    // --quiet suppresses the optional flag diagnostic too.
    let mut cmd = daemon.cli(&[
        "--quiet",
        "trace",
        "--agent",
        "generic",
        "--workspace",
        "no-such-workspace",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "4",
    ]);
    cmd.current_dir(&neutral);
    let out = cmd.output().expect("run flag error trace quiet");
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert_eq!(out.stdout, trace_fixture_stdout());
    assert_eq!(out.stderr, trace_fixture_stderr());

    // Adapter trace against an unreachable daemon: child bytes, stderr and
    // exit code are untouched, and no tty7 bytes are added in normal mode.
    let config_dir = tempfile::tempdir().unwrap();
    let no_daemon = |extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7"));
        cmd.args(extra)
            .args([
                "trace",
                "--agent",
                "pi",
                "--",
                &fixture,
                TRACE_FIXTURE_ARG,
                "agent",
                "pi",
                "7",
            ])
            .current_dir(&neutral)
            .env("TTY7_CONFIG_DIR", config_dir.path())
            .env("TTY7_DATA_DIR", config_dir.path())
            .env_remove("TTY7_PANE")
            .env_remove("TTY7_WS")
            .env_remove("TTY7_SOCKET");
        cmd
    };
    let out = no_daemon(&[]).output().expect("run adapter fail-open");
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(out.stdout, PI_FIXTURE.as_bytes());
    assert_eq!(out.stderr, b"AGENT-STDERR:pi");

    let out = no_daemon(&["--json"])
        .output()
        .expect("run adapter fail-open json");
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(out.stdout, PI_FIXTURE.as_bytes());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("\"kind\":\"trace\""), "{stderr}");
    assert!(stderr.contains("\"adapter\":\"pi\""), "{stderr}");
    assert!(stderr.contains("AGENT-STDERR:pi"), "{stderr}");

    let out = no_daemon(&["--quiet"])
        .output()
        .expect("run adapter fail-open quiet");
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(out.stdout, PI_FIXTURE.as_bytes());
    assert_eq!(out.stderr, b"AGENT-STDERR:pi");

    // The daemon still has no row from the unreachable runs, and the
    // workspace above was never touched by the flag-error run.
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    assert!(
        !listed["agent_sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| session["title"] == "pi stream"),
        "{listed}"
    );
    let _ = ws_id;
}

fn trace_ptrek_isolated_home_explicit_ownership(daemon: &Daemon) {
    #[cfg(unix)]
    {
        let neutral_dir = tempfile::tempdir().unwrap();
        let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();
        let neutral_str = neutral.to_string_lossy().into_owned();
        let project_dir = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(project_dir.path()).unwrap();
        let project_str = project.to_string_lossy().into_owned();
        let isolated_home = tempfile::tempdir().unwrap();
        let fixture = trace_fixture_path();

        let created = daemon.run_json(&["new", &neutral_str]);
        let ws_id = created["id"].as_str().expect("ws id").to_string();
        let pane = created["pane"].as_u64().expect("pane");

        let agent_dir = tempfile::tempdir().unwrap();
        let pi = fake_agent(agent_dir.path(), "pi");
        let mut cmd = daemon.cli(&[
            "trace",
            "--agent",
            "pi",
            "--parent",
            &format!("%{pane}"),
            "--project",
            &project_str,
            "--name",
            "ptrek isolated",
            "--",
            pi.to_str().unwrap(),
            TRACE_FIXTURE_ARG,
            "agent",
            "pi",
            "0",
        ]);
        cmd.current_dir(&neutral)
            .env("HOME", isolated_home.path())
            .env("XDG_CONFIG_HOME", isolated_home.path().join("config"))
            .env("XDG_DATA_HOME", isolated_home.path().join("data"))
            .env("XDG_CACHE_HOME", isolated_home.path().join("cache"))
            .env("PI_CODING_AGENT_DIR", isolated_home.path().join("pi"))
            .env("PI_HOME", isolated_home.path().join("pi"))
            .env("CLAUDE_CONFIG_DIR", isolated_home.path().join("claude"))
            .env("CODEX_HOME", isolated_home.path().join("codex"));
        let out = cmd.output().expect("run ptrek isolated trace");
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(out.stdout, PI_FIXTURE.as_bytes());
        assert_eq!(out.stderr, b"AGENT-STDERR:pi");

        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let session = session_by_title(&listed, "ptrek isolated");
        assert_eq!(session["agent"], "pi");
        assert_eq!(session["workspace"], ws_id);
        assert_eq!(
            session["parent"],
            serde_json::json!({"kind": "pane", "pane": pane})
        );
        assert_eq!(session["project_root"], project_str);
        assert_eq!(
            session["group"],
            serde_json::json!({"kind": "repo", "root": project_str})
        );
        assert_eq!(session["external_id"], "pi-session-001");
        assert_eq!(session["phase"], "ended");
        assert_eq!(session["outcome"], "succeeded");

        // Fallback when tty7 is not in the picture: the original command runs
        // directly with the same isolated home and neutral cwd.
        let direct = Command::new(&pi)
            .args([TRACE_FIXTURE_ARG, "agent", "pi", "0"])
            .current_dir(&neutral)
            .env("HOME", isolated_home.path())
            .env("XDG_CONFIG_HOME", isolated_home.path().join("config"))
            .output()
            .expect("run direct fake pi");
        assert_eq!(direct.status.code(), Some(0));
        assert_eq!(direct.stdout, PI_FIXTURE.as_bytes());
        assert_eq!(direct.stderr, b"AGENT-STDERR:pi");
        let _ = fixture;
    }
    #[cfg(not(unix))]
    let _ = daemon;
}

fn trace_fails_open_without_daemon(daemon: &Daemon) {
    let _ = daemon;
    let config_dir = tempfile::tempdir().unwrap();
    let neutral_dir = tempfile::tempdir().unwrap();
    let fixture = trace_fixture_path();
    let expected_out = trace_fixture_stdout();
    let expected_err = trace_fixture_stderr();
    let command = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7"));
        cmd.args(args)
            .current_dir(neutral_dir.path())
            .env("TTY7_CONFIG_DIR", config_dir.path())
            .env("TTY7_DATA_DIR", config_dir.path())
            .env_remove("TTY7_PANE")
            .env_remove("TTY7_WS")
            .env_remove("TTY7_SOCKET");
        cmd
    };

    let out = command(&[
        "trace",
        "--agent",
        "generic",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "7",
    ])
    .output()
    .expect("run trace without daemon");
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert_eq!(out.stdout, expected_out);
    assert_eq!(
        out.stderr, expected_err,
        "normal mode stays silent about the unreachable daemon"
    );

    // --json puts the fail-open diagnostic on stderr, never stdout.
    let out = command(&[
        "--json",
        "trace",
        "--agent",
        "generic",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "0",
    ])
    .output()
    .expect("run trace --json without daemon");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, expected_out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("\"kind\":\"trace\""), "{stderr}");
    assert!(stderr.contains("could not reach"), "{stderr}");
    assert!(stderr.contains("TRACE-FIXTURE-STDERR"), "{stderr}");

    // --quiet suppresses the optional diagnostic and still passes the child
    // bytes and exit code through.
    let out = command(&[
        "--quiet",
        "trace",
        "--agent",
        "generic",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "bytes",
        "0",
    ])
    .output()
    .expect("run trace --quiet without daemon");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, expected_out);
    assert_eq!(out.stderr, expected_err);

    // The child still gets TTY7_TRACED=1 and its inherited environment.
    let out = command(&[
        "trace",
        "--agent",
        "auto",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "env",
    ])
    .env("TRACE_KEEP", "kept")
    .output()
    .expect("run trace env without daemon");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1|kept\n");
    assert!(out.stderr.is_empty());

    // agent-session fails clearly rather than silently when no daemon exists.
    let out = command(&["agent-session", "ls"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("could not reach"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn agents_json_merges_virtual_sessions(daemon: &Daemon) {
    let before = daemon.run_json(&["agents"]);
    assert_eq!(before["agents"], serde_json::json!([]), "{before}");
    assert!(before.get("agent_sessions").is_none(), "{before}");

    let ws = daemon.run_json(&["ws", "new", "merged"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let first = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "start".into(),
            "--agent".into(),
            "pi".into(),
            "--title".into(),
            "first virtual".into(),
            "--workspace".into(),
            ws_id.clone(),
        ],
    );
    let first_id = first["id"].as_str().unwrap().to_string();
    run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "event".into(),
            first_id.clone(),
            "activity".into(),
            "--phase".into(),
            "start".into(),
            "--summary".into(),
            "building".into(),
        ],
    );
    let second = run_owned_json(
        daemon,
        &[
            "agent-session".into(),
            "start".into(),
            "--agent".into(),
            "claude".into(),
            "--title".into(),
            "second virtual".into(),
            "--workspace".into(),
            ws_id.clone(),
            "--parent".into(),
            "%1".into(),
        ],
    );
    let second_id = second["id"].as_str().unwrap().to_string();

    let merged = daemon.run_json(&["agents"]);
    assert_eq!(
        merged["agent_sessions"].as_array().unwrap().len(),
        2,
        "{merged}"
    );
    let first_row = session_by_id(&merged, &first_id);
    assert_eq!(first_row["agent"], "pi");
    assert_eq!(first_row["current"], "building");
    assert_eq!(first_row["title"], "first virtual");
    let second_row = session_by_id(&merged, &second_id);
    assert_eq!(second_row["agent"], "claude");
    assert_eq!(
        second_row["parent"],
        serde_json::json!({"kind": "pane", "pane": 1})
    );
    assert!(merged["agents"].is_array());

    let human = daemon.run_ok(&["agents"]);
    assert!(human.contains("Virtual sessions"), "{human}");
    for column in ["ID", "AGENT", "STATE", "TITLE", "PARENT", "WORKSPACE"] {
        assert!(human.contains(column), "missing {column} column: {human}");
    }
    assert!(human.contains("first virtual"), "{human}");
    assert!(human.contains("second virtual"), "{human}");

    for id in [&first_id, &second_id] {
        run_owned_json(
            daemon,
            &[
                "agent-session".into(),
                "end".into(),
                id.clone(),
                "--outcome".into(),
                "succeeded".into(),
            ],
        );
        run_owned_json(
            daemon,
            &["agent-session".into(), "dismiss".into(), id.clone()],
        );
    }
    let after = daemon.run_json(&["agents"]);
    assert!(after.get("agent_sessions").is_none(), "{after}");
    assert_eq!(after, serde_json::json!({"agents": []}));
    let human = daemon.run_ok(&["agents"]);
    assert_eq!(human, "no agents running\n");
}

fn seed_agent_sessions(client: &ControlClient, workspace: WorkspaceId, prefix: &str, count: u32) {
    for n in 0..count {
        let ack = client
            .agent_session_start(AgentSessionReport::Start {
                id: None,
                identity: AgentSessionIdentity {
                    parent: None,
                    agent: "pi".into(),
                    external_id: Some(format!("{prefix}-{n}")),
                    external_sub_id: None,
                    instance: None,
                },
                title: Some(format!("{prefix} {n}")),
                cwd: None,
                project_root: None,
                group: None,
                workspace: Some(workspace),
                resumable: false,
                capabilities: SessionCapabilities::default(),
                reported_by: ReportedBy::Explicit,
            })
            .unwrap_or_else(|e| panic!("seed {prefix}-{n} failed: {e}"));
        assert!(ack.created, "{prefix}-{n} should be new");
    }
}

fn agent_session_limit_errors_through_cli(daemon: &Daemon) {
    let mut workspaces = Vec::new();
    for n in 0..5 {
        let ws = daemon.run_json(&["ws", "new", &format!("limit-{n}")]);
        workspaces.push(
            ws["id"]
                .as_str()
                .expect("workspace id")
                .parse::<WorkspaceId>()
                .unwrap(),
        );
    }
    let client = ControlClient::connect_at(
        &daemon.control_endpoint(),
        &ControlHello::host_rpc("limit-seed", "test"),
    )
    .expect("seed control connection");
    assert!(client.supports_agent_sessions());

    // Fill the first workspace to its 64-session bound.
    seed_agent_sessions(&client, workspaces[0], "ws-cap", 64);
    let ws0 = workspaces[0].to_string();
    let out = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws0,
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("workspace"), "{stderr}");
    assert!(stderr.contains(&ws0), "{stderr}");
    assert!(stderr.contains("64"), "{stderr}");
    assert!(stderr.contains("maximum"), "{stderr}");
    assert!(out.stdout.is_empty(), "{out:?}");

    // Fill three more workspaces to reach the daemon-wide 256 bound; the
    // fifth empty workspace is refused by the daemon scope, not the workspace.
    for (n, ws) in workspaces[1..4].iter().enumerate() {
        seed_agent_sessions(&client, *ws, &format!("daemon-cap-{n}"), 64);
    }
    client.close();
    let ws4 = workspaces[4].to_string();
    let out = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws4,
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("daemon"), "{stderr}");
    assert!(stderr.contains("256"), "{stderr}");
    assert!(stderr.contains("maximum"), "{stderr}");
    assert!(out.stdout.is_empty(), "{out:?}");
}

fn explicit_flag_diagnostics_and_start_cwd_rules(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "flags"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();

    // Explicit parent/session syntax errors are usage errors with precise
    // diagnostics, before any daemon report is sent.
    let out = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--parent",
        "not-a-pane-or-session",
    ]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not a parent"), "{stderr}");
    assert!(
        stderr.contains("use %N or N for a pane, or an agent session UUID"),
        "{stderr}"
    );

    let out = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--session",
        "not-a-session-id",
    ]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not an agent session id"), "{stderr}");

    // An explicit --project that cannot be resolved fails clearly.
    let missing = tempfile::tempdir().unwrap().path().join("missing-project");
    let missing_str = missing.to_string_lossy().into_owned();
    let out = daemon.run(&[
        "agent-session",
        "start",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--project",
        &missing_str,
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("resolving project root"), "{stderr}");
    assert!(stderr.contains(&missing_str), "{stderr}");

    // S2: `agent-session start` records only --cwd; it never infers the
    // process cwd for project/group ownership (unlike `trace`).
    let repo_dir = tempfile::tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo_dir.path())
        .output()
        .expect("run git init");
    assert!(init.status.success(), "{init:?}");
    let commit = Command::new("git")
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "init",
        ])
        .current_dir(repo_dir.path())
        .output()
        .expect("run git commit");
    assert!(commit.status.success(), "{commit:?}");
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();

    let out = daemon
        .cli(&[
            "agent-session",
            "start",
            "--agent",
            "pi",
            "--workspace",
            &ws_id,
            "--title",
            "no cwd start",
        ])
        .current_dir(&repo)
        .output()
        .expect("run agent-session start inside a repo");
    assert!(out.status.success(), "{out:?}");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let no_cwd = session_by_title(&listed, "no cwd start");
    assert!(no_cwd.get("cwd").is_none(), "{no_cwd}");
    assert!(no_cwd.get("project_root").is_none(), "{no_cwd}");
    assert!(no_cwd.get("group").is_none(), "{no_cwd}");

    let neutral = tempfile::tempdir().unwrap();
    let out = daemon
        .cli(&[
            "agent-session",
            "start",
            "--agent",
            "pi",
            "--workspace",
            &ws_id,
            "--cwd",
            &repo_str,
            "--title",
            "explicit cwd start",
        ])
        .current_dir(neutral.path())
        .output()
        .expect("run agent-session start with --cwd");
    assert!(out.status.success(), "{out:?}");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    let with_cwd = session_by_title(&listed, "explicit cwd start");
    assert_eq!(with_cwd["cwd"], repo_str.as_str());
    assert_eq!(with_cwd["project_root"], repo_str.as_str());
    assert_eq!(
        with_cwd["group"],
        serde_json::json!({"kind": "repo", "root": repo_str})
    );

    // S3 trace placement failures are fail-open: the child runs with its
    // bytes/exit code, and --json diagnoses the explicit flag problem on
    // stderr instead of changing stdout.
    let fixture = trace_fixture_path();
    let out = daemon
        .cli(&[
            "--json",
            "trace",
            "--agent",
            "generic",
            "--workspace",
            &ws_id,
            "--project",
            &missing_str,
            "--name",
            "bad project trace",
            "--",
            &fixture,
            TRACE_FIXTURE_ARG,
            "noop",
        ])
        .output()
        .expect("run trace with a missing project");
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("\"kind\":\"trace\""), "{stderr}");
    assert!(stderr.contains("\"reported\":false"), "{stderr}");
    assert!(stderr.contains("resolving trace placement"), "{stderr}");
    assert!(stderr.contains("resolving project root"), "{stderr}");
    assert!(stderr.contains(&missing_str), "{stderr}");
    let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
    assert!(
        listed["agent_sessions"].as_array().map_or(true, |rows| rows
            .iter()
            .all(|row| row["title"] != "bad project trace")),
        "{listed}"
    );
}

fn trace_gemini_qwen_and_opencode_adapters(daemon: &Daemon) {
    let ws = daemon.run_json(&["ws", "new", "newadapters"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let neutral_dir = tempfile::tempdir().unwrap();
    let neutral = std::fs::canonicalize(neutral_dir.path()).unwrap();

    for (agent, fixture_bytes, external_id, expected_reply) in [
        (
            "gemini",
            GEMINI_FIXTURE.as_bytes(),
            "gemini-session-001",
            "Only README.md is here. 完成",
        ),
        (
            "qwen",
            QWEN_FIXTURE.as_bytes(),
            "qwen-session-001",
            "Running tests now. café",
        ),
        (
            "opencode",
            OPENCODE_FIXTURE.as_bytes(),
            "ses_fixture_001",
            "Working tree is clean.",
        ),
    ] {
        let title = format!("{agent} stream");
        let mut cmd = daemon.cli(&[
            "trace",
            "--agent",
            agent,
            "--workspace",
            &ws_id,
            "--name",
            &title,
            "--",
            &fixture,
            TRACE_FIXTURE_ARG,
            "agent",
            agent,
            "0",
        ]);
        cmd.current_dir(&neutral);
        let out = cmd.output().expect("run trace adapter");
        assert_eq!(out.status.code(), Some(0), "{agent}: {out:?}");
        assert_eq!(out.stdout, fixture_bytes, "{agent} stdout unchanged");
        assert_eq!(
            out.stderr,
            format!("AGENT-STDERR:{agent}").as_bytes(),
            "{agent} stderr passed through"
        );
        let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
        let session = session_by_title(&listed, &title);
        assert_eq!(session["agent"], agent);
        assert_eq!(session["external_id"], external_id);
        assert_eq!(session["phase"], "ended");
        assert_eq!(session["outcome"], "succeeded");
        let id = session["id"].as_str().unwrap().to_string();
        let log = run_owned_json(daemon, &["agent-session".into(), "log".into(), id]);
        let replies = log_events(&log, "reply");
        assert!(
            replies.iter().any(|reply| reply["text"] == expected_reply),
            "{agent}: {log}"
        );
        assert_eq!(log_events(&log, "end")[0]["outcome"], "succeeded");
        let text = log.to_string();
        assert!(!text.contains("FIXTURE_"), "{agent}: {text}");
        assert!(!text.contains("API_KEY"), "{agent}: {text}");
    }

    // Unix auto-detection follows the wrapped executable's basename.
    #[cfg(unix)]
    {
        let agents_dir = tempfile::tempdir().unwrap();
        for (agent, expected_agent) in [
            ("gemini", "gemini"),
            ("qwen", "qwen"),
            ("opencode", "opencode"),
        ] {
            let fake = fake_agent(agents_dir.path(), agent);
            let title = format!("auto {agent}");
            let mut cmd = daemon.cli(&[
                "trace",
                "--workspace",
                &ws_id,
                "--name",
                &title,
                "--",
                fake.to_str().unwrap(),
                TRACE_FIXTURE_ARG,
                "agent",
                agent,
                "0",
            ]);
            cmd.current_dir(&neutral);
            let out = cmd.output().expect("run auto trace");
            assert_eq!(out.status.code(), Some(0), "{agent}: {out:?}");
            let listed = run_owned_json(daemon, &["agent-session".into(), "ls".into()]);
            let session = session_by_title(&listed, &title);
            assert_eq!(session["agent"], expected_agent);
        }
    }
}

fn agent_session_local_history_is_opt_in_private_and_bounded(daemon: &Daemon) {
    // Default daemon: history is off and creates no files or directory.
    let ws = daemon.run_json(&["ws", "new", "offhistory"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let fixture = trace_fixture_path();
    let mut cmd = daemon.cli(&[
        "trace",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--name",
        "no history",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent",
        "pi",
        "0",
    ]);
    cmd.current_dir(workdir());
    let out = cmd.output().expect("run trace with history off");
    assert_eq!(out.status.code(), Some(0));
    assert!(
        !daemon.dir.path().join("agent-session-history").exists(),
        "disabled history must not create a directory"
    );

    // Enabled daemon with small caps: only normalized entries are written,
    // mode 0600 in a 0700 directory, bounded, readable via --local, and
    // removed when the session is dismissed.
    let isolated = Daemon::start_with_config(
        r#"{"agent_session_history":true,"agent_session_history_max_entries":5,"agent_session_history_max_bytes":2048,"agent_session_history_max_total_bytes":8192,"agent_session_history_ttl_secs":60}"#,
    );
    let ws = isolated.run_json(&["ws", "new", "historyws"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let mut cmd = isolated.cli(&[
        "trace",
        "--agent",
        "pi",
        "--workspace",
        &ws_id,
        "--name",
        "history session",
        "--resumable",
        "--",
        &fixture,
        TRACE_FIXTURE_ARG,
        "agent",
        "pi",
        "0",
    ]);
    cmd.current_dir(workdir());
    let out = cmd.output().expect("run trace with history on");
    assert_eq!(out.status.code(), Some(0));
    let listed = run_owned_json(&isolated, &["agent-session".into(), "ls".into()]);
    let session = session_by_title(&listed, "history session");
    let id = session["id"].as_str().unwrap().to_string();

    let history_dir = isolated.dir.path().join("agent-session-history");
    let history_file = history_dir.join(format!("{id}.jsonl"));
    assert!(history_file.is_file(), "history file should exist");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&history_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&history_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let raw = std::fs::read_to_string(&history_file).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert!(!lines.is_empty() && lines.len() <= 5, "{raw}");
    assert!(!raw.contains("TOKEN"), "{raw}");
    assert!(!raw.contains("do-not-copy"), "{raw}");
    assert!(!raw.contains("entries"), "{raw}");
    assert!(raw.contains("\"reply\""), "{raw}");
    assert!(raw.contains("\"end\""), "{raw}");
    assert!(raw.len() <= 2048, "{}", raw.len());

    let local = run_owned_json(
        &isolated,
        &[
            "agent-session".into(),
            "log".into(),
            id.clone(),
            "--local".into(),
        ],
    );
    assert_eq!(
        local["entries"].as_array().unwrap().len(),
        lines.len(),
        "{local}"
    );
    assert_eq!(
        log_kinds(&local).last().copied(),
        Some("end"),
        "newest entry is End"
    );
    let limited = run_owned_json(
        &isolated,
        &[
            "agent-session".into(),
            "log".into(),
            id.clone(),
            "--local".into(),
            "--limit".into(),
            "2".into(),
        ],
    );
    assert_eq!(limited["entries"].as_array().unwrap().len(), 2);
    assert_eq!(limited["truncated"], true);

    // The machine tree never contains history entries or prompt text.
    let machine = std::fs::read_to_string(isolated.dir.path().join("machine.json")).unwrap();
    assert!(!machine.contains("entries"), "{machine}");
    assert!(!machine.contains("All tests pass."), "{machine}");

    isolated.run_ok(&["agent-session", "dismiss", &id]);
    assert!(!history_file.exists(), "dismiss removes local history");
}

fn agent_session_resume_and_fork_open_real_panes(_daemon: &Daemon) {
    let isolated = Daemon::start_with_setup(None, None);
    let ws = isolated.run_json(&["ws", "new", "resumews"]);
    let ws_id = ws["id"].as_str().expect("ws id").to_string();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();
    let cwd_str = cwd.to_string_lossy().into_owned();

    let created = run_owned_json(
        &isolated,
        &[
            "agent-session".into(),
            "start".into(),
            "--agent".into(),
            "claude".into(),
            "--workspace".into(),
            ws_id.clone(),
            "--name".into(),
            "resume source".into(),
            "--cwd".into(),
            cwd_str.clone(),
            "--external-id".into(),
            "abc-123".into(),
            "--resumable".into(),
        ],
    );
    let id = created["id"].as_str().unwrap().to_string();
    isolated.run_ok(&["agent-session", "event", &id, "prompt", "--text", "hello"]);
    isolated.run_ok(&["agent-session", "event", &id, "reply", "--text", "done"]);
    isolated.run_ok(&["agent-session", "end", &id, "--outcome", "succeeded"]);
    let before = run_owned_json(
        &isolated,
        &["agent-session".into(), "show".into(), id.clone()],
    )["agent_session"]
        .clone();

    // A missing agent binary fails clearly before opening a pane.
    let empty_path = tempfile::tempdir().unwrap();
    let missing = isolated
        .cli(&["agent-session", "resume", &id])
        .env("PATH", empty_path.path())
        .output()
        .expect("run resume with missing agent");
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("not on PATH"), "{stderr}");
    let listed_after_missing = run_owned_json(&isolated, &["agent-session".into(), "ls".into()]);
    assert_eq!(
        listed_after_missing["agent_sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let after_missing = run_owned_json(
        &isolated,
        &["agent-session".into(), "show".into(), id.clone()],
    )["agent_session"]
        .clone();
    assert_eq!(after_missing, before);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let agents_dir = tempfile::tempdir().unwrap();
        let marker = agents_dir.path().join("agent-args");
        let release = agents_dir.path().join("release");
        let script = agents_dir.path().join("claude");
        let marker_q = marker.to_string_lossy().replace('\'', "'\\''");
        let release_q = release.to_string_lossy().replace('\'', "'\\''");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"$*\" > '{marker_q}'\nwhile [ ! -f '{release_q}' ]; do sleep 0.05; done\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = path_with_prepended(agents_dir.path());

        let daemon2 = Daemon::start_with_setup(None, Some(agents_dir.path()));
        let ws2 = daemon2.run_json(&["ws", "new", "realpanews"]);
        let ws2_id = ws2["id"].as_str().unwrap().to_string();
        let created2 = run_owned_json(
            &daemon2,
            &[
                "agent-session".into(),
                "start".into(),
                "--agent".into(),
                "claude".into(),
                "--workspace".into(),
                ws2_id.clone(),
                "--name".into(),
                "real source".into(),
                "--cwd".into(),
                cwd_str.clone(),
                "--external-id".into(),
                "abc-123".into(),
                "--resumable".into(),
            ],
        );
        let id2 = created2["id"].as_str().unwrap().to_string();
        daemon2.run_ok(&["agent-session", "event", &id2, "reply", "--text", "done"]);
        daemon2.run_ok(&["agent-session", "end", &id2, "--outcome", "succeeded"]);
        let before2 = run_owned_json(
            &daemon2,
            &["agent-session".into(), "show".into(), id2.clone()],
        )["agent_session"]
            .clone();

        for (subcommand, expected_fragment, forked) in [
            ("resume", "--resume abc-123", false),
            ("fork", "--resume abc-123 --fork-session", true),
        ] {
            let out = daemon2
                .cli(&["--json", "agent-session", subcommand, &id2])
                .env("PATH", &path)
                .output()
                .expect("run resume/fork");
            assert!(
                out.status.success(),
                "{subcommand} failed: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let report: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("resume/fork JSON");
            assert_eq!(report["action"], subcommand);
            assert_eq!(report["agent_session"], id2);
            assert_eq!(report["workspace"], ws2_id);
            assert_eq!(report["forked_session"], forked);
            assert_eq!(report["source_external_id"], "abc-123");
            assert_eq!(report["new_external_id"], serde_json::Value::Null);
            assert_eq!(report["headless_session_untouched"], true);
            assert!(report["pane"].as_u64().is_some(), "{report}");
            assert!(report["tab"].as_str().is_some(), "{report}");

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(args) = std::fs::read_to_string(&marker)
                    && !args.is_empty()
                {
                    assert_eq!(args, expected_fragment, "{subcommand}");
                    break;
                }
                assert!(Instant::now() < deadline, "{subcommand} never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = std::fs::remove_file(&marker);
            let after = run_owned_json(
                &daemon2,
                &["agent-session".into(), "show".into(), id2.clone()],
            )["agent_session"]
                .clone();
            assert_eq!(after, before2, "headless summary must stay untouched");
        }
        // Two new tabs in the same workspace; the old headless row remains the
        // only virtual session row.
        let tree = run_owned_json(&daemon2, &["ws".into(), "tree".into(), ws2_id.clone()]);
        let tabs = tree["workspace"]["tabs"]
            .as_array()
            .or_else(|| tree["tabs"].as_array())
            .expect("ws tree shape");
        assert!(tabs.len() >= 1);
        let listed = run_owned_json(&daemon2, &["agent-session".into(), "ls".into()]);
        assert_eq!(listed["agent_sessions"].as_array().unwrap().len(), 1);
        let _ = std::fs::write(&release, "go");
    }
}

/// [`Command::output`], for a command that waits for good when the test fails.
fn output_in_time(mut cmd: Command) -> Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run tty7");
    let until = Instant::now() + SETTLE_WITHIN;
    while child.try_wait().expect("ask after tty7").is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let out = child.wait_with_output();
            panic!("{cmd:?} was still at it after {SETTLE_WITHIN:?}: {out:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("read what tty7 said")
}

/// Every pane the server runs, held by a tab or not.
fn running_panes(daemon: &Daemon) -> Vec<u64> {
    let listed = daemon.run_json(&["pane", "ls", "--all"]);
    let mut panes: Vec<u64> = listed["panes"]
        .as_array()
        .expect("pane ls --all --json lists panes")
        .iter()
        .map(|pane| pane["pane"].as_u64().expect("a pane id"))
        .collect();
    panes.sort_unstable();
    panes
}

/// An unset variable leaves `""` where the address was. With one workspace on
/// the machine that used to be the one `ws rm` deleted, and `send` took it for
/// text and pressed its keys in the caller's own pane.
fn a_blank_address_is_refused_and_touches_nothing(daemon: &Daemon) {
    let made = daemon.run_json(&["new", &workdir()]);
    let ws = made["id"].as_str().expect("a workspace id").to_string();
    let pane = made["pane"].as_u64().expect("a pane id").to_string();
    let tree = daemon.run_json(&["ws", "tree", &ws]);
    let panes = running_panes(daemon);

    let mut wrong = Vec::new();
    for args in [
        &["ws", "rename", "", "other"][..],
        &["tab", "new", ""],
        &["tab", "new", "--cwd", ""],
        &["new", ""],
        &["pane", "close", ""],
        &["split", "", "--h"],
        &["send", "", "--key", "C-c"],
        &["send", "", "--enter"],
        &["send", ""],
        &["send", " ", "--enter"],
        &["send", " "],
        &["send", "", "echo hi"],
        &["exec", "", "--", "true"],
        &["capture", ""],
        &["wait", "", "--until", "free"],
        &["run", "--ws", "", "--", "true"],
        &["run", "--cwd", "", "--", "true"],
        &["-m", "", "ls"],
        &["agent-session", "ls", "--workspace", ""],
        &["trace", "--workspace", "", "--", "true"],
        &["ws", "rm", ""],
    ] {
        let mut cmd = daemon.cli(args);
        cmd.env("TTY7_PANE", &pane).env("TTY7_WS", &ws);
        let out = output_in_time(cmd);
        if out.status.code() != Some(2) || out.stderr.is_empty() {
            wrong.push(format!("{args:?}: {}", out.status));
        }
    }
    assert!(wrong.is_empty(), "took a blank address: {wrong:#?}");
    assert_eq!(daemon.run_json(&["ws", "tree", &ws]), tree);
    assert_eq!(running_panes(daemon), panes);
}

/// What can be told beforehand is: a command that was started and then
/// reported as failed gets run twice by whoever tries again.
fn a_verb_that_cannot_work_starts_no_pane(daemon: &Daemon) {
    let made = daemon.run_json(&["new", &workdir()]);
    let pane = format!("%{}", made["pane"].as_u64().expect("a pane id"));
    let gone = daemon.run_json(&["ws", "new", "gone"]);
    let gone = gone["id"].as_str().expect("a workspace id").to_string();
    daemon.run_ok(&["ws", "rm", &gone]);
    let panes = running_panes(daemon);

    let mut keep: Vec<String> = vec!["run".into(), "--keep".into(), "--".into()];
    keep.extend(one_shot("echo tty7_e2e_ran_after_all"));
    let keep: Vec<&str> = keep.iter().map(String::as_str).collect();
    let mut cmd = daemon.cli(&keep);
    cmd.env("TTY7_WS", &gone);
    let out = output_in_time(cmd);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(running_panes(daemon), panes, "run --keep: {stderr}");
    assert!(stderr.contains("$TTY7_WS"), "{stderr}");

    for ratio in ["nan", "inf", "half"] {
        let out = output_in_time(daemon.cli(&["split", &pane, "--h", "--ratio", ratio]));
        assert_eq!(running_panes(daemon), panes, "--ratio {ratio}: {out:?}");
        assert_eq!(out.status.code(), Some(2), "--ratio {ratio}: {out:?}");
    }
}

/// A config directory whose server is the daemon's, except that every
/// workspace is deleted the moment a client asks for a pane to be filed into
/// one: what somebody else may do in that same moment. With `first`, not
/// before that file is there.
#[cfg(unix)]
fn deleting_the_workspace_in_between(
    daemon: &Daemon,
    first: Option<std::path::PathBuf>,
) -> tempfile::TempDir {
    use std::os::unix::net::{UnixListener, UnixStream};

    fn delete_every_workspace(control: &std::path::Path) {
        use tty7_core::daemon::control::{ControlRequest, ReplyOk};
        let hello = ControlHello::host_rpc("e2e-meddler", "e2e-meddler");
        let client = ControlClient::connect_at(control, &hello).expect("connect as the meddler");
        let Ok(ReplyOk::MachineTree(machine)) = client.request(ControlRequest::MachineGet) else {
            panic!("no machine tree");
        };
        for ws in &machine.workspaces {
            client
                .request(ControlRequest::WorkspaceRemove { workspace: ws.id })
                .expect("delete the workspace");
        }
    }

    fn relay(mut client: UnixStream, control: &std::path::Path, first: Option<&std::path::Path>) {
        let mut server = UnixStream::connect(control).expect("connect to the daemon");
        let mut answers = server.try_clone().expect("clone");
        let mut to_client = client.try_clone().expect("clone");
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut answers, &mut to_client);
            let _ = to_client.shutdown(std::net::Shutdown::Both);
        });
        // A request may come in pieces. The daemon cannot act on one before
        // the piece that completes its name is passed on.
        let mut asked = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        while let Ok(n @ 1..) = client.read(&mut chunk) {
            asked.extend_from_slice(&chunk[..n]);
            let so_far = String::from_utf8_lossy(&asked);
            if so_far.contains("tab_create") || so_far.contains("pane_split") {
                asked.clear();
                if let Some(first) = first {
                    let until = Instant::now() + READY_WITHIN;
                    while !first.exists() && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                delete_every_workspace(control);
            }
            if server.write_all(&chunk[..n]).is_err() {
                break;
            }
        }
        let _ = server.shutdown(std::net::Shutdown::Both);
    }

    let dir = tempfile::TempDir::new().expect("a config dir of its own");
    std::os::unix::fs::symlink(daemon.pane_endpoint(), dir.path().join("daemon.sock"))
        .expect("the daemon's own pane socket");
    let listener = UnixListener::bind(dir.path().join("control.sock")).expect("bind");
    let control = daemon.control_endpoint();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let (control, first) = (control.clone(), first.clone());
            std::thread::spawn(move || relay(client, &control, first.as_deref()));
        }
    });
    dir
}

/// The pane is gone from the server's list, and what ran in it is gone from
/// the machine: the list alone would not tell a pane that was only forgotten.
#[cfg(unix)]
fn a_pane_that_finds_no_workspace_to_go_into_is_ended(daemon: &Daemon) {
    let scratch = tempfile::TempDir::new().expect("a scratch dir");
    let pid_file = scratch.path().join("pid");
    let pid_path = pid_file.to_str().expect("utf-8 path");
    let mut wrong = Vec::new();
    for verb in ["new", "tab new", "split", "run --keep"] {
        let made = daemon.run_json(&["new", &workdir()]);
        let ws = made["id"].as_str().expect("a workspace id").to_string();
        let pane = format!("%{}", made["pane"].as_u64().expect("a pane id"));
        let home = workdir();
        let mut args: Vec<&str> = match verb {
            "new" => vec!["new", &home],
            "tab new" => vec!["tab", "new", &ws],
            "split" => vec!["split", &pane, "--h"],
            _ => vec!["run", "--keep", "--ws", &ws, "--", "/bin/sh", "-c"],
        };
        let runs = verb == "run --keep";
        if runs {
            args.push(r#"echo $$ > "$0.new" && mv "$0.new" "$0" && exec sleep 600"#);
            args.push(pid_path);
        }
        let between = deleting_the_workspace_in_between(daemon, runs.then(|| pid_file.clone()));
        let before = running_panes(daemon);
        let mut cmd = daemon.cli(&args);
        cmd.env("TTY7_CONFIG_DIR", between.path());
        let out = output_in_time(cmd);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{verb}: {stderr}");
        assert!(stderr.contains("no workspace"), "{verb}: {stderr}");
        if running_panes(daemon) != before {
            wrong.push(format!("{verb}: {stderr}"));
        }
    }
    assert!(wrong.is_empty(), "left a pane running: {wrong:#?}");

    let pid = std::fs::read_to_string(&pid_file).expect("the kept command ran");
    let pid: i32 = pid.trim().parse().expect("a pid");
    let until = Instant::now() + SETTLE_WITHIN;
    // SAFETY: signal 0 only asks whether the process is there.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < until, "the kept command {pid} still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A program can ask the terminal what it is and wait for the answer, which
/// with `run` is the pane's only client to give.
///
/// It asks once `run` has printed something of the pane's. `run` is attached
/// then, and the server leaves the answer to it. So nobody answers if `run` does
/// not, and the program waits for good.
#[cfg(unix)]
fn run_answers_what_a_terminal_would_and_once(daemon: &Daemon) {
    let dir = tempfile::tempdir().unwrap();
    let mut gate = ReleaseGate::new(dir.path().join("ask"));
    let asks = r#"
        stty raw -echo min 1 time 0
        hex() { od -An -tx1 | tr -d ' \n'; }
        printf 'attached.'
        while [ ! -e "$1" ]; do sleep 0.1; done
        printf '\033[c'
        first=$(dd bs=1 count=5 2>/dev/null | hex)
        stty min 0 time 10
        printf 'told:%s then:%s.' "$first" "$(dd bs=64 count=1 2>/dev/null | hex)"
    "#;
    let path = gate.path.display().to_string();
    let mut run = start(daemon, &["run", "--", "/bin/sh", "-c", asks, "sh", &path]);
    let mut stdout = run.stdout.take().unwrap();
    let (printed, prints) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0; 256];
        while let Ok(n @ 1..) = stdout.read(&mut chunk) {
            let _ = printed.send(chunk[..n].to_vec());
        }
    });

    let deadline = Instant::now() + SETTLE_WITHIN;
    let mut seen = String::new();
    let mut until = |what: &str| {
        while !seen.contains(what) {
            match prints.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(more) => seen.push_str(&String::from_utf8_lossy(&more)),
                Err(e) => {
                    let _ = run.kill();
                    panic!("run never printed {what:?} ({e}): {seen:?}");
                }
            }
        }
    };
    until("attached.");
    gate.release();
    // ESC [ ? 6 c, and nothing after it.
    until("told:1b5b3f3663 then:.");
    assert!(run.wait().expect("run ends").success());
}

/// A command need not end its last line. The report is still on one of its own.
fn run_reports_on_a_line_of_its_own(daemon: &Daemon) {
    let unended = if cfg!(windows) {
        "echo|set /p=tty7_e2e_unended"
    } else {
        "printf tty7_e2e_unended"
    };
    let mut args = vec!["run".to_string(), "--json".into(), "--".into()];
    args.extend(one_shot(unended));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = output_in_time(daemon.cli(&args));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("tty7_e2e_unended"), "{stdout}");
    let last = stdout.lines().last().expect("a last line");
    let json: serde_json::Value =
        serde_json::from_str(last).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
    assert!(json["pane"].is_u64(), "{json}");
}

/// A workspace is held over a connection, and a command's ends with it. So
/// `ws attach` took the workspace from the window that had it and dropped it
/// again, and `ws detach` reported a success for letting go of nothing.
fn ws_attach_and_detach_refuse_and_leave_the_holder_its_workspace(daemon: &Daemon) {
    let made = daemon.run_json(&["ws", "new", "held"]);
    let ws = made["id"].as_str().expect("a workspace id").to_string();
    let held_by = || daemon.run_json(&["ws", "ls"])["workspaces"][0]["attached"].clone();
    let window = ControlClient::connect_at(
        &daemon.control_endpoint(),
        &ControlHello::gui("e2e-window", "e2e-desk"),
    )
    .expect("connect as a window does");

    let mut wrong = Vec::new();
    let mut refuses = |args: &[&str]| {
        let out = output_in_time(daemon.cli(args));
        let why = String::from_utf8_lossy(&out.stderr);
        if out.status.code() != Some(1)
            || !out.stdout.is_empty()
            || !why.contains("nothing was changed")
        {
            wrong.push(format!("{args:?} was not refused: {out:?}"));
        }
    };
    let verbs = [
        &["ws", "attach", &ws][..],
        &["ws", "attach", &ws, "--json"],
        &["ws", "detach", &ws],
        &["ws", "detach", &ws, "--json"],
    ];

    // Nobody has it.
    for args in verbs {
        refuses(args);
    }

    let mut disturbed = Vec::new();
    for args in verbs {
        window
            .request(ControlRequest::WorkspaceAttach { id: ws.clone() })
            .expect("claim the workspace");
        assert_eq!(held_by(), "e2e-desk");
        refuses(args);
        // The word that somebody took it goes out before the taker has its
        // answer, so it is here before the answer to this.
        window
            .request(ControlRequest::MachineGet)
            .expect("the window's connection still answers");
        while let Some(event) = window.next_event(Duration::ZERO) {
            if matches!(event, ControlEvent::Preempted { .. }) {
                disturbed.push(format!("{args:?}: the window was told {event:?}"));
            }
        }
        let holder = held_by();
        if holder != "e2e-desk" {
            disturbed.push(format!("{args:?}: {holder} has it afterwards"));
        }
    }
    assert!(
        wrong.is_empty() && disturbed.is_empty(),
        "{wrong:#?} {disturbed:#?}"
    );
}

#[cfg(unix)]
fn send_and_capture_say_what_is_missing(daemon: &Daemon) {
    let no_server = tempfile::tempdir().expect("a config directory without a server");
    for args in [
        &["send", "%1", "text"][..],
        &["send", "%1", "text", "--paste"],
        &["send", "%1", "--stdin"],
        &["capture", "%1"],
        &["exec", "%1", "--", "true"],
    ] {
        let out = contract_call(no_server.path(), args, b"");
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(
            said.contains("could not reach the tty7 server") && said.contains("pane %1"),
            "{args:?}: {said}"
        );
    }

    let paste = ["send", "%999999", "text", "--paste"];
    let out = contract_call(daemon.dir.path(), &paste, b"");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        said.contains("no such pane 999999") && said.lines().count() == 1,
        "it is the pane that is missing, and nothing else is said: {said}"
    );
}

// What `docs/cli/programs.mdx` promises to a program that calls `tty7 agents`
// and `tty7 send`. A test here that goes red means that such a program breaks:
// put the behaviour back, or change the page and tell those who rely on it.

/// Stands in for an agent in the pane of the contract tests. Once its terminal
/// leaves every key to it, there is a file `ready`. It prints what a test puts
/// into the file `say`, and once there is a file `listen` it adds what it reads
/// from its terminal to the file `heard`.
#[cfg(unix)]
fn run_contract_agent(dir: &std::path::Path) {
    let _raw = raw_mode::enable();
    std::fs::write(dir.join("ready"), "").expect("say that it is ready");
    let say = dir.join("say");
    std::thread::spawn(move || {
        loop {
            if let Ok(bytes) = std::fs::read(&say) {
                std::fs::remove_file(&say).expect("take what there is to say");
                let mut out = std::io::stdout();
                out.write_all(&bytes)
                    .and_then(|()| out.flush())
                    .expect("say it");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    while !dir.join("listen").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut heard = std::fs::File::create(dir.join("heard")).expect("the file of what is heard");
    let mut chunk = [0_u8; 4096];
    loop {
        match std::io::stdin().read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => heard.write_all(&chunk[..n]).expect("keep what is heard"),
        }
    }
}

/// A pane that [`run_contract_agent`] runs in, under the name of Claude.
#[cfg(unix)]
struct ContractAgent {
    dir: tempfile::TempDir,
    pane: u64,
}

#[cfg(unix)]
impl ContractAgent {
    fn start(daemon: &Daemon) -> ContractAgent {
        let dir = tempfile::tempdir().expect("a directory for the agent");
        let shell = ShellSpec {
            program: fake_agent(dir.path(), "claude").display().to_string(),
            args: vec![
                CONTRACT_AGENT_ARG.into(),
                dir.path().to_str().expect("a UTF-8 path").into(),
            ],
            args_are_tty7_defaults: false,
        };
        let size = WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 16,
        };
        let session = PaneClient::at(daemon.pane_endpoint())
            .spawn(None, size, Some(shell), None, None)
            .expect("a pane for the agent");
        let pane = session.pane_id();
        session.detach().expect("leave the agent running");
        let deadline = Instant::now() + SETTLE_WITHIN;
        while !dir.path().join("ready").exists() {
            assert!(Instant::now() < deadline, "the agent never came up");
            std::thread::sleep(Duration::from_millis(10));
        }
        ContractAgent { dir, pane }
    }

    fn address(&self) -> String {
        format!("%{}", self.pane)
    }

    fn say(&self, bytes: &[u8]) {
        let whole = self.dir.path().join("say.new");
        std::fs::write(&whole, bytes).expect("write what the agent is to say");
        std::fs::rename(whole, self.dir.path().join("say")).expect("have the agent say it");
    }

    /// Reports the way an agent's status hook does when it has only the
    /// terminal to report through.
    fn report(&self, event: serde_json::Value) {
        let sentinel = tty7_core::core::cli_agent::AGENT_EVENT_SENTINEL;
        self.say(format!("\x1b]777;notify;{sentinel};{event}\x07").as_bytes());
    }

    fn listen(&self) {
        std::fs::write(self.dir.path().join("listen"), "").expect("let the agent listen");
    }

    /// All that the agent has read, once that ends with `last`.
    fn heard_up_to(&self, last: &[u8]) -> Vec<u8> {
        self.heard_past(0, |heard| heard.ends_with(last), last)
    }

    /// All that the agent has read, once `last` is in what came after the first
    /// `begun` bytes.
    fn heard_up_to_after(&self, begun: usize, last: &[u8]) -> Vec<u8> {
        let holds = |heard: &[u8]| heard.windows(last.len()).any(|part| part == last);
        self.heard_past(begun, holds, last)
    }

    fn heard_past(&self, begun: usize, enough: impl Fn(&[u8]) -> bool, last: &[u8]) -> Vec<u8> {
        let deadline = Instant::now() + SETTLE_WITHIN;
        loop {
            let heard = std::fs::read(self.dir.path().join("heard")).unwrap_or_default();
            if heard.get(begun..).is_some_and(&enough) {
                return heard;
            }
            assert!(
                Instant::now() < deadline,
                "the agent never read {:?} last; the end of what it read: {:?}",
                String::from_utf8_lossy(last),
                String::from_utf8_lossy(&heard[heard.len().saturating_sub(200)..]),
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Has the agent switch bracketed paste on or off, and waits until the
    /// server knows.
    fn bracketed_paste(&self, daemon: &Daemon, on: bool) {
        self.say(if on { b"\x1b[?2004h" } else { b"\x1b[?2004l" });
        let deadline = Instant::now() + SETTLE_WITHIN;
        loop {
            let procs = daemon.run_json(&["procs", &self.address()]);
            if procs["context"]["bracketed_paste"] == on {
                return;
            }
            assert!(Instant::now() < deadline, "still not {on}: {procs}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// `tty7 args` as another program calls it: `TTY7_CONFIG_DIR` is all it says
/// of the server, and nothing else is in the environment but a home directory
/// with nothing in it, for the CLI not to look into the real one.
#[cfg(unix)]
fn contract_call(config_dir: &std::path::Path, args: &[&str], stdin: &[u8]) -> Output {
    let home = tempfile::tempdir().expect("an empty home directory");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tty7"))
        .args(args)
        .env_clear()
        .env("TTY7_CONFIG_DIR", config_dir)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("could not run tty7 {args:?}: {e}"));
    // A call that is refused may end without reading any of it.
    let _ = child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(stdin);
    child.wait_with_output().expect("tty7 ran to completion")
}

/// The JSON of a call that succeeds, which is all there is on stdout.
#[cfg(unix)]
fn contract_json(daemon: &Daemon, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let out = contract_call(daemon.dir.path(), args, stdin);
    assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{args:?} printed something else than JSON ({e}): {out:?}"));
    assert!(json.is_object(), "{args:?}: {json}");
    json
}

#[cfg(unix)]
fn contract_agents_finds_the_pane_of_a_session(daemon: &Daemon) {
    let session = "5d3a7c1e-0b52-4f0e-9a41-c1a0de000001";
    let next_session = "5d3a7c1e-0b52-4f0e-9a41-c1a0de000002";
    let other_session = "5d3a7c1e-0b52-4f0e-9a41-c1a0de000003";
    let agent = ContractAgent::start(daemon);
    let other = ContractAgent::start(daemon);
    bare_pane(daemon, "/bin/cat");
    let list = || contract_json(daemon, &["agents", "--json"], b"")["agents"].clone();
    // The list, once it has `panes`, no more and no fewer, and the entry of
    // `agent` has the status. A pane in which nothing reports is not in it.
    let until = |panes: &[u64], status: &str| {
        let mut panes = panes.to_vec();
        panes.sort_unstable();
        let deadline = Instant::now() + SETTLE_WITHIN;
        loop {
            let agents = list();
            let agents = agents.as_array().expect("`agents` is an array");
            let mut listed: Vec<u64> = agents
                .iter()
                .map(|one| one["pane_id"].as_u64().expect("`pane_id` is a number"))
                .collect();
            listed.sort_unstable();
            let own = agents.iter().find(|one| one["pane_id"] == agent.pane);
            if listed == panes && own.is_none_or(|own| own["state"]["status"] == status) {
                return agents.clone();
            }
            assert!(
                Instant::now() < deadline,
                "not {panes:?} with one that is {status}: {agents:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let pane_of = |agents: &[serde_json::Value], session: &str| {
        let mut panes = agents
            .iter()
            .filter(|one| one["state"]["session_id"] == session)
            .map(|one| one["pane_id"].clone());
        (panes.next(), panes.next())
    };
    until(&[], "");

    agent.report(serde_json::json!({"agent": "claude", "event": "session-start"}));
    let one = &until(&[agent.pane], "idle")[0];
    assert_eq!(one["agent"], "Claude", "{one}");
    assert_eq!(
        one["state"].get("session_id"),
        Some(&serde_json::Value::Null),
        "it has not said which session: {one}"
    );

    let both = [agent.pane, other.pane];
    other.report(serde_json::json!({
        "agent": "claude",
        "event": "prompt-submit",
        "session_id": other_session,
    }));
    until(&both, "idle");
    for (event, status, session) in [
        ("prompt-submit", "working", session),
        ("permission-request", "waiting", session),
        ("tool-complete", "working", session),
        ("question-asked", "waiting", session),
        ("stop", "done", session),
        ("session-start", "idle", session),
        ("prompt-submit", "working", next_session),
    ] {
        agent.report(serde_json::json!({
            "agent": "claude",
            "event": event,
            "session_id": session,
        }));
        let agents = until(&both, status);
        for (session, pane) in [(session, agent.pane), (other_session, other.pane)] {
            assert_eq!(
                pane_of(&agents, session),
                (Some(pane.into()), None),
                "the pane of {session} after {event}: {agents:?}"
            );
        }
        let its = agents.iter().find(|one| one["pane_id"] == other.pane);
        assert_eq!(
            its.map(|one| &one["state"]["status"]),
            Some(&"working".into()),
            "the other one said nothing: {agents:?}"
        );
    }

    daemon.run_ok(&["pane", "close", &agent.address()]);
    let agents = until(&[other.pane], "");
    assert_eq!(pane_of(&agents, next_session), (None, None), "{agents:?}");
}

#[cfg(unix)]
fn contract_send_presses_a_key_and_pastes_a_text(daemon: &Daemon) {
    let agent = ContractAgent::start(daemon);
    let pane = agent.address();
    agent.listen();
    agent.bracketed_paste(daemon, true);

    let json = contract_json(daemon, &["send", &pane, "--key", "C-s", "--json"], b"");
    assert_eq!(json["pane"], agent.pane, "{json}");
    assert_eq!(json["sent"], "", "{json}");
    assert_eq!(json["source"], "none", "{json}");
    assert_eq!(json["bytes"], 0, "{json}");
    assert_eq!(json["paste"], false, "{json}");
    assert_eq!(json["bracketed"], false, "{json}");
    assert_eq!(
        json.get("bracketed_paste_mode"),
        Some(&serde_json::Value::Null),
        "{json}"
    );
    assert_eq!(json["enter"], false, "{json}");
    assert_eq!(json["keys"], serde_json::json!(["c-s"]), "{json}");
    assert_eq!(agent.heard_up_to(b"\x13"), b"\x13");

    // One paste, whatever is in the text: also what would end it, or interrupt
    // the program. The Enter comes after it.
    let text = "first line\r\nsecond, \u{4e2d}\u{6587}\n\tthird\x1b[201~\x03";
    let paste = ["send", &pane, "--stdin", "--paste", "--enter", "--json"];
    let json = contract_json(daemon, &paste, text.as_bytes());
    assert_eq!(json["pane"], agent.pane, "{json}");
    assert_eq!(
        json.get("sent"),
        Some(&serde_json::Value::Null),
        "a text from stdin is not repeated: {json}"
    );
    assert_eq!(json["source"], "stdin", "{json}");
    assert_eq!(json["bytes"], text.len(), "{json}");
    assert_eq!(json["paste"], true, "{json}");
    assert_eq!(json["bracketed"], true, "{json}");
    assert_eq!(json["bracketed_paste_mode"], true, "{json}");
    assert_eq!(json["enter"], true, "{json}");
    assert_eq!(json["keys"], serde_json::json!(["enter"]), "{json}");
    let framed = "\x13\x1b[200~first line\nsecond, \u{4e2d}\u{6587}\n\tthird[201~\x1b[201~\r";
    assert_eq!(
        String::from_utf8_lossy(&agent.heard_up_to(b"\r")),
        framed,
        "what the agent read"
    );

    // Without bracketed paste there is no telling a line break from Enter. That
    // is no failure, and `bracketed` says it.
    agent.bracketed_paste(daemon, false);
    let json = contract_json(daemon, &paste, b"one\ntwo");
    assert_eq!(json["bracketed"], false, "{json}");
    assert_eq!(json["bracketed_paste_mode"], false, "{json}");
    assert_eq!(
        String::from_utf8_lossy(&agent.heard_up_to(b"two\r")),
        format!("{framed}one\rtwo\r"),
        "what the agent read"
    );

    let file = agent.dir.path().join("text");
    std::fs::write(&file, "from a file").expect("write the text");
    let file = file.to_str().expect("a UTF-8 path");
    let json = contract_json(
        daemon,
        &["send", &pane, "--from-file", file, "--enter", "--json"],
        b"",
    );
    assert_eq!(json.get("sent"), Some(&serde_json::Value::Null), "{json}");
    assert_eq!(json["source"], "file", "{json}");

    // The text goes first, whatever the order in the call.
    let json = contract_json(
        daemon,
        &["send", "--key", "C-s", &pane, "an argument", "--json"],
        b"",
    );
    assert_eq!(json["sent"], "an argument", "{json}");
    assert_eq!(json["source"], "argument", "{json}");
    assert_eq!(
        String::from_utf8_lossy(&agent.heard_up_to(b"argument\x13")),
        format!("{framed}one\rtwo\rfrom a file\ran argument\x13"),
        "what the agent read"
    );
}

#[cfg(unix)]
fn contract_send_if_session_sends_to_that_session_alone(daemon: &Daemon) {
    let session = "5d3a7c1e-0b52-4f0e-9a41-c1a0de000011";
    let next_session = "5d3a7c1e-0b52-4f0e-9a41-c1a0de000012";
    let agent = ContractAgent::start(daemon);
    let pane = agent.address();
    agent.listen();
    let paste = |session: &str, more: &[&str]| {
        let args = ["send", &pane, "--if-session", session];
        let text = ["--stdin", "--paste", "--enter", "--json"];
        let args = [&args[..], &text, more].concat();
        contract_call(daemon.dir.path(), &args, b"a text")
    };
    let nothing_sent = |out: Output| {
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert!(out.stdout.is_empty(), "no JSON of a failure: {out:?}");
        assert!(out.stderr.starts_with(b"tty7: "), "{out:?}");
    };
    let report = |event: &str, status: &str, session: &str| {
        agent.report(serde_json::json!({
            "agent": "claude",
            "event": event,
            "session_id": session,
        }));
        let deadline = Instant::now() + SETTLE_WITHIN;
        loop {
            let list = contract_json(daemon, &["agents", "--json"], b"");
            let agents = list["agents"].as_array().expect("`agents` is an array");
            if agents.iter().any(|one| {
                one["pane_id"] == agent.pane
                    && one["state"]["session_id"] == session
                    && one["state"]["status"] == status
            }) {
                return;
            }
            assert!(Instant::now() < deadline, "never {status}: {list}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    nothing_sent(paste(session, &[]));
    for (event, status) in [
        ("session-start", "idle"),
        ("prompt-submit", "working"),
        ("stop", "done"),
    ] {
        report(event, status, session);
        nothing_sent(paste(next_session, &[]));
    }
    report("permission-request", "waiting", session);
    nothing_sent(paste(session, &[]));
    report("tool-complete", "working", session);
    report("question-asked", "waiting", session);
    nothing_sent(paste(session, &[]));
    report("stop", "done", session);

    // None of that has reached the agent, and this does.
    agent.bracketed_paste(daemon, true);
    let key = ["send", &pane, "--if-session", session, "--key", "C-s"];
    contract_json(daemon, &[&key[..], &["--json"]].concat(), b"");
    let out = paste(session, &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(json["bracketed"], true, "{json}");
    let heard = b"\x13\x1b[200~a text\x1b[201~\r";
    assert_eq!(
        String::from_utf8_lossy(&agent.heard_up_to(b"\r")),
        String::from_utf8_lossy(heard),
        "what the agent read"
    );

    // The server that takes over from this one knows the session as well.
    tell_the_server(daemon, "restart");
    let out = paste(session, &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let heard = agent.heard_up_to_after(heard.len(), b"\x1b[201~\r").len();

    // A question that comes up when the text is in gets no key as its answer,
    // and that is no case of nothing sent. The call ends at the first key after
    // the report, and has keys for longer than that takes.
    let keys = ["--key", "up"].repeat(100);
    let out = std::thread::scope(|scope| {
        let sending = scope.spawn(|| paste(session, &keys));
        agent.heard_up_to_after(heard, b"\x1b[201~");
        report("permission-request", "waiting", session);
        sending.join().expect("the call ran")
    });
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "no JSON of a failure: {out:?}");
    contract_json(daemon, &["send", &pane, "--key", "C-q", "--json"], b"");
    let all = agent.heard_up_to(b"\x11");
    assert!(!all[heard..].contains(&b'\r'), "the Enter came last");

    // Another session in the same pane has nothing to do with the first.
    report("session-start", "idle", next_session);
    nothing_sent(paste(session, &[]));
    daemon.run_ok(&["pane", "close", &pane]);
    nothing_sent(paste(next_session, &[]));
}

#[cfg(unix)]
fn contract_send_fails_when_the_text_goes_in_only_in_part(daemon: &Daemon) {
    let agent = ContractAgent::start(daemon);
    let pane = agent.address();
    agent.bracketed_paste(daemon, true);

    // More than a terminal holds for a program that is not reading.
    let text = vec![b'x'; 1 << 20];
    let paste = ["send", &pane, "--stdin", "--paste", "--enter", "--json"];
    let begun = Instant::now();
    let out = contract_call(daemon.dir.path(), &paste, &text);
    let took = begun.elapsed();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        took >= Duration::from_secs(5),
        "it gave up on the agent after {took:?}"
    );
    assert!(out.stdout.is_empty(), "no JSON of a failure: {out:?}");
    assert!(out.stderr.starts_with(b"tty7: "), "{out:?}");

    // The part that went in is a paste that has ended, and was not submitted:
    // what is typed next comes right behind it.
    agent.listen();
    contract_json(daemon, &["send", &pane, "--key", "C-s", "--json"], b"");
    let heard = agent.heard_up_to(b"\x13");
    let part = heard
        .strip_prefix(b"\x1b[200~")
        .and_then(|rest| rest.strip_suffix(b"\x1b[201~\x13"))
        .unwrap_or_else(|| {
            let end = &heard[heard.len().saturating_sub(40)..];
            panic!("no paste with a start and an end: {:?}", end.escape_ascii());
        });
    assert!(
        !part.is_empty() && part.len() < text.len(),
        "{}",
        part.len()
    );
    assert!(part.iter().all(|&b| b == b'x'), "something else went in");
}

#[cfg(unix)]
fn contract_exit_codes_tell_a_wrong_call_from_a_failed_one(daemon: &Daemon) {
    let agent = ContractAgent::start(daemon);
    let pane = agent.address();
    agent.listen();
    let closed = format!("%{}", bare_pane(daemon, "/bin/cat"));
    daemon.run_ok(&["pane", "close", &closed]);

    let server = daemon.dir.path();
    let no_server = tempfile::tempdir().expect("a config directory without a server");
    let no_server = no_server.path();
    let mut wrong = Vec::new();
    for (code, config_dir, args) in [
        // Not a call that can be made: nothing is done.
        (2, server, &["agents", "--json", "--no-such-flag"][..]),
        (2, server, &["send", &pane, "--key", "no-such-key"]),
        (2, server, &["send", &pane, "--key", "C-s", "--key", "no"]),
        (2, server, &["send", &pane, "a text", "--stdin"]),
        (2, server, &["send", "", "--key", "C-s"]),
        (2, server, &["send", "", "--stdin", "--paste", "--enter"]),
        (2, server, &["send", &pane, "a text", "--if-session", ""]),
        (
            2,
            server,
            &["send", &pane, "--key", "no-such-key", "--if-session", "s"],
        ),
        // The pane is not there, or not any more.
        (1, server, &["send", "%999999", "--key", "C-s", "--json"]),
        (
            1,
            server,
            &["send", "%999999", "--stdin", "--paste", "--enter", "--json"],
        ),
        (1, server, &["send", &closed, "--key", "C-s", "--json"]),
        // An address that is none, and nothing to type or press.
        (1, server, &["send", "%3x", "--stdin", "--paste", "--enter"]),
        (1, server, &["send", &pane]),
        // The server is not there.
        (1, no_server, &["agents", "--json"]),
        (1, no_server, &["send", &pane, "--key", "C-s", "--json"]),
        (
            1,
            no_server,
            &["send", &pane, "--stdin", "--paste", "--enter", "--json"],
        ),
        // Any of these is an answer of its own for a caller that names a session:
        // nothing was sent.
        (
            3,
            server,
            &["send", "%999999", "--key", "C-s", "--if-session", "s"],
        ),
        (3, server, &["send", &closed, "a text", "--if-session", "s"]),
        (3, server, &["send", "%3x", "--stdin", "--if-session", "s"]),
        (3, server, &["send", &pane, "--if-session", "s"]),
        (3, server, &["send", &pane, "a text", "--if-session", "s"]),
        (
            3,
            no_server,
            &["send", &pane, "--stdin", "--paste", "--if-session", "s"],
        ),
        (3, no_server, &["send", &pane, "text", "--if-session", "s"]),
        (
            3,
            server,
            &["-m", "nowhere", "send", &pane, "text", "--if-session", "s"],
        ),
    ] {
        let out = contract_call(config_dir, args, b"a text");
        if out.status.code() != Some(code) || !out.stdout.is_empty() || out.stderr.is_empty() {
            wrong.push(format!("{args:?} is not a {code}: {out:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // With nothing to send, the pane has to be there all the same.
    let nothing = |config_dir, pane: &str, more: &[&str]| {
        let args = [&["send", pane, "--stdin", "--json"], more].concat();
        contract_call(config_dir, &args, b"").status.code()
    };
    assert_eq!(nothing(server, &pane, &[]), Some(0));
    assert_eq!(nothing(server, &closed, &[]), Some(1));
    assert_eq!(nothing(no_server, &pane, &[]), Some(1));
    assert_eq!(nothing(server, &pane, &["--paste"]), Some(1), "refused");

    for endpoint in ["control.sock", "daemon.sock"] {
        assert!(
            !no_server.join(endpoint).exists(),
            "a call started a server"
        );
    }

    // None of it reached the agent.
    contract_json(daemon, &["send", &pane, "--key", "C-q", "--json"], b"");
    assert_eq!(agent.heard_up_to(b"\x11"), b"\x11");
}
