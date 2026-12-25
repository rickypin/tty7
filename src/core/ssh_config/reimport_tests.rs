//! What importing again does to a host that is already saved.

use super::*;

/// Saves what `config` has on top of `saved`.
fn import(saved: &mut Vec<ManagedProfile>, config: &str) -> MergeReport {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("config");
    std::fs::write(&file, config).unwrap();
    merge_imported(saved, import_profiles_from(file, home.path()))
}

fn saved(config: &str) -> Vec<ManagedProfile> {
    let mut saved = Vec::new();
    import(&mut saved, config);
    saved
}

fn named(hosts: &[HostOptions]) -> Vec<String> {
    hosts.iter().map(HostOptions::to_string).collect()
}

fn rule(kind: ForwardKind, port: u16, target: &str) -> ForwardRule {
    ForwardRule {
        kind,
        bind: HostPort::new("127.0.0.1", port),
        target: HostPort::new(target, 80),
        description: String::new(),
        enabled: true,
    }
}

#[test]
fn checking_comes_back_when_the_file_no_longer_turns_it_off() {
    for after in [
        "Host web\n",
        "Host web\n  StrictHostKeyChecking ask\n",
        "StrictHostKeyChecking yes\nHost web\n  StrictHostKeyChecking no\n",
    ] {
        let mut hosts = saved("Host web\n  StrictHostKeyChecking no\n");
        assert_eq!(hosts[0].verify_host_keys, Some(false));
        let report = import(&mut hosts, after);
        assert_eq!(hosts[0].verify_host_keys, None, "{after:?}");
        assert_eq!((report.stats.updated, report.stats.unchanged), (1, 0));
        assert_eq!(named(&report.changed), ["web (StrictHostKeyChecking)"]);
        assert!(report.kept.is_empty());
    }
}

#[test]
fn an_import_does_not_turn_checking_off_for_a_saved_host() {
    for own in [None, Some(true)] {
        let mut hosts = saved("Host web\n");
        hosts[0].verify_host_keys = own;
        let config = "Host web db\n  StrictHostKeyChecking no\n";
        for added in [1, 0] {
            let report = import(&mut hosts, config);
            assert_eq!(hosts[0].verify_host_keys, own);
            assert_eq!((report.stats.added, report.stats.updated), (added, 0));
            assert_eq!(named(&report.kept), ["web (StrictHostKeyChecking)"]);
            assert!(report.changed.is_empty());
        }
        assert_eq!(hosts[1].name, "db");
        assert_eq!(hosts[1].verify_host_keys, Some(false));
    }

    // On for this host whatever tty7 does elsewhere: a file has no such word,
    // so it has nothing against it either.
    let mut hosts = saved("Host web\n");
    hosts[0].verify_host_keys = Some(true);
    let report = import(&mut hosts, "Host web\n");
    assert_eq!(hosts[0].verify_host_keys, Some(true));
    assert_eq!(
        (report.changed, report.kept),
        (Vec::new(), Vec::new()),
        "nothing to say"
    );
}

/// A saved host that nobody touched ends up as if it had only now been
/// imported, whatever it was imported from before.
#[test]
fn every_option_an_import_reads_is_brought_up_to_date() {
    const FULL: &str = "Host web\n  HostName 10.0.0.5\n  User deploy\n  Port 2222\n  \
        IdentityFile ~/.ssh/id_web\n  ProxyJump a,b\n  ForwardAgent yes\n  ConnectTimeout 15\n  \
        ServerAliveInterval 30\n  ServerAliveCountMax 4\n  Ciphers aes256-ctr\n  \
        MACs hmac-sha2-256\n  KexAlgorithms curve25519-sha256\n  HostKeyAlgorithms ssh-ed25519\n  \
        Compression yes\n  ForwardX11 yes\n  LocalForward 8080 localhost:80\n  \
        RemoteForward 9000 localhost:3000\n  DynamicForward 1080\n";
    const BARE: &str = "Host web\n";
    let command = BARE.to_string() + "  ProxyCommand nc %h %p\n";
    let as_new = |hosts: &[ManagedProfile], config: &str| {
        let mut fresh = saved(config).remove(0);
        fresh.id = hosts[0].id;
        assert_eq!(hosts[0], fresh, "{config}");
    };

    let mut hosts = saved(BARE);
    let report = import(&mut hosts, FULL);
    as_new(&hosts, FULL);
    let sorted = |mut options: Vec<String>| {
        options.sort();
        options
    };
    let mut keywords: Vec<String> = FULL
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().next().unwrap().to_string())
        .collect();
    assert_eq!(
        sorted(report.changed[0].options.clone()),
        sorted(keywords.clone()),
        "each by its own name, spelled as in a config"
    );
    for keyword in &keywords {
        assert!(option_is_supported(&keyword.to_ascii_lowercase()));
    }

    let report = import(&mut hosts, FULL);
    assert_eq!(report.stats.unchanged, 1);
    assert_eq!((report.changed, report.kept), (Vec::new(), Vec::new()));

    // And back. The jump and the three forwards stay, see below.
    let report = import(&mut hosts, &command);
    keywords.retain(|k| k != "ProxyJump" && !k.ends_with("Forward"));
    keywords.push("ProxyCommand".into());
    assert_eq!(sorted(report.changed[0].options.clone()), sorted(keywords));
    assert_eq!(
        named(&report.kept),
        ["web (LocalForward 8080, RemoteForward 9000, DynamicForward 1080, ProxyJump)"]
    );
    hosts[0].proxy_jump = None;
    hosts[0].forwards.clear();
    as_new(&hosts, &command);
}

#[test]
fn a_forward_is_added_or_led_elsewhere_but_not_taken_away() {
    use ForwardKind::{Local, Remote};
    let mut hosts = saved("Host web\n  LocalForward 8080 a:80\n  LocalForward 8081 a:80\n");
    hosts[0].forwards[1].enabled = false;
    hosts[0].forwards.push(rule(Remote, 8080, "mine"));
    let mut by_name = rule(Local, 8082, "a");
    by_name.bind.host = "localhost".into();
    hosts[0].forwards.push(by_name.clone());

    let config = "Host web\n  LocalForward 8080 b:80\n  LocalForward 8081 a:80\n  \
                  LocalForward 8082 a:80\n  LocalForward 8083 a:80\n  LocalForward 8083 b:80\n";
    let report = import(&mut hosts, config);
    let mut off = rule(Local, 8081, "a");
    off.enabled = false;
    assert_eq!(
        hosts[0].forwards,
        [
            rule(Local, 8080, "b"),
            off,
            rule(Remote, 8080, "mine"),
            by_name,
            rule(Local, 8083, "a"),
        ]
    );
    assert_eq!(named(&report.changed), ["web (LocalForward)"]);
    assert_eq!(named(&report.kept), ["web (RemoteForward 8080)"]);

    let before = hosts.clone();
    let report = import(&mut hosts, config);
    assert_eq!(hosts, before);
    assert_eq!(report.stats.unchanged, 1);
    assert_eq!(named(&report.kept), ["web (RemoteForward 8080)"]);

    // One that is off does nothing the file did not ask for.
    hosts[0].forwards.truncate(2);
    let report = import(&mut hosts, "Host web\n");
    assert_eq!(hosts[0].forwards.len(), 2);
    assert_eq!(named(&report.kept), ["web (LocalForward 8080)"]);
}

/// Port 0 has the other end pick a free one, so several rules can have it.
#[test]
fn forwards_from_port_0_are_told_apart_by_where_they_go() {
    let config = "Host web\n  RemoteForward 0 a:80\n  RemoteForward 0 b:80\n";
    let mut hosts = saved("Host web\n");
    for changed in [&["web (RemoteForward)"][..], &[]] {
        let report = import(&mut hosts, config);
        assert_eq!(
            hosts[0].forwards,
            [
                rule(ForwardKind::Remote, 0, "a"),
                rule(ForwardKind::Remote, 0, "b"),
            ]
        );
        assert_eq!(named(&report.changed), changed);
        assert!(report.kept.is_empty());
    }

    let report = import(&mut hosts, "Host web\n  RemoteForward 0 b:80\n");
    assert_eq!(hosts[0].forwards.len(), 2);
    assert_eq!(named(&report.kept), ["web (RemoteForward 0)"]);
}

/// Without its jump a host would be dialled at an address that may belong to
/// another machine here, so that is left to the form, and said.
#[test]
fn a_jump_the_file_no_longer_has_stays_and_is_named() {
    let without = "Host web\n  ProxyJump none\nHost bastion\nHost *\n  ProxyJump bastion\n";
    for jump in ["bastion", "a,b"] {
        for without in ["Host web\nHost bastion\n", without] {
            let config = format!("Host web\n  ProxyJump {jump}\nHost bastion\n");
            let mut hosts = saved(&config);
            let before = hosts.clone();
            let report = import(&mut hosts, without);
            assert_eq!(hosts, before, "{jump}");
            assert_eq!(report.stats.unchanged, 2);
            assert_eq!(named(&report.kept), ["web (ProxyJump)"]);

            // Set or cleared in the form, it is the user's, who knows.
            for cleared in [false, true] {
                let host = hosts.iter_mut().find(|p| p.name == "web").unwrap();
                host.jump_chosen = true;
                host.proxy_jump = None;
                if cleared {
                    host.jump_host = None;
                }
                let before = hosts.clone();
                let report = import(&mut hosts, without);
                assert_eq!(hosts, before);
                assert!(report.kept.is_empty());
            }
        }
    }
}
