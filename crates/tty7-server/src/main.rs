use std::io;
use std::process::ExitCode;

const USAGE: &str = "\
tty7-server — the tty7 session daemon, headless

USAGE:
    tty7-server --daemon [--config-dir <dir>]
    tty7-server --stdio [--serve | --bridge] [--control-sock <path>]
    tty7-server --stdio --pane [--config-dir <dir>]
    tty7-server --stop [--config-dir <dir>]
    tty7-server --stop-instance [--config-dir <dir>]
    tty7-server agent-hook <agent> <event>

OPTIONS:
    --daemon              Serve panes and control connections until killed
    --stdio               Carry one control connection on stdin/stdout
      --serve               Answer requests in this process (no socket)
      --bridge              Forward to the machine's control socket
      --pane                Forward to the machine's *pane* socket instead
      --control-sock <p>    Use <p> as the control socket instead of the default
    --stop                Ask the running daemon to shut down, and wait for it
    --stop-instance       The same, and fail if a daemon still holds this
                          config directory afterwards (not on Windows)
    --config-dir <dir>    Use <dir> for the socket, config and session files
    --protocol            Print the dialects this binary speaks, as JSON
    -V, --version         Print the version and exit
    -h, --help            Print this help and exit
";

fn main() -> ExitCode {
    tty7_core::core::build_info::set_commit(env!("TTY7_COMMIT"));
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.first().map(String::as_str) == Some("agent-hook") {
        if let (Some(agent), Some(event)) = (args.get(1), args.get(2)) {
            tty7_core::core::agent_hooks::run_agent_hook(agent, event);
        }
        return ExitCode::SUCCESS;
    }

    match answer_only(&args) {
        Some(Answer::Version) => {
            println!("tty7-server {}", tty7_core::core::build_info::describe());
            return ExitCode::SUCCESS;
        }
        Some(Answer::Protocol) => {
            println!(
                "{}",
                tty7_core::daemon::install::RemoteProtocol::of_this_build().to_line()
            );
            return ExitCode::SUCCESS;
        }
        Some(Answer::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        None => {}
    }

    // Before anything acts on a directory: a stop given `--config-dir` and
    // no directory would otherwise stop the default directory's daemon.
    if let Some(option) = option_without_a_value(&args) {
        eprint!("tty7-server: {option} needs a value, and not an empty one\n\n{USAGE}");
        return ExitCode::FAILURE;
    }
    apply_config_dir_arg(&args);

    tty7_core::core::crash::install("server");
    tty7_core::core::logfile::install("server");

    // What a remote host is restarted with (`Installer::cycle_daemon`): the
    // graceful shutdown through the daemon's own endpoint, with the reap as
    // the fallback, for this config directory's daemon and no other.
    if has_flag(&args, tty7_core::daemon::install::STOP_INSTANCE_FLAG) {
        #[cfg(unix)]
        {
            let stopped = tty7_core::daemon::spawn::stop_outcome();
            if stopped == tty7_core::daemon::spawn::Stopped::Free {
                return ExitCode::SUCCESS;
            }
            eprintln!(
                "tty7-server: a daemon still holds this config directory{}",
                stopped.note()
            );
            return ExitCode::FAILURE;
        }
        // On Windows who holds the seat cannot be asked (the lock is a file
        // opened with no sharing), so a 0 here could not mean what the flag
        // promises. Its restart uses `--stop`.
        #[cfg(not(unix))]
        {
            eprintln!(
                "tty7-server: {} is not available on this platform; use --stop",
                tty7_core::daemon::install::STOP_INSTANCE_FLAG
            );
            return ExitCode::FAILURE;
        }
    }
    // Older clients' restart, and Windows': always succeeds.
    if has_flag(&args, "--stop") {
        tty7_core::daemon::spawn::stop();
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--stdio") {
        return match run_stdio(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("tty7-server: stdio session ended with error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if args.iter().any(|a| a == "--daemon") {
        return run_daemon();
    }

    eprint!("tty7-server: nothing to do without --daemon or --stdio\n\n{USAGE}");
    ExitCode::FAILURE
}

fn run_daemon() -> ExitCode {
    if let Err(e) = tty7_core::daemon::server::run_daemon() {
        eprintln!("tty7-server: daemon exited with error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run_stdio(args: &[String]) -> io::Result<()> {
    #[cfg(windows)]
    {
        run_stdio_windows(args)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--stdio is not available on this platform",
        ))
    }

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        use tty7_core::daemon::duplex::StdioDuplex;
        use tty7_core::daemon::spawn;
        use tty7_core::host::local::LocalHost;
        use tty7_core::host::server;

        let force_serve = args.iter().any(|a| a == "--serve");
        let force_bridge = args.iter().any(|a| a == "--bridge");
        if force_serve && force_bridge {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--serve and --bridge ask for opposite things",
            ));
        }

        if args.iter().any(|a| a == "--pane") {
            if force_serve {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--pane is a bridge; there is nothing for --serve to answer in this process",
                ));
            }
            return bridge_panes();
        }

        let sock = match flag_value(args, "--control-sock") {
            Some(p) => std::path::PathBuf::from(p),
            None => server::control_socket_path()?,
        };

        let upstream = if force_serve {
            None
        } else {
            match UnixStream::connect(&sock) {
                Ok(s) => Some(s),
                Err(e) if force_bridge => return Err(e),
                Err(e) => {
                    log_stderr(format_args!(
                        "no control server at {} ({e})",
                        sock.display()
                    ));
                    if may_start_daemon(args) {
                        match spawn::ensure_running()
                            .map_err(io::Error::other)
                            .and_then(|()| UnixStream::connect(&sock))
                        {
                            Ok(s) => {
                                log_stderr(format_args!("started one; bridging to it"));
                                Some(s)
                            }
                            Err(e) => {
                                log_stderr(format_args!(
                                    "could not start one ({e}); serving in this process"
                                ));
                                None
                            }
                        }
                    } else {
                        log_stderr(format_args!("serving in this process"));
                        None
                    }
                }
            }
        };

        match upstream {
            Some(s) => bridge(s),
            None => {
                let link = StdioDuplex::take()?;
                server::serve_with(
                    link,
                    LocalHost::shared(),
                    tty7_core::daemon::server::control_services(),
                )
            }
        }
    }
}

#[cfg(unix)]
fn bridge_panes() -> io::Result<()> {
    use tty7_core::daemon::{spawn, transport};

    let upstream = match transport::connect() {
        Ok(s) => s,
        Err(e) => {
            log_stderr(format_args!(
                "no pane daemon at {} ({e}); starting one",
                transport::endpoint_display()
            ));
            spawn::ensure_running().map_err(io::Error::other)?;
            transport::connect()?
        }
    };
    bridge(upstream)
}

/// What [`bridge`] needs from the connection to the daemon: a unix socket on
/// Linux and macOS, a loopback TCP stream on Windows.
trait Upstream: io::Read + io::Write + Send + Sized + 'static {
    fn duplicate(&self) -> io::Result<Self>;
    fn shutdown_both(&self);
}

#[cfg(unix)]
impl Upstream for std::os::unix::net::UnixStream {
    fn duplicate(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_both(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(windows)]
impl Upstream for std::net::TcpStream {
    fn duplicate(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_both(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(any(unix, windows))]
fn bridge<S: Upstream>(upstream: S) -> io::Result<()> {
    use std::io::Write as _;

    let mut up_read = upstream.duplicate()?;
    let mut up_write = upstream.duplicate()?;

    let feeder_socket = upstream.duplicate()?;
    let feeder = std::thread::Builder::new()
        .name("tty7-stdio-bridge-in".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let _ = io::copy(&mut stdin, &mut up_write);
            feeder_socket.shutdown_both();
        })?;

    let mut stdout = io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match up_read.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                stdout.write_all(&buf[..n])?;
                stdout.flush()?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                upstream.shutdown_both();
                drop(feeder);
                return Err(e);
            }
        }
    }

    upstream.shutdown_both();
    drop(feeder);
    Ok(())
}

/// `--stdio` on a Windows host: always a bridge, to the daemon's loopback
/// endpoints (a TCP port and a token, recorded in the config directory).
///
/// There is no `--serve` here. Serving in this process needs stdin and stdout
/// as a duplex the control server can own, which only exists on unix; and a
/// remote Windows host always has a daemon to bridge to, because the installer
/// starts one before any link is opened.
///
/// A daemon this starts itself — the fallback when none answers — lives inside
/// the SSH session's job object and ends with that connection. The installer
/// launches the long-lived one outside of it; see `install::windows_host`.
#[cfg(windows)]
fn run_stdio_windows(args: &[String]) -> io::Result<()> {
    use std::time::{Duration, Instant};
    use tty7_core::daemon::{spawn, transport};
    use tty7_core::host::server;

    let force_serve = args.iter().any(|a| a == "--serve");
    let force_bridge = args.iter().any(|a| a == "--bridge");
    if force_serve && force_bridge {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--serve and --bridge ask for opposite things",
        ));
    }
    if force_serve {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--serve is not available on Windows; without it, --stdio bridges to the daemon",
        ));
    }

    if args.iter().any(|a| a == "--pane") {
        let upstream = match transport::connect() {
            Ok(s) => s,
            Err(e) => {
                log_stderr(format_args!(
                    "no pane daemon at {} ({e}); starting one",
                    transport::endpoint_display()
                ));
                spawn::ensure_running().map_err(io::Error::other)?;
                transport::connect()?
            }
        };
        return bridge(upstream);
    }

    let explicit = flag_value(args, "--control-sock");
    let connect = || match &explicit {
        Some(path) => transport::connect_endpoint_at(std::path::Path::new(path)),
        None => server::connect_control(),
    };
    let upstream = match connect() {
        Ok(s) => s,
        Err(e) if force_bridge || !may_start_daemon(args) => return Err(e),
        Err(e) => {
            log_stderr(format_args!(
                "no control server answering ({e}); starting one"
            ));
            spawn::ensure_running().map_err(io::Error::other)?;
            // `ensure_running` returns once the pane endpoint answers; the
            // control listener opens a moment after it.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match connect() {
                    Ok(s) => break s,
                    Err(e) if Instant::now() >= deadline => return Err(e),
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        }
    };
    bridge(upstream)
}
fn may_start_daemon(args: &[String]) -> bool {
    flag_value(args, "--control-sock").is_none()
}

/// The value given to `option`, one of [`VALUE_OPTIONS`]: `option value` or
/// `option=value`, read the way [`has_flag`] reads the arguments, so that
/// what one reader takes for another option's value the other does not take
/// for an option. `--control-sock --config-dir=/x` names a socket, and no
/// directory.
fn flag_value(args: &[String], option: &str) -> Option<String> {
    let with_eq = format!("{option}=");
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if let Some(v) = arg.strip_prefix(&with_eq) {
            return Some(v.to_string());
        }
        if arg == option {
            return it.next().cloned();
        }
        if VALUE_OPTIONS.contains(&arg.as_str()) {
            it.next();
        }
    }
    None
}

/// The first of [`VALUE_OPTIONS`] given without a value: as the last
/// argument, with nothing after it, or with an empty one (`--config-dir ""`,
/// `--config-dir=`). An empty path is not a default: joined with a file
/// name, it names that file in the current directory, so a stop given one
/// would stop the daemon of whatever directory it was run in. `.` is how to
/// mean the current directory.
fn option_without_a_value(args: &[String]) -> Option<&'static str> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let Some(option) = VALUE_OPTIONS
            .into_iter()
            .find(|&option| arg == option || arg.starts_with(&format!("{option}=")))
        else {
            continue;
        };
        let value = match arg.split_once('=') {
            Some((_, value)) => Some(value),
            None => it.next().map(String::as_str),
        };
        if value.is_none_or(str::is_empty) {
            return Some(option);
        }
    }
    None
}

/// The options whose value, unless given with `=`, is the next argument.
const VALUE_OPTIONS: [&str; 2] = ["--control-sock", "--config-dir"];

/// What the arguments ask to be told instead of anything being done, if
/// that is all: these print and exit at once, before every other flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Version,
    Protocol,
    Help,
}

/// [`Answer`], with the flags read by [`has_flag`]: a path that reads like
/// one is a path. Otherwise `--stop-instance --config-dir --help` would
/// print the usage and exit 0 — reported as a stop that succeeded, without
/// a stop.
fn answer_only(args: &[String]) -> Option<Answer> {
    if has_flag(args, "--version") || has_flag(args, "-V") {
        Some(Answer::Version)
    } else if has_flag(args, tty7_core::daemon::install::PROTOCOL_FLAG) {
        Some(Answer::Protocol)
    } else if has_flag(args, "--help") || has_flag(args, "-h") {
        Some(Answer::Help)
    } else {
        None
    }
}

/// Whether `flag` is given as an argument of its own, and not as the value
/// of an option that takes one: `--control-sock --stop` names a socket.
/// For the flags that stop a daemon, which a path must never turn into, and
/// the ones that answer and exit instead ([`answer_only`]).
fn has_flag(args: &[String], flag: &str) -> bool {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == flag {
            return true;
        }
        if VALUE_OPTIONS.contains(&arg.as_str()) {
            it.next();
        }
    }
    false
}

fn log_stderr(args: std::fmt::Arguments<'_>) {
    eprintln!("tty7-server: {args}");
}

fn apply_config_dir_arg(args: &[String]) {
    if let Some(path) = flag_value(args, "--config-dir") {
        tty7_core::core::config::set_config_dir(path.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_named_control_socket_suppresses_starting_a_daemon() {
        assert!(may_start_daemon(&argv(&[])));
        assert!(may_start_daemon(&argv(&["--serve"])));
        assert!(!may_start_daemon(&argv(&["--control-sock", "/tmp/x.sock"])));
        assert!(!may_start_daemon(&argv(&["--control-sock=/tmp/x.sock"])));
    }

    /// A path that happens to read like a stop flag is a path: the bridge
    /// it names is what was asked for, not a stop of this directory's
    /// daemon.
    #[test]
    fn a_stop_flag_given_as_an_options_value_is_not_the_flag() {
        let stop = tty7_core::daemon::install::STOP_INSTANCE_FLAG;
        assert!(has_flag(&argv(&[stop]), stop));
        assert!(has_flag(&argv(&["--config-dir", "/x", stop]), stop));
        assert!(has_flag(&argv(&["--control-sock=/x", "--stop"]), "--stop"));
        assert!(!has_flag(
            &argv(&["--stdio", "--bridge", "--control-sock", stop]),
            stop
        ));
        assert!(!has_flag(
            &argv(&["--daemon", "--config-dir", "--stop"]),
            "--stop"
        ));
        assert!(!has_flag(&argv(&["--control-sock=--stop"]), "--stop"));
    }

    /// An option's value is read the way the flags are: a value another
    /// option takes is not an option, and a stop finds the directory it was
    /// given, not one hidden in a socket's path.
    #[test]
    fn an_options_value_is_read_past_the_values_other_options_take() {
        let stop = tty7_core::daemon::install::STOP_INSTANCE_FLAG;
        let dir = |args: &[&str]| flag_value(&argv(args), "--config-dir");
        assert_eq!(dir(&[stop, "--config-dir", "/b"]).as_deref(), Some("/b"));
        assert_eq!(dir(&[stop, "--config-dir=/b"]).as_deref(), Some("/b"));
        assert_eq!(
            dir(&[
                stop,
                "--control-sock",
                "--config-dir=/a",
                "--config-dir",
                "/b"
            ])
            .as_deref(),
            Some("/b")
        );
        assert_eq!(
            dir(&["--control-sock", "--config-dir", "--config-dir", "/b"]).as_deref(),
            Some("/b")
        );
        assert_eq!(dir(&["--stdio", "--control-sock", "--config-dir=/a"]), None);
        assert_eq!(
            flag_value(
                &argv(&["--config-dir", "--control-sock=/s"]),
                "--control-sock"
            ),
            None
        );
    }

    /// A value option with nothing after it is refused before anything
    /// runs, rather than read as given no directory: `--stop-instance
    /// --config-dir` must not stop the default directory's daemon.
    #[test]
    fn an_option_given_no_value_is_missing_it() {
        let stop = tty7_core::daemon::install::STOP_INSTANCE_FLAG;
        let missing = |args: &[&str]| option_without_a_value(&argv(args));
        assert_eq!(missing(&[stop, "--config-dir"]), Some("--config-dir"));
        assert_eq!(
            missing(&["--config-dir", "/x", "--control-sock"]),
            Some("--control-sock")
        );
        assert_eq!(missing(&[stop, "--config-dir", "/x"]), None);
        assert_eq!(missing(&[stop, "--config-dir=/x"]), None);
        // Taken as `--control-sock`'s value, not left without one.
        assert_eq!(missing(&["--control-sock", "--config-dir"]), None);
        assert_eq!(missing(&[stop]), None);
        // An empty value is none: as a path it is the current directory.
        assert_eq!(missing(&[stop, "--config-dir", ""]), Some("--config-dir"));
        assert_eq!(missing(&[stop, "--config-dir="]), Some("--config-dir"));
        assert_eq!(missing(&["--control-sock="]), Some("--control-sock"));
        assert_eq!(missing(&[stop, "--config-dir", "."]), None);
        assert_eq!(missing(&[stop, "--config-dir=a=b"]), None);
    }

    /// Nor does a path read like a flag that answers and exits: the stop it
    /// came with must not exit 0 without stopping anything.
    #[test]
    fn an_answering_flag_given_as_an_options_value_is_not_the_flag() {
        let stop = tty7_core::daemon::install::STOP_INSTANCE_FLAG;
        let protocol = tty7_core::daemon::install::PROTOCOL_FLAG;
        assert_eq!(answer_only(&argv(&["--version"])), Some(Answer::Version));
        assert_eq!(answer_only(&argv(&["-V"])), Some(Answer::Version));
        assert_eq!(answer_only(&argv(&[protocol])), Some(Answer::Protocol));
        assert_eq!(answer_only(&argv(&["-h"])), Some(Answer::Help));
        assert_eq!(
            answer_only(&argv(&["--config-dir", "/x", "--help"])),
            Some(Answer::Help)
        );
        assert_eq!(answer_only(&argv(&[stop, "--config-dir", "/x"])), None);
        for value in ["--help", "-h", "--version", "-V", protocol] {
            assert_eq!(
                answer_only(&argv(&[stop, "--config-dir", value])),
                None,
                "{value} as the config directory"
            );
            assert_eq!(
                answer_only(&argv(&["--stdio", "--control-sock", value])),
                None,
                "{value} as the control socket"
            );
        }
    }
}
