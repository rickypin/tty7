//! Which known_hosts files a native SSH connection trusts, what an unreadable
//! or badly encoded one does, and what the user is told when a host key is
//! refused.
//!
//! The end-to-end checks point the home directory at a fresh one for the
//! length of a test and hold [`HOME_LOCK`] meanwhile, so two of them in one
//! process (plain `cargo test`) take turns; nextest runs each test in its own
//! process anyway.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::ssh_key::{Algorithm, PublicKey};

use super::handler::{HostKeyAction, host_key_action};
use super::known_hosts::{self, HostKeyStatus, KnownHostId};
use super::test_support::base_spec;
use super::{SshManager, declining_broker};
use crate::daemon::protocol::{NativeSshSpec, SshTestNeed, SshTestReport};

const KEY_A: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPXO/kBX63iuiTczoR6uNdl3wAFK7tGWz70jCKkKlw5r";
const KEY_B: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEUVe8YNCi/DX61b+J6+ou0f0kCiuYE2/+p0qCIU6fN4";

/// `sys.example.com` and `[sys.example.com]:2222`, hashed the way
/// `ssh-keygen -H` writes them (salt `0123456789abcdef1234`).
const HASHED_SYS: &str = "|1|MDEyMzQ1Njc4OWFiY2RlZjEyMzQ=|vnxGPHPm0i8Zzq2r6tES0VEpek8=";
const HASHED_SYS_2222: &str = "|1|MDEyMzQ1Njc4OWFiY2RlZjEyMzQ=|OyHuST3I6PUVxMyehNGoKh+CUZw=";

fn key(s: &str) -> PublicKey {
    PublicKey::from_openssh(s).unwrap()
}

fn blob(s: &str) -> String {
    s.split_whitespace().nth(1).unwrap().to_string()
}

/// A scratch directory for known_hosts files, removed on drop.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new() -> Files {
        Files {
            dir: tempfile::tempdir().expect("scratch directory"),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, bytes).expect("write a known_hosts file");
        path
    }

    fn dir_named(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::create_dir(&path).expect("make a directory");
        path
    }
}

/// Takes every permission off `path`. `None` when this process can read it
/// all the same (root, or a sandbox that keeps CAP_DAC_OVERRIDE): a check that
/// needs an unreadable file cannot be made here.
#[cfg(unix)]
fn make_unreadable(path: &Path) -> Option<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    match std::fs::read(path) {
        Ok(_) => {
            eprintln!(
                "skipped: {} is still readable after chmod 000",
                path.display()
            );
            None
        }
        Err(_) => Some(()),
    }
}

fn status(
    user: Option<&Path>,
    system: &[PathBuf],
    host: &str,
    port: u16,
    k: &str,
) -> HostKeyStatus {
    known_hosts::check_with(user, system, host, port, &key(k))
}

fn action(status: HostKeyStatus, verify_host_keys: bool) -> HostKeyAction {
    host_key_action(
        status,
        verify_host_keys,
        "example.com",
        22,
        "ssh-ed25519".to_string(),
        "SHA256:x".to_string(),
    )
}

// ---------------------------------------------------------------------------
// Which files are read, and what an unreadable one means.

#[test]
fn a_missing_users_file_is_an_unknown_host() {
    let f = Files::new();
    let missing = f.path("known_hosts");
    let no_system = f.path("ssh_known_hosts");
    assert_eq!(
        status(Some(&missing), &[no_system], "example.com", 22, KEY_A),
        HostKeyStatus::Unknown,
        "a first connection, with no known_hosts yet, is an unknown host"
    );
    assert_eq!(
        known_hosts::check_in_file(&missing, "example.com", 22, &key(KEY_A)),
        HostKeyStatus::Unknown
    );
    assert_eq!(
        status(None, &[], "example.com", 22, KEY_A),
        HostKeyStatus::Unknown,
        "no home directory at all is an unknown host too"
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_users_file_is_not_an_unknown_host() {
    let f = Files::new();
    // Readable, this file would say the key had changed.
    let user = f.write("known_hosts", format!("example.com {KEY_B}\n").as_bytes());
    let Some(()) = make_unreadable(&user) else {
        return;
    };
    for got in [
        status(Some(&user), &[], "example.com", 22, KEY_A),
        known_hosts::check_in_file(&user, "example.com", 22, &key(KEY_A)),
    ] {
        match &got {
            HostKeyStatus::Unreadable { path, error } => {
                assert_eq!(path, &user, "the status names the file it could not read");
                assert!(!error.is_empty(), "and says why");
            }
            other => panic!(
                "an unreadable known_hosts must not pass for an unknown host \
                 (which one keystroke trusts): got {other:?}"
            ),
        }
        assert!(
            matches!(action(got.clone(), true), HostKeyAction::Reject),
            "with verification on, an unreadable known_hosts refuses the key"
        );
    }
}

#[test]
fn a_directory_where_the_users_file_should_be_is_unreadable() {
    let f = Files::new();
    let user = f.dir_named("known_hosts");
    match status(Some(&user), &[], "example.com", 22, KEY_A) {
        HostKeyStatus::Unreadable { path, .. } => assert_eq!(path, user),
        other => panic!("a known_hosts that is a directory cannot be read: got {other:?}"),
    }
}

#[test]
fn an_unreadable_users_file_is_not_outvoted_by_the_system_file() {
    let f = Files::new();
    let user = f.dir_named("known_hosts");
    let system = f.write(
        "ssh_known_hosts",
        format!("example.com {KEY_A}\n").as_bytes(),
    );
    match status(Some(&user), &[system], "example.com", 22, KEY_A) {
        HostKeyStatus::Unreadable { path, .. } => assert_eq!(path, user),
        other => panic!(
            "the user's file might revoke or contradict what the system file trusts: got {other:?}"
        ),
    }
}

#[test]
fn unreadable_is_refused_only_when_verification_is_on() {
    let unreadable = HostKeyStatus::Unreadable {
        path: PathBuf::from("/home/u/.ssh/known_hosts"),
        error: "Permission denied (os error 13)".to_string(),
    };
    assert!(matches!(
        action(unreadable.clone(), true),
        HostKeyAction::Reject
    ));
    assert!(
        matches!(action(unreadable, false), HostKeyAction::Accept),
        "verify_host_keys = false still connects: only a revoked key is refused then"
    );
}

#[test]
fn a_users_file_that_is_not_utf8_is_still_read() {
    let f = Files::new();
    let mut bytes = b"# caf\xe9 \xff\n".to_vec();
    bytes.extend_from_slice(format!("example.com {KEY_A}\n").as_bytes());
    bytes.extend_from_slice(b"x\xfe.example.com ");
    bytes.extend_from_slice(format!("{KEY_B}\n").as_bytes());
    bytes.extend_from_slice(format!("other.com {KEY_B}\n").as_bytes());
    let user = f.write("known_hosts", &bytes);

    let checks: [fn(&Path, &str, &str) -> HostKeyStatus; 2] = [
        |p, h, k| known_hosts::check_in_file(p, h, 22, &key(k)),
        |p, h, k| known_hosts::check_with(Some(p), &[], h, 22, &key(k)),
    ];
    for check in checks {
        assert_eq!(
            check(&user, "example.com", KEY_A),
            HostKeyStatus::Known,
            "a stray byte in a comment must not throw away the whole file"
        );
        assert_eq!(
            check(&user, "other.com", KEY_B),
            HostKeyStatus::Known,
            "lines after a badly encoded one are still read"
        );
        assert!(
            matches!(
                check(&user, "example.com", KEY_B),
                HostKeyStatus::Changed { .. }
            ),
            "and a contradiction is still a contradiction"
        );
    }
}

// ---------------------------------------------------------------------------
// The system-wide file, beside the user's.

#[test]
fn a_host_only_the_system_file_knows_is_known() {
    let f = Files::new();
    let user = f.path("known_hosts");
    let system = f.write(
        "ssh_known_hosts",
        format!("sys.example.com {KEY_A}\n").as_bytes(),
    );
    assert_eq!(
        status(Some(&user), &[system], "sys.example.com", 22, KEY_A),
        HostKeyStatus::Known
    );
}

#[test]
fn a_key_the_system_file_revokes_is_refused_even_if_the_user_trusts_it() {
    let f = Files::new();
    let user = f.write("known_hosts", format!("example.com {KEY_A}\n").as_bytes());
    let system = f.write(
        "ssh_known_hosts",
        format!("@revoked example.com {KEY_A}\n").as_bytes(),
    );
    assert_eq!(
        status(Some(&user), &[system], "example.com", 22, KEY_A),
        HostKeyStatus::Revoked
    );
}

#[test]
fn a_key_that_contradicts_the_system_file_is_a_changed_key() {
    let f = Files::new();
    let user = f.path("known_hosts");
    let system = f.write(
        "ssh_known_hosts",
        format!("example.com {KEY_B}\n").as_bytes(),
    );
    assert_eq!(
        status(Some(&user), &[system], "example.com", 22, KEY_A),
        HostKeyStatus::Changed {
            old_fingerprint_sha256: known_hosts::fingerprint_sha256(&key(KEY_B)),
        }
    );
}

#[test]
fn a_key_both_files_contradict_is_reported_against_the_users_entry() {
    let third = PrivateKey::from(Ed25519Keypair::from_seed(&[3; 32]))
        .public_key()
        .to_openssh()
        .expect("encode a third key");
    let f = Files::new();
    let user = f.write("known_hosts", format!("example.com {KEY_B}\n").as_bytes());
    let system = f.write(
        "ssh_known_hosts",
        format!("example.com {third}\n").as_bytes(),
    );
    assert_eq!(
        status(Some(&user), &[system], "example.com", 22, KEY_A),
        HostKeyStatus::Changed {
            old_fingerprint_sha256: known_hosts::fingerprint_sha256(&key(KEY_B)),
        },
        "the user's file is read first, so its entry is the one the prompt shows"
    );
}

#[test]
fn a_match_in_either_file_is_enough() {
    let f = Files::new();
    let user = f.write("known_hosts", format!("example.com {KEY_A}\n").as_bytes());
    let system = f.write(
        "ssh_known_hosts",
        format!("example.com {KEY_B}\n").as_bytes(),
    );
    let system = [system];
    assert_eq!(
        status(Some(&user), &system, "example.com", 22, KEY_A),
        HostKeyStatus::Known
    );
    assert_eq!(
        status(Some(&user), &system, "example.com", 22, KEY_B),
        HostKeyStatus::Known,
        "as with OpenSSH, a key on file anywhere is trusted"
    );
}

#[test]
fn a_users_file_without_a_final_newline_does_not_run_into_the_system_file() {
    let f = Files::new();
    let user = f.write("known_hosts", format!("a.example.com {KEY_A}").as_bytes());
    let system = f.write(
        "ssh_known_hosts",
        format!("b.example.com {KEY_B}\n").as_bytes(),
    );
    let system = [system];
    assert_eq!(
        status(Some(&user), &system, "a.example.com", 22, KEY_A),
        HostKeyStatus::Known
    );
    assert_eq!(
        status(Some(&user), &system, "b.example.com", 22, KEY_B),
        HostKeyStatus::Known
    );
}

#[test]
fn an_unreadable_or_missing_system_file_is_skipped() {
    let f = Files::new();
    let user = f.write("known_hosts", format!("example.com {KEY_A}\n").as_bytes());
    #[allow(unused_mut)]
    let mut system = vec![f.dir_named("a-directory"), f.path("missing")];
    #[cfg(unix)]
    {
        let locked = f.write("locked", format!("example.com {KEY_B}\n").as_bytes());
        if make_unreadable(&locked).is_some() {
            system.push(locked);
        }
    }
    assert_eq!(
        status(Some(&user), &system, "example.com", 22, KEY_A),
        HostKeyStatus::Known,
        "a system file nobody here can read or fix does not stop the user's own entries"
    );
    assert_eq!(
        status(Some(&user), &system, "other.com", 22, KEY_A),
        HostKeyStatus::Unknown,
        "and does not turn an unknown host into a refusal"
    );
}

#[test]
fn system_file_entries_may_be_hashed_or_carry_a_port() {
    let f = Files::new();
    let user = f.path("known_hosts");
    let system = f.write(
        "ssh_known_hosts",
        format!(
            "{HASHED_SYS} {KEY_A}\n{HASHED_SYS_2222} {KEY_A}\n[sys2.example.com]:2222 {KEY_B}\n"
        )
        .as_bytes(),
    );
    let system = [system];
    assert_eq!(
        status(Some(&user), &system, "sys.example.com", 22, KEY_A),
        HostKeyStatus::Known
    );
    assert_eq!(
        status(Some(&user), &system, "sys.example.com", 2222, KEY_A),
        HostKeyStatus::Known
    );
    assert_eq!(
        status(Some(&user), &system, "sys2.example.com", 2222, KEY_B),
        HostKeyStatus::Known
    );
    assert_eq!(
        status(Some(&user), &system, "sys2.example.com", 22, KEY_B),
        HostKeyStatus::Unknown
    );
}

#[cfg(unix)]
#[test]
fn the_system_file_is_where_openssh_keeps_it() {
    assert_eq!(
        known_hosts::system_paths(),
        vec![PathBuf::from("/etc/ssh/ssh_known_hosts")]
    );
}

#[cfg(windows)]
#[test]
fn the_system_file_is_where_openssh_keeps_it() {
    if let Some(data) = std::env::var_os("PROGRAMDATA") {
        assert_eq!(
            known_hosts::system_paths(),
            vec![Path::new(&data).join("ssh").join("ssh_known_hosts")]
        );
    }
}

#[test]
fn known_algorithms_read_a_file_that_is_not_utf8() {
    let f = Files::new();
    let mut bytes = b"# caf\xe9\n".to_vec();
    bytes.extend_from_slice(format!("example.com {KEY_A}\n").as_bytes());
    let user = f.write("known_hosts", &bytes);
    assert_eq!(
        known_hosts::known_algorithms_in_file(&user, "example.com", 22),
        vec![Algorithm::Ed25519]
    );
}

#[test]
fn known_algorithms_count_the_system_file() {
    let f = Files::new();
    let user = f.path("known_hosts");
    let system = f.write(
        "ssh_known_hosts",
        format!("sys.example.com {KEY_A}\n").as_bytes(),
    );
    assert_eq!(
        known_hosts::known_algorithms_with(Some(&user), &[system], "sys.example.com", 22),
        vec![Algorithm::Ed25519],
        "the algorithm a host is known by, from either file, is the one to ask it for"
    );
}

// ---------------------------------------------------------------------------
// Rewriting the user's file: every byte the edit is not about stays put.

#[test]
fn deleting_an_entry_keeps_every_other_byte() {
    let f = Files::new();
    let gone = format!("example.com {KEY_A}\n");
    let mut before = b"# caf\xe9\n".to_vec();
    before.extend_from_slice(gone.as_bytes());
    before.extend_from_slice(b"x\xff.example.com ");
    before.extend_from_slice(format!("{KEY_B}\nother.com {KEY_B}").as_bytes());
    let user = f.write("known_hosts", &before);

    known_hosts::delete_in_file(
        &user,
        &KnownHostId {
            host: "example.com".into(),
            key_type: "ssh-ed25519".into(),
            keyblob: blob(KEY_A),
        },
    )
    .expect("an entry can be deleted from a file that is not UTF-8");

    let mut expected = b"# caf\xe9\n".to_vec();
    expected.extend_from_slice(b"x\xff.example.com ");
    expected.extend_from_slice(format!("{KEY_B}\nother.com {KEY_B}").as_bytes());
    assert_eq!(std::fs::read(&user).unwrap(), expected);
}

#[test]
fn overriding_a_changed_key_keeps_every_other_byte() {
    let f = Files::new();
    let mut before = b"# caf\xe9\n".to_vec();
    before.extend_from_slice(format!("example.com {KEY_B}\n").as_bytes());
    before.extend_from_slice(b"\xfe\xff junk\n");
    before.extend_from_slice(format!("other.com {KEY_B}\n").as_bytes());
    let user = f.write("known_hosts", &before);

    known_hosts::forget_superseded_in_file(&user, "example.com", 22, &key(KEY_A))
        .expect("the superseded line can be dropped from a file that is not UTF-8");

    let mut expected = b"# caf\xe9\n".to_vec();
    expected.extend_from_slice(b"\xfe\xff junk\n");
    expected.extend_from_slice(format!("other.com {KEY_B}\n").as_bytes());
    assert_eq!(std::fs::read(&user).unwrap(), expected);
}

// ---------------------------------------------------------------------------
// End to end: a real handshake against a server in this process, through the
// path Settings' connection test and a pane both take.

static HOME_LOCK: Mutex<()> = Mutex::new(());

/// The variables `known_hosts::default_path` reads the home directory from:
/// `HOME` on Unix, `USERPROFILE` elsewhere. Both are set, so the tests below
/// read the scratch file on either.
const HOME_VARS: [&str; 2] = ["HOME", "USERPROFILE"];

/// The home directory pointed at a fresh one with an empty `.ssh`, until drop.
pub(super) struct Home {
    dir: tempfile::TempDir,
    old: [Option<OsString>; 2],
    _turn: MutexGuard<'static, ()>,
}

impl Home {
    pub(super) fn new() -> Home {
        let turn = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("scratch home");
        std::fs::create_dir(dir.path().join(".ssh")).expect("make .ssh");
        let old = HOME_VARS.map(std::env::var_os);
        // SAFETY: nextest, which scripts/test.sh and CI use, runs each test in
        // a process of its own. Under a plain `cargo test`, HOME_LOCK keeps
        // only the tests with a `Home` apart: another one reading the environment
        // at the same moment is a data race, and may see the scratch home.
        for var in HOME_VARS {
            unsafe { std::env::set_var(var, dir.path()) };
        }
        Home {
            dir,
            old,
            _turn: turn,
        }
    }

    fn known_hosts(&self) -> PathBuf {
        self.dir.path().join(".ssh").join("known_hosts")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // SAFETY: as in `Home::new`; the lock is still held here.
        for (var, old) in HOME_VARS.iter().zip(&self.old) {
            unsafe {
                match old {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
    }
}

/// A server that lets anyone in with `none` auth.
struct AcceptNone;

impl russh::server::Handler for AcceptNone {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }
}

/// A server on a loopback port, on the SSH runtime, with the host key `seed`
/// makes. Returns the port and that key.
fn sshd(seed: u8) -> (u16, PublicKey) {
    let mgr = SshManager::global();
    let private = PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]));
    let public = private.public_key().clone();
    let config = Arc::new(russh::server::Config {
        inactivity_timeout: None,
        keys: vec![private],
        ..Default::default()
    });
    let listener = mgr
        .handle()
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind a loopback port");
    let port = listener.local_addr().expect("bound address").port();
    mgr.handle().spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                if let Ok(running) = russh::server::run_stream(config, socket, AcceptNone).await {
                    let _ = running.await;
                }
            });
        }
    });
    (port, public)
}

fn spec(port: u16) -> NativeSshSpec {
    let mut spec = base_spec();
    spec.host = "127.0.0.1".into();
    spec.port = port;
    spec.user = "tester".into();
    spec.verify_host_keys = true;
    spec.connect_timeout_s = Some(20);
    spec
}

/// A known_hosts line for the test server's port.
fn entry(port: u16, key: &PublicKey) -> String {
    let openssh = key.to_openssh().expect("encode the key");
    let mut parts = openssh.split_whitespace();
    let (alg, b64) = (parts.next().unwrap(), parts.next().unwrap());
    format!("[127.0.0.1]:{port} {alg} {b64}\n")
}

fn other_key() -> PublicKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[99; 32]))
        .public_key()
        .clone()
}

fn test_connection(spec: &NativeSshSpec) -> SshTestReport {
    SshManager::global().test_connection(spec)
}

fn says_where(reason: &str, port: u16) {
    assert!(
        reason.contains("127.0.0.1") && reason.contains(&port.to_string()),
        "the message names the host and port: {reason:?}"
    );
}

#[test]
fn e2e_a_known_host_connects() {
    let home = Home::new();
    let (port, key) = sshd(41);
    std::fs::write(home.known_hosts(), entry(port, &key)).unwrap();
    let got = test_connection(&spec(port));
    assert!(
        matches!(got, SshTestReport::Authenticated { .. }),
        "{got:?}"
    );
}

#[test]
fn e2e_a_first_connection_still_asks() {
    let _home = Home::new();
    let (port, _) = sshd(42);
    let got = test_connection(&spec(port));
    assert!(
        matches!(
            got,
            SshTestReport::NeedsInput {
                need: SshTestNeed::HostKeyDecision,
                ..
            }
        ),
        "no known_hosts yet: the user is asked about the new host ({got:?})"
    );
}

#[test]
fn e2e_a_changed_key_still_asks_the_changed_question() {
    let home = Home::new();
    let (port, _) = sshd(43);
    std::fs::write(home.known_hosts(), entry(port, &other_key())).unwrap();
    let got = test_connection(&spec(port));
    assert!(
        matches!(
            got,
            SshTestReport::NeedsInput {
                need: SshTestNeed::HostKeyChanged,
                ..
            }
        ),
        "a key that contradicts known_hosts gets the changed-key question, \
         not the new-host one ({got:?})"
    );
}

#[test]
fn e2e_a_known_hosts_that_is_not_utf8_still_vouches_for_the_host() {
    let home = Home::new();
    let (port, key) = sshd(44);
    let mut bytes = b"# caf\xe9\n".to_vec();
    bytes.extend_from_slice(entry(port, &key).as_bytes());
    std::fs::write(home.known_hosts(), bytes).unwrap();
    let got = test_connection(&spec(port));
    assert!(
        matches!(got, SshTestReport::Authenticated { .. }),
        "{got:?}"
    );
}

#[cfg(unix)]
#[test]
fn e2e_an_unreadable_known_hosts_stops_the_connection_and_says_why() {
    let home = Home::new();
    let (port, _) = sshd(45);
    // Readable, this would be a changed key.
    std::fs::write(home.known_hosts(), entry(port, &other_key())).unwrap();
    let Some(()) = make_unreadable(&home.known_hosts()) else {
        return;
    };
    match test_connection(&spec(port)) {
        SshTestReport::Failed { reason } => {
            says_where(&reason, port);
            assert!(
                reason.contains(&home.known_hosts().display().to_string()),
                "the message names the file: {reason:?}"
            );
            assert!(
                reason.to_lowercase().contains("permission denied"),
                "and the system's reason: {reason:?}"
            );
        }
        other => panic!(
            "an unreadable known_hosts must stop the connection before anyone is \
             asked to trust the key: got {other:?}"
        ),
    }
}

#[cfg(unix)]
#[test]
fn e2e_verification_off_connects_past_an_unreadable_known_hosts() {
    let home = Home::new();
    let (port, _) = sshd(46);
    std::fs::write(home.known_hosts(), entry(port, &other_key())).unwrap();
    let Some(()) = make_unreadable(&home.known_hosts()) else {
        return;
    };
    let mut spec = spec(port);
    spec.verify_host_keys = false;
    let got = test_connection(&spec);
    assert!(
        matches!(got, SshTestReport::Authenticated { .. }),
        "{got:?}"
    );
}

#[test]
fn e2e_a_revoked_key_is_refused_and_says_so() {
    let home = Home::new();
    let (port, key) = sshd(47);
    std::fs::write(
        home.known_hosts(),
        format!("@revoked {}", entry(port, &key)),
    )
    .unwrap();
    match test_connection(&spec(port)) {
        SshTestReport::Failed { reason } => {
            says_where(&reason, port);
            assert!(
                reason.to_lowercase().contains("revoked"),
                "the message says the key is revoked: {reason:?}"
            );
        }
        other => panic!("a revoked key is refused without asking: got {other:?}"),
    }
}

#[test]
fn e2e_a_declined_host_key_says_which_host_and_why() {
    let _home = Home::new();
    let (port, _) = sshd(48);
    let spec = spec(port);
    let asked = Arc::new(Mutex::new(None));
    let broker = declining_broker(Arc::clone(&asked));
    let mgr = SshManager::global();
    let got = mgr
        .handle()
        .block_on(mgr.open_connection_reusing(&spec, &broker, false));
    let message = match got {
        Ok(_) => panic!("a host key nobody accepted must not connect"),
        Err(e) => format!("{e:#}"),
    };
    assert_eq!(*asked.lock().unwrap(), Some(SshTestNeed::HostKeyDecision));
    says_where(&message, port);
    assert!(
        message.to_lowercase().contains("host key"),
        "the message says it was the host key that was not accepted: {message:?}"
    );
    assert!(
        !message.to_lowercase().contains("revoked"),
        "and does not blame a revocation: {message:?}"
    );
}

/// Somebody else at the address, let in by a profile that does not check. The
/// one that does is told, on a connection of its own.
#[test]
fn e2e_an_unchecked_connection_does_not_spare_the_next_profile_the_check() {
    let home = Home::new();
    let (port, _) = sshd(49);
    std::fs::write(home.known_hosts(), entry(port, &other_key())).unwrap();
    let mgr = SshManager::global();
    let checked = spec(port);
    let mut unchecked = checked.clone();
    unchecked.verify_host_keys = false;
    let dial = |spec: &NativeSshSpec| {
        let asked = Arc::new(Mutex::new(None));
        let broker = declining_broker(Arc::clone(&asked));
        let got = mgr.handle().block_on(mgr.open_connection(spec, &broker));
        (got.map(|(conn, _)| conn), *asked.lock().unwrap())
    };

    let (up, asked) = dial(&unchecked);
    let up = up.expect("it does not look at the key");
    assert_eq!(asked, None);

    let (got, asked) = dial(&checked);
    let Err(refused) = got else {
        panic!("a key that contradicts known_hosts was passed over");
    };
    assert_eq!(asked, Some(SshTestNeed::HostKeyChanged));
    says_where(&refused.to_string(), port);
    assert!(up.is_alive(), "the first one is none of its business");
    assert!(mgr.existing_connection(&checked).is_none());
}
