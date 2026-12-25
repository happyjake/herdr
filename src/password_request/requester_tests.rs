use super::*;

fn judge(facts: &RequesterFacts, prompt: &str) -> RequestFacts {
    super::judge(facts, prompt).0
}

fn display_prompt(prompt: &str) -> String {
    super::display_prompt(prompt).0
}

#[test]
fn terminal_requesters_share_sudo_identity_but_never_keep_ssh() {
    let mut facts = sudo();
    let helper_keep = super::judge(&facts, "Password:").1;
    facts.own_helper = false;
    let (request, keep, prompt) = judge_terminal(&facts);
    assert!(request.checked);
    assert_eq!(request.asks, "password");
    assert_eq!(keep, helper_keep);
    assert_eq!(prompt, "");

    let mut facts = ssh(&["operator@host"]);
    facts.own_helper = false;
    facts.ssh_mark = false;
    let (request, keep, _) = judge_terminal(&facts);
    assert!(request.checked);
    assert_eq!(request.requester.host.as_deref(), Some("host"));
    assert_eq!(request.requester.account.as_deref(), Some("operator"));
    assert_eq!(request.asks, "other");
    assert!(keep.is_none());

    let (request, keep, _) = judge_terminal(&ssh(&["-p", "2222", "host"]));
    assert_eq!(request.unknown, ["options"]);
    assert!(keep.is_none());
}

#[test]
fn kept_ids_use_the_full_requester_identity() {
    let id = |facts: &RequesterFacts, prompt: &str| super::judge(facts, prompt).1.unwrap().id;
    let mut facts = sudo();
    let first = id(&facts, "Password:");
    assert_eq!(first, "k1_NYrM2IBqb3Mbmxm4BfjXJ1KAkia85mcnsJtqLkFtbIk");
    facts.command = Some(CommandLine::Display("sudo another command".into()));
    assert_eq!(first, id(&facts, "[sudo] password for operator: "));
    facts.helper_user.as_mut().unwrap().name = "another".into();
    assert_ne!(first, id(&facts, "Password:"));

    let first = id(&ssh(&["operator@host"]), "operator@host's password: ");
    assert_eq!(
        first,
        id(
            &ssh(&["-loperator", "host", "other"]),
            "operator@alias's password: "
        )
    );
    assert_ne!(
        first,
        id(&ssh(&["operator@another"]), "operator@host's password: ")
    );
    assert_ne!(
        first,
        id(&ssh(&["another@host"]), "another@host's password: ")
    );

    let prompt = "Enter passphrase for key '/home/operator/key': ";
    let first = id(&ssh(&["operator@host"]), prompt);
    assert_eq!(first, id(&ssh(&["another@host"]), prompt));
    let mut facts = ssh(&["host"]);
    facts.helper_user.as_mut().unwrap().home = "/other".into();
    let other = "Enter passphrase for key '/other/key': ";
    assert_eq!(judge(&facts, other).requester.key.as_deref(), Some("~/key"));
    assert_ne!(first, id(&facts, other));
}

#[test]
fn kept_ids_are_omitted_for_unchecked_unknown_and_incomplete_requests() {
    let mut unchecked = sudo();
    unchecked.own_helper = false;
    let user = "a".repeat(401);
    let host = format!("{user}@host");
    let password_prompt = format!("{host}'s password: ");
    let long_command = "a".repeat(4096);
    let cases = [
        (unchecked, "Password:"),
        (sudo(), "Confirm:"),
        (ssh(&["operator@host"]), "(operator@host) Password:"),
        (ssh(&["host"]), "Enter passphrase for key 'key': "),
        (ssh(&[&host]), &password_prompt),
        (
            ssh(&["operator@host", &long_command]),
            "operator@host's password: ",
        ),
    ];
    for (facts, prompt) in cases {
        assert!(super::judge(&facts, prompt).1.is_none());
    }
}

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
    assert_eq!(judged.asks, "password");
    assert_eq!(judged.requester.account.as_deref(), Some("operator"));
    assert_eq!(judged.command.as_deref(), Some("sudo printf two words"));
    assert!(judged.unknown.is_empty());
    assert!(judged.requester.system);
}

#[test]
fn sudo_prompt_shape_and_system_identity_are_independent() {
    let mut facts = sudo();
    for (prompt, asks) in [
        ("Password:", "password"),
        ("Password: ", "password"),
        ("[sudo] password for root: ", "other"),
        ("Permit this command? ", "other"),
    ] {
        let judged = judge(&facts, prompt);
        assert!(judged.checked);
        assert_eq!(judged.asks, asks, "{prompt}");
        assert_eq!(judged.requester.account.as_deref(), Some("operator"));
    }
    facts.command = None;
    assert_unchecked(&judge(&facts, "Password:"), &["command"]);
    facts.command = sudo().command;
    facts.root_owned = false;
    assert_unchecked(&judge(&facts, "Password:"), &["program"]);
    facts.path = None;
    facts.root_sudo_without_path = true;
    assert!(judge(&facts, "Password:").checked);
    facts.root_sudo_without_path = false;
    assert_unchecked(&judge(&facts, "Password:"), &["program"]);
    facts = sudo();
    facts.helper_user = None;
    assert_unchecked(&judge(&facts, "Password:"), &["account"]);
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

fn assert_unchecked(judged: &RequestFacts, unknown: &[&str]) {
    assert!(!judged.checked, "{judged:?}");
    assert_eq!(judged.unknown, unknown, "{judged:?}");
    assert_eq!(judged.asks, "other");
    assert_eq!(judged.requester.account, None);
    assert_eq!(judged.requester.host, None);
    assert_eq!(judged.requester.key, None);
    assert!(!judged.far);
}

#[test]
fn ssh_requires_the_system_executable_and_its_mark() {
    let prompt = "operator@host's password: ";
    let mut facts = ssh(&["operator@host"]);
    assert_eq!(judge(&facts, prompt).asks, "password");
    facts.ssh_mark = false;
    assert_unchecked(&judge(&facts, prompt), &["mark"]);
    facts.path = Some("/opt/tools/ssh".into());
    facts.ssh_mark = true;
    let copy = judge(&facts, prompt);
    assert_unchecked(&copy, &["program"]);
    assert!(!copy.requester.system);
    assert_eq!(copy.requester.program, "ssh");
    facts.path = Some("/usr/bin/ssh-add".into());
    assert_unchecked(&judge(&facts, prompt), &["program"]);
    facts.path = Some("/usr/bin/ssh".into());
    facts.command = Some(CommandLine::Display("ssh operator@host".into()));
    assert_unchecked(&judge(&facts, prompt), &["options"]);
    facts.command = None;
    assert_unchecked(&judge(&facts, prompt), &["options", "command"]);
    facts.own_helper = false;
    assert_unchecked(&judge(&facts, prompt), &["caller"]);
}

#[test]
fn ssh_argv_zero_is_for_display_and_does_not_choose_the_requester() {
    let prompt = "operator@host's password: ";
    let mut facts = ssh(&["operator@host", "printf", "two words"]);
    let direct = judge(&facts, prompt);
    assert!(direct.checked);
    facts.command = Some(CommandLine::Words(
        ["/opt/tools/ssh", "operator@host", "printf", "two words"]
            .map(str::to_owned)
            .into(),
    ));
    let via_path = judge(&facts, prompt);
    assert_eq!(
        via_path.command.as_deref(),
        Some("/opt/tools/ssh operator@host printf two words")
    );
    assert_eq!(
        via_path,
        RequestFacts {
            command: via_path.command.clone(),
            ..direct
        }
    );
    facts.path = Some("/opt/tools/ssh".into());
    assert_unchecked(&judge(&facts, prompt), &["program"]);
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
        assert_eq!(judged.asks, "password", "{argv:?}");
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
        "SetEnv=SCALAR=literal",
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
            assert_unchecked(&judged, &["options"]);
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
            &["options"],
        );
    }
}

#[test]
fn ssh_rejects_setenv_values_that_expand() {
    for option in ["SetEnv=SCALAR=%h", "SetEnv SCALAR=$HOME"] {
        let judged = judge(&ssh(&["-o", option, "host"]), "operator@host's password: ");
        assert_unchecked(&judged, &["options"]);
    }
    assert!(judge(&ssh(&["-oSendEnv=VAR%", "host"]), "").checked);
}

#[test]
fn ssh_rejects_dynamic_forward_values_that_expand() {
    for args in [
        ["-D/tmp/socket-%r", "host"],
        ["host", "-D/tmp/socket-$USER"],
    ] {
        let judged = judge(&ssh(&args), "operator@host's password: ");
        assert_unchecked(&judged, &["options"]);
    }
    assert!(judge(&ssh(&["-D/tmp/socket", "host"]), "").checked);
}

#[test]
fn an_at_sign_in_the_prompt_host_does_not_change_the_account() {
    let prompt = "deploy@ops@db's password: ";
    for (argv, expected_asks, account) in [
        ("deploy@db", "password", Some("deploy")),
        ("deploy@ops@db", "password", Some("deploy@ops")),
        ("db", "password", None),
        ("dep@db", "other", Some("dep")),
    ] {
        let judged = judge(&ssh(&[argv]), prompt);
        assert!(judged.checked);
        assert_eq!(judged.asks, expected_asks, "{argv}");
        assert_eq!(judged.requester.account.as_deref(), account, "{argv}");
    }
}

#[test]
fn a_key_path_containing_escaped_characters_is_omitted() {
    for path in ["/home/operator/key\nfile", "/home/operator/key\u{202e}file"] {
        let judged = judge(
            &ssh(&["host"]),
            &format!("Enter passphrase for key '{path}': "),
        );
        assert!(judged.checked);
        assert_eq!(judged.asks, "passphrase");
        assert!(judged.requester.key.is_none());
    }
}

#[test]
fn ssh_distinguishes_its_own_prompts_from_far_questions() {
    let facts = ssh(&["operator@host"]);
    for (prompt, asks, key) in [
        ("operator@canonical.host's password: ", "password", None),
        ("another@host's password: ", "other", None),
        ("text before operator@host's password: ", "other", None),
        ("operator@host's password:", "other", None),
        ("operator@host's password: suffix", "other", None),
        ("Enter operator@host's old password: ", "other", None),
        ("Enter operator@host's new password: ", "other", None),
        (
            "Enter passphrase for key '/home/operator/.ssh/id': ",
            "passphrase",
            Some("~/.ssh/id"),
        ),
        (
            "Enter passphrase for key '/home/operator-other/id': ",
            "passphrase",
            Some("/home/operator-other/id"),
        ),
        (
            "Enter passphrase for key 'relative key': ",
            "passphrase",
            None,
        ),
        (
            "The authenticity of host 'host' can't be established.",
            "other",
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
        assert_eq!(remote.asks, "other", "{prompt}");
        assert_eq!(remote.requester.key, None);
        let wire = serde_json::to_value(&remote).unwrap();
        assert_eq!(wire["far"], true);
        assert_eq!(wire["asks"], "other");
        assert!(wire.get("unknown").is_none());
        assert!(wire["requester"].get("key").is_none());
    }
    let prompt = format!("Enter passphrase for key '/{}': ", "é".repeat(49) + "x");
    let judged = judge(&facts, &prompt);
    assert_eq!(judged.asks, "passphrase");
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
    let prompt = "line\n\t\r\u{061c}\u{200f}\u{2029}";
    let judged = judge(&facts, prompt);
    assert_eq!(
        judged.command.as_deref(),
        Some(r"ssh operator@host run\n\t\r\u{1b}\u{85}\u{2028}\u{202e}\u{2069}é")
    );
    assert_eq!(display_prompt(prompt), r"line\n\t\r\u{61c}\u{200f}\u{2029}");
    assert!(!judged.command_cut);
    facts.command = Some(CommandLine::Display(format!("{}\n", "é".repeat(2047))));
    assert!(!judge(&facts, "").command_cut);
    facts.command = Some(CommandLine::Display(format!("{}\né", "x".repeat(4095))));
    let prompt = format!("{}\n!", "é".repeat(398));
    let judged = judge(&facts, &prompt);
    assert_eq!(judged.command.as_deref(), Some("x".repeat(4095).as_str()));
    assert!(judged.command_cut);
    assert_eq!(display_prompt(&prompt), format!("{}\\n", "é".repeat(398)));

    let long_user = "a".repeat(401);
    let destination = format!("{long_user}@host");
    let prompt = format!("{destination}'s password: ");
    let judged = judge(&ssh(&[&destination]), &prompt);
    assert_eq!(judged.asks, "password");
    assert_eq!(display_prompt(&prompt).chars().count(), 400);
}
