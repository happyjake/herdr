use super::*;

fn sudo() -> RequesterFacts {
    RequesterFacts {
        own_helper: true,
        name: "sudo".into(),
        path: Some("/usr/bin/sudo".into()),
        root_owned: true,
        root_sudo_without_path: false,
        command: Some(CommandLine::Display("sudo printf two words".into())),
        helper_user: Some(HelperUser {
            name: "operator".into(),
            home: "/home/operator".into(),
        }),
        ssh_mark: false,
    }
}

#[test]
fn sudo_uses_the_helper_account_and_displays_the_whole_command() {
    let facts = sudo();
    let judged = judge(&facts, "[sudo] password for operator: ");
    assert!(judged.checked, "{judged:?}");
    assert_eq!(judged.asks, Asks::Password);
    assert_eq!(judged.requester.account.as_deref(), Some("operator"));
    assert_eq!(judged.command.as_deref(), Some("sudo printf two words"));
    assert!(judged.unknown.is_empty());
    assert!(judged.requester.system);
}

#[test]
fn sudo_prompt_shape_and_system_identity_are_independent() {
    let mut facts = sudo();
    for (prompt, asks) in [
        ("Password:", Asks::Password),
        ("Password: ", Asks::Password),
        ("[sudo] password for root: ", Asks::Other),
        ("Permit this command? ", Asks::Other),
    ] {
        let judged = judge(&facts, prompt);
        assert!(judged.checked);
        assert_eq!(judged.asks, asks, "{prompt}");
        assert_eq!(judged.requester.account.as_deref(), Some("operator"));
    }
    facts.command = None;
    assert_unchecked(&judge(&facts, "Password:"), &[Unknown::Command]);
    facts.command = sudo().command;
    facts.root_owned = false;
    assert_unchecked(&judge(&facts, "Password:"), &[Unknown::Program]);
    facts.path = None;
    facts.root_sudo_without_path = true;
    assert!(judge(&facts, "Password:").checked);
    facts.root_sudo_without_path = false;
    assert_unchecked(&judge(&facts, "Password:"), &[Unknown::Program]);
    facts = sudo();
    facts.helper_user = None;
    assert_unchecked(&judge(&facts, "Password:"), &[Unknown::Account]);
}

fn ssh(args: &[&str]) -> RequesterFacts {
    RequesterFacts {
        name: "ssh".into(),
        path: Some("/usr/bin/ssh".into()),
        command: Some(CommandLine::Words(
            std::iter::once("ssh")
                .chain(args.iter().copied())
                .map(Into::into)
                .collect(),
        )),
        ssh_mark: true,
        ..sudo()
    }
}

fn assert_unchecked(judged: &Judgment, unknown: &[Unknown]) {
    assert!(!judged.checked, "{judged:?}");
    assert_eq!(judged.unknown, unknown, "{judged:?}");
    assert_eq!(judged.asks, Asks::Other);
    assert_eq!(judged.requester.account, None);
    assert_eq!(judged.requester.host, None);
    assert_eq!(judged.requester.key, None);
    assert!(!judged.far);
}

#[test]
fn ssh_requires_the_system_executable_and_its_mark() {
    let prompt = "operator@host's password: ";
    let mut facts = ssh(&["operator@host"]);
    assert_eq!(judge(&facts, prompt).asks, Asks::Password);
    facts.ssh_mark = false;
    assert_unchecked(&judge(&facts, prompt), &[Unknown::Mark]);
    facts.path = Some("/opt/tools/ssh".into());
    facts.ssh_mark = true;
    let copy = judge(&facts, prompt);
    assert_unchecked(&copy, &[Unknown::Program]);
    assert!(!copy.requester.system);
    assert_eq!(copy.requester.program, "ssh");
    facts.path = Some("/usr/bin/ssh-add".into());
    assert_unchecked(&judge(&facts, prompt), &[Unknown::Program]);
    facts.path = Some("/usr/bin/ssh".into());
    facts.command = Some(CommandLine::Display("ssh operator@host".into()));
    assert_unchecked(&judge(&facts, prompt), &[Unknown::Options]);
    facts.command = None;
    assert_unchecked(
        &judge(&facts, prompt),
        &[Unknown::Options, Unknown::Command],
    );
    facts.own_helper = false;
    assert_unchecked(&judge(&facts, prompt), &[Unknown::Caller]);
}

#[test]
fn ssh_parses_both_option_runs_and_keeps_the_first_user() {
    let cases: &[(&[&str], &str)] = &[
        (&["operator@host"], "operator"),
        (&["host"], "operator"),
        (&["-l", "first", "second@host"], "first"),
        (&["first@host", "-lsecond", "exec"], "first"),
        (&["-oUser=first", "-l", "second", "host"], "first"),
        (&["-lfirst", "-o", "User second", "host"], "first"),
        (&["-ttoUsEr = first", "second@host"], "first"),
        (&["host", "-lo@realm", "-oUser=second", "exec"], "o@realm"),
        (&["o@realm@host"], "o@realm"),
        (&["host", "tool", "-p", "2222"], "operator"),
        (&["--", "host", "-p", "2222"], "operator"),
        (&["host", "--", "-p2222"], "operator"),
        (&["host", "-", "-p2222"], "operator"),
        (&["host", "", "-p2222"], "operator"),
        (&["-i", "two words", "host"], "operator"),
        (
            &[
                "-o",
                "SendEnv=GIT_PROTOCOL",
                "git@host",
                "git-upload-pack 'x'",
            ],
            "git",
        ),
        (&["-46AaCfKkNnqsTtvXxYy", "host"], "operator"),
        (
            &[
                "-D1080",
                "-E",
                "output",
                "-e%",
                "-i./key",
                "-L8000:host:80",
                "-R9000:host:90",
                "host",
            ],
            "operator",
        ),
    ];
    for &(argv, user) in cases {
        let judged = judge(&ssh(argv), &format!("{user}@host's password: "));
        assert!(judged.checked, "{argv:?}: {judged:?}");
        assert!(judged.unknown.is_empty());
        assert!(judged.requester.system);
        assert_eq!(judged.asks, Asks::Password, "{argv:?}");
        assert_eq!(judged.requester.account.as_deref(), Some(user), "{argv:?}");
        assert_eq!(judged.requester.host.as_deref(), Some("host"), "{argv:?}");
    }
}

#[test]
fn ssh_checks_only_allowlisted_options() {
    for option in [
        "BatchMode=no",
        "ConnectionAttempts=2",
        "ConnectTimeout=5",
        "Compression=yes",
        "IdentitiesOnly=yes",
        "IdentityFile=~/key",
        "KbdInteractiveAuthentication=no",
        "LogLevel=ERROR",
        "NumberOfPasswordPrompts=1",
        "PasswordAuthentication=yes",
        "PreferredAuthentications=publickey,password",
        "PubkeyAuthentication=yes",
        "RequestTTY=auto",
        "SendEnv=VAR OTHER",
        "ServerAliveCountMax=2",
        "ServerAliveInterval=60",
        "SetEnv=SCALAR=%literal",
        "TCPKeepAlive=yes",
        "User=operator",
    ] {
        assert!(
            judge(&ssh(&["-o", option, "host"]), "operator@host's password: ").checked,
            "{option}"
        );
    }
    let rejected = [
        ("p", "2222"),
        ("J", "jump"),
        ("F", "config"),
        ("W", "host:22"),
        ("o", "ProxyCommand=command"),
        ("o", "HostName=other"),
        ("o", "HostKeyAlias=other"),
        ("o", "StrictHostKeyChecking=no"),
        ("o", "AddKeysToAgent=yes"),
        ("o", "Unrecognized=yes"),
    ];
    for (flag, value) in rejected {
        let separate = format!("-{flag}");
        let glued = format!("-{flag}{value}");
        let grouped = format!("-tv{flag}");
        let grouped_glued = format!("-tv{flag}{value}");
        for argv in [
            vec![separate.as_str(), value, "host"],
            vec![glued.as_str(), "host"],
            vec![grouped.as_str(), value, "host"],
            vec![grouped_glued.as_str(), "host"],
            vec!["host", separate.as_str(), value, "cmd"],
            vec!["host", grouped_glued.as_str(), "cmd"],
        ] {
            let judged = judge(&ssh(&argv), "operator@host's password: ");
            assert_unchecked(&judged, &[Unknown::Options]);
            assert!(judged.requester.system, "{argv:?}");
        }
    }
    for argv in [
        vec!["ssh://operator@host"],
        vec![""],
        vec![],
        vec!["host", "-l"],
        vec!["host", "-o", "User"],
        vec!["host", "-o", "User=   "],
        vec!["-l'operator'", "host"],
        vec!["-i", "a\\b", "host"],
        vec!["-i${HOME}/key", "host"],
        vec!["-oIdentityFile=%d/key", "host"],
        vec!["-oUser=%u", "host"],
        vec!["operator@${DEST}"],
        vec!["-o", "User name extra", "host"],
        vec!["host", "-M"],
        vec!["\"host\""],
    ] {
        assert_unchecked(
            &judge(&ssh(&argv), "operator@host's password: "),
            &[Unknown::Options],
        );
    }
}

#[test]
fn ssh_distinguishes_its_own_prompts_from_far_questions() {
    let facts = ssh(&["operator@host"]);
    for (prompt, asks, key) in [
        ("operator@canonical.host's password: ", Asks::Password, None),
        ("another@host's password: ", Asks::Other, None),
        ("text before operator@host's password: ", Asks::Other, None),
        ("operator@host's password:", Asks::Other, None),
        ("operator@host's password: suffix", Asks::Other, None),
        ("Enter operator@host's old password: ", Asks::Other, None),
        ("Enter operator@host's new password: ", Asks::Other, None),
        (
            "Enter passphrase for key '/home/operator/.ssh/id': ",
            Asks::Passphrase,
            Some("~/.ssh/id"),
        ),
        (
            "Enter passphrase for key '/home/operator-other/id': ",
            Asks::Passphrase,
            Some("/home/operator-other/id"),
        ),
        (
            "Enter passphrase for key 'relative key': ",
            Asks::Passphrase,
            None,
        ),
        (
            "The authenticity of host 'host' can't be established.",
            Asks::Other,
            None,
        ),
    ] {
        let judged = judge(&facts, prompt);
        assert!(judged.checked, "{prompt}");
        assert_eq!(judged.asks, asks, "{prompt}");
        assert_eq!(judged.requester.account.as_deref(), Some("operator"));
        assert_eq!(judged.requester.key.as_deref(), key, "{prompt}");
        assert!(!judged.far);

        let remote = judge(&facts, &format!("(operator@canonical.host) {prompt}"));
        assert!(remote.checked && remote.far, "{prompt}: {remote:?}");
        assert_eq!(remote.asks, Asks::Other, "{prompt}");
        assert_eq!(remote.requester.key, None);
    }
    let prompt = format!("Enter passphrase for key '/{}': ", "é".repeat(49) + "x");
    let judged = judge(&facts, &prompt);
    assert_eq!(judged.asks, Asks::Passphrase);
    assert_eq!(judged.requester.key, None);
    let judged = judge(&ssh(&["host"]), "(operator@host) Password:");
    assert!(judged.far);
    assert_eq!(judged.requester.account, None);
}

#[test]
fn command_and_prompt_escape_controls_and_fit_the_wire_limits() {
    let mut facts = ssh(&[
        "operator@host",
        "run\n\t\r\u{1b}\u{85}\u{2028}\u{202e}\u{2069}é",
    ]);
    let judged = judge(&facts, "line\n\t\r\u{061c}\u{200f}\u{2029}");
    assert_eq!(
        judged.command.as_deref(),
        Some(r"ssh operator@host run\n\t\r\u{1b}\u{85}\u{2028}\u{202e}\u{2069}é")
    );
    assert_eq!(judged.prompt, r"line\n\t\r\u{61c}\u{200f}\u{2029}");
    assert!(!judged.command_cut);
    facts.command = Some(CommandLine::Display(format!("{}\n", "é".repeat(2047))));
    assert!(!judge(&facts, "").command_cut);
    facts.command = Some(CommandLine::Display(format!("{}\né", "x".repeat(4095))));
    let judged = judge(&facts, &format!("{}\n!", "é".repeat(398)));
    assert_eq!(judged.command.as_deref(), Some("x".repeat(4095).as_str()));
    assert!(judged.command_cut);
    assert_eq!(judged.prompt, format!("{}\\n", "é".repeat(398)));

    let long_user = "a".repeat(401);
    let destination = format!("{long_user}@host");
    let judged = judge(
        &ssh(&[&destination]),
        &format!("{destination}'s password: "),
    );
    assert_eq!(judged.asks, Asks::Password);
    assert_eq!(judged.prompt.chars().count(), 400);
}
