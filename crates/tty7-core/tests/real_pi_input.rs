//! Manual integration test for the real Pi host extension input channel.
//!
//! Default CI has no real Pi runtime and never runs this test because it is
//! `#[ignore]`. To run it on a machine with Pi installed and configured:
//!
//!   TTY7_REAL_AGENT_TESTS=1 cargo test -p tty7-core --test real_pi_input -- --ignored --nocapture
//!
//! `TTY7_REAL_PI_BIN` overrides the `pi` executable and `TTY7_REAL_PI_ARGS`
//! overrides the default non-interactive arguments (`-p "Reply with OK"`).
//! When Pi is not on PATH the test prints a skip note and succeeds.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use tty7_core::core::agent_hooks::{HookAgent, HookTarget, install_hooks};
use tty7_core::core::agent_input::{
    AGENT_SESSION_ID_ENV, AGENT_SESSION_INPUT_ENV, AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
    AgentSessionInputQueue, ack_path, enqueue_item, prepare_queue_dir, queue_path, write_queue,
};
use tty7_core::core::agent_session::AgentSessionId;

#[test]
#[ignore = "manual: needs a real configured Pi runtime and TTY7_REAL_AGENT_TESTS=1"]
fn real_pi_extension_consumes_the_private_queue_and_acks() {
    if std::env::var("TTY7_REAL_AGENT_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping real Pi test: TTY7_REAL_AGENT_TESTS=1 is not set");
        return;
    }
    let pi = std::env::var("TTY7_REAL_PI_BIN").unwrap_or_else(|_| "pi".to_string());
    if Command::new(&pi).arg("--version").output().is_err() {
        eprintln!("skipping real Pi test: `{pi}` is not available");
        return;
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    let qdir = dir.path().join("agent-session-input");
    std::fs::create_dir_all(&home).unwrap();
    prepare_queue_dir(&qdir).unwrap();

    // Install the generated extension into this isolated HOME. Hook events go
    // to /bin/true because no daemon is involved in this manual check.
    // This manual test binary runs one test and no other thread.
    unsafe {
        std::env::set_var("HOME", &home);
    }
    let host = tty7_core::host::local::LocalHost::shared();
    let target =
        HookTarget::local_for_exe(&*host, PathBuf::from("/bin/true")).expect("local hook target");
    install_hooks(&target, HookAgent::Pi).expect("install Pi extension");

    let id = AgentSessionId::new();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let text = format!("/real-pi-input {} do not expand this slash command", id);
    let mut queue = AgentSessionInputQueue::new(id);
    let item = enqueue_item(&mut queue, &text, now_ms).unwrap();
    write_queue(&qdir, &queue).unwrap();
    assert!(queue_path(&qdir, id).exists());

    let args =
        std::env::var("TTY7_REAL_PI_ARGS").unwrap_or_else(|_| "-p Reply with OK".to_string());
    // Load the installed extension explicitly and avoid writing a session file:
    // an inherited PI_CODING_AGENT_DIR can point Pi at another config dir, and
    // this test must not mutate the user's real Pi state.
    let extension = home.join(".pi/agent/extensions/tty7/index.ts");
    let mut cmd = Command::new(&pi);
    cmd.arg("--extension")
        .arg(&extension)
        .arg("--no-session")
        .args(args.split_whitespace())
        .current_dir(dir.path())
        .env("HOME", &home)
        .env("TTY7", "1")
        .env(AGENT_SESSION_INPUT_ENV, "1")
        .env(AGENT_SESSION_ID_ENV, id.to_string())
        .env(AGENT_SESSION_INPUT_QUEUE_DIR_ENV, &qdir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("start real pi");
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("real pi did not finish within 120s");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let output = child.wait_with_output().expect("pi output");
    assert!(
        status.success(),
        "real pi failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let ack_deadline = Instant::now() + Duration::from_secs(3);
    let ack = loop {
        if let Ok(Some(ack)) = tty7_core::core::agent_input::load_ack(&qdir, id) {
            break ack;
        }
        assert!(
            Instant::now() < ack_deadline,
            "real Pi never wrote an acceptance ack at {}",
            ack_path(&qdir, id).display()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(ack.channel_id, queue.channel_id);
    assert!(
        ack.acked
            .iter()
            .any(|entry| entry.message_id == item.message_id),
        "ack did not name the queued message: {ack:?}"
    );
}
