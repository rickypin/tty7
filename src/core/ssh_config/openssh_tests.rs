//! What a config file means, next to what OpenSSH makes of it.
//!
//! The expected values are the output of `ssh -G -F <file> <alias>` of OpenSSH
//! 9.6p1, taken down here: the tests do not run `ssh`. A line called refused is
//! one for which it gives up on the whole file.

use super::*;

/// The alias as resolved from `files`, by name under `~/.ssh`, `config` being
/// the one that is read.
fn resolve(files: &[(&str, &str)], alias: &str) -> ResolvedAlias {
    let home = home_with(files);
    let config = home.path().join(".ssh/config");
    resolve_alias_to_profile_from(config, home.path(), alias).unwrap_or_else(|| ResolvedAlias {
        profile: ManagedProfile::new(alias),
        proxy_jump: None,
    })
}

fn home_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let file = home.path().join(".ssh").join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    home
}

/// `dev` with one line of its own.
fn dev(line: &str) -> ResolvedAlias {
    resolve(&[("config", &format!("Host dev\n{line}\n"))], "dev")
}

fn imported(files: &[(&str, &str)]) -> Vec<String> {
    let home = home_with(files);
    import_profiles_from(home.path().join(".ssh/config"), home.path())
        .into_iter()
        .map(|i| i.profile.name)
        .collect()
}

#[test]
fn a_keyword_ends_at_whitespace_or_at_one_equals_sign() {
    for line in [
        "Port 2222",
        "Port=2222",
        "Port = 2222",
        "Port =2222",
        "Port= 2222",
        "Port\t=\t2222",
        "\tPort 2222\r",
        "PORT 2222 ",
        "Port 2222 # note",
        "Port \"2222\"",
        "Port=\"2222\"",
        "Port '2222'",
        "\"Port\" 2222",
    ] {
        assert_eq!(dev(line).profile.port, 2222, "{line:?}");
    }
    // Refused, all but the comment.
    for line in [
        "Port==2222",
        "Port = = 2222",
        "Port=",
        "Port",
        "Port \"2222",
        "Port 2222#x",
        "Port:2222",
        "# Port 2222",
    ] {
        assert_eq!(dev(line).profile.port, 22, "{line:?}");
    }
}

#[test]
fn values_are_unquoted_and_unescaped() {
    for (line, user) in [
        ("User=deploy", "deploy"),
        ("User = \"a\"", "a"),
        ("User \"a b\"", "a b"),
        ("User 'a b'", "a b"),
        (r"User a\ b", "a b"),
        (r"User a\b", r"a\b"),
        (r#"User "a\b""#, r"a\b"),
        (r#"User "a\"b""#, "a\"b"),
        ("User a\"b c\"d", "ab cd"),
        ("User a#b", "a#b"),
        ("User \"#x\"", "#x"),
        // Refused.
        ("User #x", ""),
        ("User \"\"", ""),
        ("User \"a", ""),
    ] {
        assert_eq!(dev(line).profile.user, user, "{line:?}");
    }
    for (line, file) in [
        ("IdentityFile=~/.ssh/id_a", "~/.ssh/id_a"),
        ("IdentityFile=\"~/.ssh/my id\"", "~/.ssh/my id"),
        (r"IdentityFile C:\Users\me\key", r"C:\Users\me\key"),
        (
            r#"IdentityFile "C:\Users\me\my key""#,
            r"C:\Users\me\my key",
        ),
    ] {
        assert_eq!(dev(line).profile.identity_files, [file], "{line:?}");
    }
    for line in ["HostName=x", "HostName = x", "HostName\t\"x\""] {
        assert_eq!(dev(line).profile.host, "x", "{line:?}");
    }
    assert_eq!(
        dev("Ciphers = \"aes256-ctr,aes128-ctr\"")
            .profile
            .algorithms
            .cipher,
        ["aes256-ctr", "aes128-ctr"]
    );
    let forwards = dev("LocalForward=8080 localhost:80\nDynamicForward = 1080")
        .profile
        .forwards;
    assert_eq!(
        forwards
            .iter()
            .map(|f| (f.kind, f.bind.port, f.target.port))
            .collect::<Vec<_>>(),
        [
            (ForwardKind::Local, 8080, 80),
            (ForwardKind::Dynamic, 1080, HostPort::default().port)
        ]
    );
}

/// `ProxyCommand` is the rest of the line as it stands, and `ProxyJump` its
/// first word.
#[test]
fn a_proxy_command_keeps_its_quotes_and_its_hash() {
    for (line, command) in [
        ("ProxyCommand=nc %h %p", "nc %h %p"),
        ("ProxyCommand = nc %h", "nc %h"),
        ("ProxyCommand nc %h # c", "nc %h # c"),
        ("ProxyCommand \"nc\" \"%h\"", "\"nc\" \"%h\""),
        ("ProxyCommand ==nc", "nc"),
    ] {
        assert_eq!(
            dev(line).profile.proxy_command.as_deref(),
            Some(command),
            "{line:?}"
        );
    }
    for (line, jump) in [
        ("ProxyJump=b", "b"),
        ("ProxyJump = b", "b"),
        ("ProxyJump b,c", "b,c"),
        ("ProxyJump b # note", "b"),
        ("ProxyJump b#note", "b"),
        ("ProxyJump b c", "b"),
        ("ProxyJump b,c d", "b,c"),
    ] {
        assert_eq!(dev(line).proxy_jump.as_deref(), Some(jump), "{line:?}");
    }
}

#[test]
fn a_host_line_is_cut_like_any_other() {
    for (line, names) in [
        ("Host=dev", &["dev"][..]),
        ("Host = dev web", &["dev", "web"]),
        ("Host dev # laptop", &["dev"]),
        ("Host=\"dev\" 'web'", &["dev", "web"]),
        ("Host !web dev web", &["dev"]),
    ] {
        let config = format!("{line}\n  Port 2222\n");
        assert_eq!(imported(&[("config", &config)]), names, "{line:?}");
        for alias in ["dev", "web"] {
            let port = if names.contains(&alias) { 2222 } else { 22 };
            assert_eq!(
                resolve(&[("config", &config)], alias).profile.port,
                port,
                "{line:?}, {alias}"
            );
        }
    }
    // Refused. What stands under such a line is nobody's, least of all the
    // host's before it.
    for line in ["Host \"web", "Host", "Host="] {
        let config = format!("Host dev\n  User me\n{line}\n  StrictHostKeyChecking no\n");
        let dev = resolve(&[("config", &config)], "dev").profile;
        assert_eq!((dev.user.as_str(), dev.verify_host_keys), ("me", None));
    }
}

#[test]
fn options_before_the_first_host_come_first() {
    let config = "User a\nIdentityFile g\nStrictHostKeyChecking ask\n\
                  Host dev\n  User b\n  IdentityFile d\n  Port 2222\n\
                  Host *\n  User c\n  IdentityFile s\n  StrictHostKeyChecking no\n";
    let dev = resolve(&[("config", config)], "dev").profile;
    assert_eq!((dev.user.as_str(), dev.port), ("a", 2222));
    assert_eq!(dev.identity_files, ["g", "d", "s"], "these add up");
    assert_eq!(dev.verify_host_keys, None);

    let off = resolve(
        &[(
            "config",
            "StrictHostKeyChecking=no\nHost *\n  StrictHostKeyChecking yes\n",
        )],
        "dev",
    );
    assert_eq!(off.profile.verify_host_keys, Some(false));
}

/// What a file says before its first `Host` belongs to whatever its `Include`
/// stands under, and is read at that place.
#[test]
fn an_include_is_read_where_it_stands() {
    let inc = "IdentityFile i1\nHost dev\n  IdentityFile i2\nHost web\n  IdentityFile i3\n";
    let files = [
        (
            "config",
            "IdentityFile r1\nInclude inc\nIdentityFile r2\nHost dev\n  IdentityFile r3\n",
        ),
        ("inc", inc),
    ];
    let keys = |alias| resolve(&files, alias).profile.identity_files;
    assert_eq!(keys("dev"), ["r1", "i1", "i2", "r2", "r3"]);
    assert_eq!(keys("web"), ["r1", "i1", "i3", "r2"]);

    for (root, inc, user, port) in [
        (
            "User a\nInclude inc\nHost *\n  User c\n",
            "User b\nPort 23\n",
            "a",
            23,
        ),
        (
            "Include inc\nUser a\nPort 24\nHost dev\n  User c\n  Port 25\n",
            "User b\nHost dev\n  Port 23\n",
            "b",
            23,
        ),
        (
            "Include inc\nPort 24\n",
            "Host web\n  User w\n  Port 1\n",
            "",
            24,
        ),
        (
            "Include=\"inc\" # x\nHost dev\n  User c\n",
            "Port 23\n",
            "c",
            23,
        ),
        ("Include nope inc\nUser a\n", "Port 23\n", "a", 23),
    ] {
        let dev = resolve(&[("config", root), ("inc", inc)], "dev").profile;
        assert_eq!((dev.user.as_str(), dev.port), (user, port), "{root:?}");
    }
}

#[test]
fn an_include_under_a_host_is_for_that_host_only() {
    let files = [
        (
            "config",
            "Host dev\n  User a\n  Include lab\n  Port 25\nHost web\n  User w\n",
        ),
        ("lab", "StrictHostKeyChecking no\nHost web *\n  Port 9\n"),
    ];
    let dev = resolve(&files, "dev").profile;
    assert_eq!((dev.user.as_str(), dev.port), ("a", 9));
    assert_eq!(dev.verify_host_keys, Some(false));
    let web = resolve(&files, "web").profile;
    assert_eq!((web.user.as_str(), web.port), ("w", 22));
    assert_eq!(web.verify_host_keys, None);

    // The lines after the `Include` are still the host's.
    let files = [
        (
            "config",
            "Host dev\n  Include inc\n  StrictHostKeyChecking no\n  Port 25\n",
        ),
        ("inc", "Host other\n  User o\n"),
    ];
    let dev = resolve(&files, "dev").profile;
    assert_eq!((dev.port, dev.verify_host_keys), (25, Some(false)));
    let web = resolve(&files, "web").profile;
    assert_eq!((web.port, web.verify_host_keys), (22, None));
    assert_eq!(
        imported(&files),
        ["dev"],
        "`other` is only read for `dev`, which it is not"
    );
}

#[test]
fn includes_nest() {
    let files = [
        ("config", "Host dev web\n  Include a\n  User z\n"),
        (
            "a",
            "IdentityFile a1\nHost dev\n  Include b\n  IdentityFile a2\n",
        ),
        (
            "b",
            "IdentityFile b1\nHost web\n  IdentityFile b2\nHost *\n  IdentityFile b3\n",
        ),
    ];
    let dev = resolve(&files, "dev").profile;
    assert_eq!(dev.identity_files, ["a1", "b1", "b3", "a2"]);
    let web = resolve(&files, "web").profile;
    assert_eq!(web.identity_files, ["a1"]);
    assert_eq!((dev.user.as_str(), web.user.as_str()), ("z", "z"));

    // A relative path starts from `~/.ssh`, not from the file it stands in.
    let files = [
        ("config", "Include conf.d/a\n"),
        ("conf.d/a", "Include b\nInclude conf.d/c\n"),
        ("conf.d/b", "User near\n"),
        ("b", "User ssh\n"),
        ("conf.d/c", "Port 23\n"),
    ];
    let dev = resolve(&files, "dev").profile;
    assert_eq!((dev.user.as_str(), dev.port), ("ssh", 23));
}

#[test]
fn a_file_included_twice_counts_twice() {
    let files = [
        (
            "config",
            "Host dev\n  Include common\nHost web\n  Include common\n",
        ),
        ("common", "Port 23\n"),
    ];
    for (alias, port) in [("dev", 23), ("web", 23), ("other", 22)] {
        assert_eq!(resolve(&files, alias).profile.port, port, "{alias}");
    }
    let home = home_with(&files);
    let report = import_report_from(home.path().join(".ssh/config"), home.path());
    assert_eq!(report.files_read, 2, "it is still one file");
}

/// Refused; here it only has to end.
#[test]
fn files_that_include_each_other_come_to_an_end() {
    let files = [
        (
            "config",
            "Include config\nInclude a\nInclude a\nHost dev\n  User me\n",
        ),
        ("a", "Include config\nInclude a\nPort 23\n"),
    ];
    let dev = resolve(&files, "dev").profile;
    assert_eq!((dev.user.as_str(), dev.port), ("me", 23));
}

#[test]
fn a_wildcard_include_takes_the_files_in_order_and_no_hidden_one() {
    let files = [
        ("config", "Include conf.d/*\n"),
        ("conf.d/.c.swp", "Port 9\n"),
        ("conf.d/b", "User b\n"),
        ("conf.d/a", "User a\n"),
    ];
    let dev = resolve(&files, "dev").profile;
    assert_eq!((dev.user.as_str(), dev.port), ("a", 22));
}

/// The first of `ProxyJump` and `ProxyCommand` is the way to the host, and
/// `none` is an answer, not the lack of one.
#[test]
fn the_first_way_to_a_host_is_the_one() {
    for (lines, jump, command) in [
        ("ProxyJump none\nProxyJump b", None, None),
        ("ProxyJump b\nProxyCommand nc", Some("b"), None),
        ("ProxyCommand nc\nProxyJump b", None, Some("nc")),
        ("ProxyCommand none\nProxyJump b", None, None),
        ("ProxyCommand none\nProxyCommand nc", None, None),
        ("ProxyJump none\nProxyCommand nc", None, Some("nc")),
        (
            "ProxyJump none\nProxyCommand nc\nProxyJump b",
            None,
            Some("nc"),
        ),
    ] {
        let dev = dev(lines);
        assert_eq!(
            (
                dev.proxy_jump.as_deref(),
                dev.profile.proxy_command.as_deref()
            ),
            (jump, command),
            "{lines:?}"
        );
    }
    let config = "Host bastion lan\n  ProxyJump none\nHost *\n  ProxyJump bastion\n";
    assert_eq!(resolve(&[("config", config)], "lan").proxy_jump, None);
    assert_eq!(
        resolve(&[("config", config)], "web").proxy_jump.as_deref(),
        Some("bastion")
    );
}

/// A value tty7 has no field for is still the first one.
#[test]
fn a_later_value_does_not_stand_in_for_the_first() {
    let config = "Ciphers +aes128-cbc\nMACs ^hmac-sha1\nHost *\n  Ciphers aes256-ctr\n  \
                  MACs hmac-sha2-256\n";
    let dev = resolve(&[("config", config)], "dev").profile;
    assert!(dev.algorithms.cipher.is_empty() && dev.algorithms.mac.is_empty());
    let config = "ConnectTimeout 1m\nHost *\n  ConnectTimeout 5\n";
    let dev = resolve(&[("config", config)], "dev").profile;
    assert_eq!(dev.connect_timeout_s, Some(60));
}

#[test]
fn times_have_units() {
    for (value, secs) in [
        ("30", Some(30)),
        ("0", Some(0)),
        ("1m30s", Some(90)),
        ("1m30", Some(90)),
        ("2H", Some(7200)),
        ("1d", Some(86400)),
        ("1w", Some(604800)),
        ("none", None),
        // Refused.
        ("1x", None),
        ("m", None),
        ("99999999999", None),
        ("9999999w", None),
    ] {
        let dev = dev(&format!(
            "ConnectTimeout {value}\nServerAliveInterval {value}"
        ))
        .profile;
        assert_eq!(
            (dev.connect_timeout_s, dev.keepalive_interval_s),
            (secs, secs),
            "{value}"
        );
    }
    let config = "ConnectTimeout none\nHost *\n  ConnectTimeout 5\n";
    let dev = resolve(&[("config", config)], "dev").profile;
    assert_eq!(dev.connect_timeout_s, Some(5));
}

#[test]
fn a_forward_written_twice_is_one() {
    let config = "LocalForward 8080 localhost:80\nHost *\n  LocalForward 8080 localhost:80\n  \
                  LocalForward 8081 localhost:80\n";
    let dev = resolve(&[("config", config)], "dev").profile;
    let ports: Vec<_> = dev.forwards.iter().map(|f| f.bind.port).collect();
    assert_eq!(ports, [8080, 8081]);
}

/// An option in a file that a host includes was set on that host.
#[test]
fn the_report_names_the_host_an_included_option_is_for() {
    let home = home_with(&[
        (
            "config",
            "SendEnv LANG\nHost dev\n  Include inc\nHost web\n  User w\n",
        ),
        (
            "inc",
            "IdentityAgent /run/agent.sock\nHost web\n  AddKeysToAgent yes\n",
        ),
    ]);
    let report = import_report_from(home.path().join(".ssh/config"), home.path());
    assert_eq!(
        report.ignored,
        [IgnoredOption {
            option: "IdentityAgent".into(),
            hosts: vec!["dev".into()],
        }]
    );
}
