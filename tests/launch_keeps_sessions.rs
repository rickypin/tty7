//! Opening the app never ends the sessions it finds.
//!
//! `restore_session` off used to have every launch stop the server and start
//! another, with everything that was running in it. What a launch does with
//! the server it finds is decided in `main` before there is a window, so this
//! runs the real binary against a real server with a shell in it.
//!
//! Linux only: without a display gpui runs there with no windows, which is as
//! far as this has to go. Elsewhere it would put one on the screen.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tty7_core::client::PaneClient;
use tty7_core::core::session::{WindowView, WindowViews};
use tty7_core::daemon::protocol::{ClientMsg, ShellSpec, WinSize};

const WITHIN: Duration = Duration::from_secs(60);

/// The app in a home of its own, with nothing inherited that could lead it to
/// a real one or to a display.
fn app(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tty7-app"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("SHELL", "/bin/sh")
        .arg("--config-dir")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

struct Running {
    child: Child,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ends whatever serves `0` by then: a launch that replaced the server leaves
/// one this test did not start.
struct Served<'a>(&'a Path);

impl Drop for Served<'_> {
    fn drop(&mut self) {
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(self.0.join("daemon.sock"))
        {
            let _ = ClientMsg::Shutdown.encode(&mut stream);
        }
    }
}

#[test]
fn a_launch_that_restores_nothing_leaves_the_server_and_its_shells_running() {
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(
        dir.join("config.json"),
        r#"{"restore_session": false, "install_cli_on_path": false, "show_tray_icon": false}"#,
    )
    .unwrap();
    // The window that was up when the app was last quit.
    let left = WindowView::default();
    let views = WindowViews {
        active: Some(left.id),
        views: vec![left.clone()],
    };
    std::fs::write(
        dir.join("views.json"),
        serde_json::to_string(&views).unwrap(),
    )
    .unwrap();

    let _served = Served(dir);
    let mut server = Running {
        child: app(dir).arg("--daemon").spawn().expect("start the server"),
    };
    let panes = PaneClient::at(dir.join("daemon.sock"));
    let deadline = Instant::now() + WITHIN;
    let before = loop {
        match panes.version() {
            Ok(version) => break version.instance,
            Err(e) => assert!(Instant::now() < deadline, "the server never answered: {e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let size = WinSize {
        cols: 80,
        rows: 24,
        cell_w: 8,
        cell_h: 16,
    };
    let shell = ShellSpec {
        program: "/bin/sh".into(),
        args: Vec::new(),
        args_are_tty7_defaults: false,
    };
    let session = panes
        .spawn(None, size, Some(shell), None, Some(left.id.to_string()))
        .expect("a shell to lose");
    let pane = session.pane_id();
    session.detach().expect("nobody is looking at it");

    let mut launched = Running {
        child: app(dir).spawn().expect("launch the app"),
    };
    // Saying that the old window is not up is the last thing a launch does
    // before it opens its own, long after it has dealt with the server.
    let deadline = Instant::now() + WITHIN;
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            panic!("the launch ended the server and what ran in it ({status})");
        }
        if let Some(status) = launched.child.try_wait().unwrap() {
            panic!("the app went away before it opened a window ({status})");
        }
        let views: WindowViews =
            serde_json::from_slice(&std::fs::read(dir.join("views.json")).unwrap()).unwrap();
        if views.get(left.id).is_some_and(|view| !view.open) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the launch never got as far as its window"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(
        panes.version().expect("the server still answers").instance,
        before,
        "the same server, not one started in its place"
    );
    let listed = panes.list().expect("the server lists its panes");
    assert!(
        listed.iter().any(|p| p.pane_id == pane && p.alive),
        "the shell that was running still is: {listed:?}"
    );
}
