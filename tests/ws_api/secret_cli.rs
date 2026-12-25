use super::*;

fn launch(fixture: &Fixture, pane: &str, args: &str) {
    let base = &fixture.server().base;
    for file in ["cli.out", "cli.err", "cli.status"] {
        match fs::remove_file(base.join(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("{error}"),
        }
    }
    send(fixture, pane, &command(args));
}

fn command(args: &str) -> String {
    let executable = env!("CARGO_BIN_EXE_herdr").replace('\'', "'\"'\"'");
    format!(
        "PATH=/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
         '{executable}' secret {args} >cli.out 2>cli.err; printf '%s\\n' \"$?\" >cli.status"
    )
}

fn send(fixture: &Fixture, pane: &str, command: &str) {
    let sent = fixture.local("pane.send_text", json!({"pane_id": pane, "text": command}));
    assert_eq!(sent["result"]["type"], "ok");
    let enter = fixture.local(
        "pane.send_keys",
        json!({"pane_id": pane, "keys": ["Enter"]}),
    );
    assert_eq!(enter["result"]["type"], "ok");
}

fn read(fixture: &Fixture, file: &str) -> String {
    fs::read_to_string(fixture.server().base.join(file)).unwrap_or_default()
}

fn request(fixture: &Fixture, pane: &str, name: &str) -> Value {
    next_request(fixture, pane, name, &Value::Null)
}

fn next_request(fixture: &Fixture, pane: &str, name: &str, previous: &Value) -> Value {
    wait_for(ASK_TIMEOUT, || {
        let pane = fixture.get(pane);
        if let Some(requests) = pane["password_requests"].as_array() {
            assert_eq!(requests.len(), 1);
            if requests[0]["id"] != *previous {
                assert_eq!(requests[0]["secret"]["name"], name);
                return Some(requests[0].clone());
            }
        }
        assert!(
            read(fixture, "cli.status").is_empty(),
            "CLI exited before asking: {}",
            read(fixture, "cli.err")
        );
        None
    })
}

fn answer(ws: &mut WsClient, request: &Value, value: &str) {
    let reply = ws.request(&call(
        "answer",
        "password_request.answer",
        json!({"request_id": request["id"], "password": value}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
}

fn finished(fixture: &Fixture, exit: i32, stdout: &str, stderr: &str) {
    assert_eq!(exit_code(fixture), exit, "{}", read(fixture, "cli.err"));
    assert_eq!(read(fixture, "cli.out"), stdout);
    assert_eq!(read(fixture, "cli.err"), stderr);
}

fn exit_code(fixture: &Fixture) -> i32 {
    wait_for(ASK_TIMEOUT, || {
        read(fixture, "cli.status").trim().parse::<i32>().ok()
    })
}

#[test]
fn runs_with_one_value_and_distinguishes_the_program_exit_code() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    launch(
        &fixture,
        &pane,
        r#"run --key APP_KEY --for 'launch check' -- /bin/sh -c 'printf "%s/%s\n" "$APP_KEY" "$1"; exit 2' sh --help"#,
    );
    let request = request(&fixture, &pane, "APP_KEY");
    assert_eq!(request["asks"], "key");
    assert_eq!(request["secret"]["purpose"], "launch check");
    assert!(request["secret"].get("step").is_none());
    let marker = secret_marker(request["id"].as_str().unwrap());
    answer(&mut fixture.ws(), &request, &marker);
    finished(
        &fixture,
        2,
        "••••/--help\n",
        concat!(
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: APP_KEY was received\n",
        ),
    );
}

#[test]
fn a_program_that_disappears_after_approval_was_not_started() {
    use std::os::unix::fs::PermissionsExt as _;

    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let executable = fixture.server().base.join("program");
    fs::write(&executable, "#!/bin/sh\n: > started\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    launch(&fixture, &pane, "run --key APP_KEY -- ./program");
    let request = request(&fixture, &pane, "APP_KEY");
    fs::remove_file(executable).unwrap();
    let marker = secret_marker(request["id"].as_str().unwrap());
    answer(&mut fixture.ws(), &request, &marker);
    assert_eq!(exit_code(&fixture), 4);
    assert_eq!(read(&fixture, "cli.out"), "");
    assert!(!fixture.server().base.join("started").exists());
    assert!(read(&fixture, "cli.err").starts_with(concat!(
        "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
        "herdr: APP_KEY was received\n",
        "herdr: could not run ./program: ",
    )));
}

const THREE: &str = r#"run --key FIRST --for 'first API' --password SECOND --code THIRD --for 'sign in' -- /bin/sh -c ': > started; printf "%s|%s|%s\n" "$FIRST" "$SECOND" "$THIRD"'"#;

#[test]
fn runs_only_after_all_three_answers_in_argument_order() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    launch(&fixture, &pane, THREE);
    let mut ws = fixture.ws();
    let mut previous = Value::Null;
    for (step, name, kind, purpose) in [
        (1, "FIRST", "key", json!("first API")),
        (2, "SECOND", "password", Value::Null),
        (3, "THIRD", "code", json!("sign in")),
    ] {
        let request = next_request(&fixture, &pane, name, &previous);
        assert_eq!(request["asks"], kind);
        assert_eq!(request["secret"]["step"], step);
        assert_eq!(request["secret"]["steps"], 3);
        assert_eq!(request["secret"]["purpose"], purpose);
        assert!(!fixture.server().base.join("started").exists());
        let marker = secret_marker(request["id"].as_str().unwrap());
        answer(&mut ws, &request, &marker);
        previous = request["id"].clone();
    }
    finished(
        &fixture,
        0,
        "••••|••••|••••\n",
        concat!(
            "herdr: waiting for a person to enter FIRST (1 of 3) (up to 10 minutes)\n",
            "herdr: FIRST was received\n",
            "herdr: waiting for a person to enter SECOND (2 of 3) (up to 10 minutes)\n",
            "herdr: SECOND was received\n",
            "herdr: waiting for a person to enter THIRD (3 of 3) (up to 10 minutes)\n",
            "herdr: THIRD was received\n",
        ),
    );
    assert!(fixture.server().base.join("started").is_file());
}

fn answer_first(fixture: &Fixture, pane: &str, ws: &mut WsClient) -> Value {
    let first = request(fixture, pane, "FIRST");
    answer(ws, &first, &secret_marker(first["id"].as_str().unwrap()));
    next_request(fixture, pane, "SECOND", &first["id"])
}

fn run_stopped(fixture: &Fixture, reason: &str) {
    let expected = format!(
        "{part}herdr: {reason}; /bin/sh was not started\n",
        part = concat!(
            "herdr: waiting for a person to enter FIRST (1 of 3) (up to 10 minutes)\n",
            "herdr: FIRST was received\n",
            "herdr: waiting for a person to enter SECOND (2 of 3) (up to 10 minutes)\n",
        ),
    );
    finished(fixture, 3, "", &expected);
    assert!(!fixture.server().base.join("started").exists());
}

#[test]
fn declining_the_second_value_starts_nothing() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    launch(&fixture, &pane, THREE);
    let mut ws = fixture.ws();
    let second = answer_first(&fixture, &pane, &mut ws);
    let reply = ws.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": second["id"]}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    run_stopped(&fixture, "the person said no");
    assert!(fixture.get(&pane).get("password_requests").is_none());
    assert_eq!(record_entries(&mut ws).len(), 2);
}

#[test]
#[cfg(debug_assertions)]
fn letting_the_second_request_expire_starts_nothing() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_TEST_PASSWORD_REQUEST_SECS", "2")]);
    let pane = fixture.pane();
    launch(&fixture, &pane, THREE);
    let mut ws = fixture.ws();
    answer_first(&fixture, &pane, &mut ws);
    run_stopped(&fixture, "nobody answered");
    let entries = record_entries(&mut ws);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["outcome"], "expired");
}

#[test]
fn closing_the_pane_at_the_second_request_starts_nothing() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let executable = std::env::current_exe().unwrap();
    let executable = executable.to_str().unwrap().replace('\'', "'\"'\"'");
    send(
        &fixture,
        &pane,
        &format!(
            "set +m; '{executable}' --ignored --exact \
             password_requests::secret_cli::detached_cli_child \
             </dev/null >detached.log 2>&1 &"
        ),
    );
    let mut ws = fixture.ws();
    answer_first(&fixture, &pane, &mut ws);
    let closed = fixture.local("pane.close", json!({"pane_id": pane}));
    assert_eq!(closed["result"]["type"], "ok", "{closed}");
    run_stopped(&fixture, "the pane was closed");
    assert_eq!(record_entries(&mut ws).len(), 2);
}

#[test]
#[ignore = "run as a detached child of the test pane"]
fn detached_cli_child() {
    use std::os::unix::process::CommandExt;

    // Closing the terminal must leave the CLI alive to get the server's reply.
    assert!(unsafe { libc::setsid() } >= 0);
    let error = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command(THREE))
        .exec();
    panic!("{error}");
}

fn git(fixture: &Fixture, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .args(args)
        .current_dir(&fixture.server().base)
        .env("HOME", fixture.server().base.join("home"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn saves_a_new_file_and_replaces_only_the_approved_line() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    git(&fixture, &["init", "-q"]);
    let base = &fixture.server().base;
    fs::write(base.join(".gitignore"), ".env\n").unwrap();
    let pane = fixture.pane();
    let file = base.join(".env");
    let mut ws = fixture.ws();
    launch(&fixture, &pane, "save --key APP_KEY --file .env");
    let create = request(&fixture, &pane, "APP_KEY");
    assert_eq!(create["secret"]["save"]["file"], ".env");
    assert_eq!(create["secret"]["save"]["creates"], true);
    assert_eq!(create["secret"]["save"]["replaces"], false);
    assert!(!file.exists());
    let marker = format!("fixture-{}", create["id"].as_str().unwrap());
    answer(&mut ws, &create, &marker);
    finished(
        &fixture,
        0,
        "",
        concat!(
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: saved APP_KEY in .env\n",
        ),
    );
    let expected = format!("APP_KEY={marker}\n");
    assert!(fs::read_to_string(&file).unwrap() == expected);
    assert!(files_contain(base, marker.as_bytes()));
    fs::write(
        &file,
        format!("# settings\nexport {expected}OTHER_SETTING=1\n"),
    )
    .unwrap();

    launch(
        &fixture,
        &pane,
        "save --password APP_KEY --for 'app login' --file .env",
    );
    let replace = request(&fixture, &pane, "APP_KEY");
    assert_eq!(replace["asks"], "password");
    assert_eq!(replace["secret"]["purpose"], "app login");
    assert_eq!(replace["secret"]["save"]["replaces"], true);
    assert_eq!(replace["secret"]["save"]["creates"], false);
    let replacement = format!("fixture-{}", replace["id"].as_str().unwrap());
    answer(&mut ws, &replace, &replacement);
    finished(
        &fixture,
        0,
        "",
        concat!(
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: replaced APP_KEY in .env\n",
        ),
    );
    assert!(
        fs::read_to_string(&file).unwrap()
            == format!("# settings\nexport APP_KEY={replacement}\nOTHER_SETTING=1\n",)
    );
    let scrollback = fixture.local("pane.read", json!({"pane_id": pane, "source": "recent"}));
    assert_eq!(scrollback["result"]["type"], "pane_read");
    let rendered = scrollback["result"]["read"]["text"].as_str().unwrap();
    assert!(!rendered.contains(&marker) && !rendered.contains(&replacement));

    assert_eq!(
        fixture.local("server.stop", json!({}))["result"]["type"],
        "ok"
    );
    wait_for(ASK_TIMEOUT, || {
        (!fixture.server().socket_path.exists()).then_some(())
    });
    assert!(!files_contain(base, marker.as_bytes()));
    assert!(files_contain(base, replacement.as_bytes()));
    fs::remove_file(file).unwrap();
    assert!(!files_contain(base, replacement.as_bytes()));
}

#[test]
fn changing_the_file_uses_fresh_requests_and_stops_after_three() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let file = fixture.server().base.join(".env");
    launch(&fixture, &pane, "save --key APP_KEY --file .env");
    let mut ws = fixture.ws();
    let mut previous = Value::Null;
    let mut last_edit = String::new();
    for attempt in 1..=3 {
        let request = next_request(&fixture, &pane, "APP_KEY", &previous);
        assert_eq!(read(&fixture, ".env"), last_edit);
        assert_eq!(request["secret"]["save"]["creates"], attempt == 1);
        assert_eq!(request["secret"]["save"]["replaces"], attempt != 1);
        last_edit = format!("APP_KEY=edited-{attempt}\n");
        fs::write(&file, &last_edit).unwrap();
        let marker = secret_marker(request["id"].as_str().unwrap());
        answer(&mut ws, &request, &marker);
        previous = request["id"].clone();
    }
    finished(
        &fixture,
        4,
        "",
        concat!(
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: .env changed, so APP_KEY is asked for again\n",
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: .env changed, so APP_KEY is asked for again\n",
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: .env changed again; nothing was saved\n",
        ),
    );
    assert_eq!(read(&fixture, ".env"), "APP_KEY=edited-3\n");
    assert!(fixture.get(&pane).get("password_requests").is_none());
    assert_eq!(record_entries(&mut ws).len(), 3);
}

#[test]
fn an_answer_that_cannot_be_saved_on_one_line_is_explained_without_the_value() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    launch(&fixture, &pane, "save --key APP_KEY --file .env");
    let request = request(&fixture, &pane, "APP_KEY");
    let marker = format!("{}-'-$", secret_marker(request["id"].as_str().unwrap()));
    answer(&mut fixture.ws(), &request, &marker);
    finished(
        &fixture, 4, "",
        concat!(
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: the value cannot be saved on one line that a shell and Node read the same way; nothing was saved\n",
        ),
    );
    assert!(!fixture.server().base.join(".env").exists());
}

#[test]
fn usage_errors_and_preflight_refusals_ask_nobody() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    git(&fixture, &["init", "-q"]);
    let pane = fixture.pane();
    for (args, message, usage) in [
        (
            "run --key APP_KEY --password APP_KEY -- /bin/true",
            "each name can be used only once",
            true,
        ),
        (
            "run --key APP_KEY -- ./missing-command",
            "./missing-command could not be resolved",
            false,
        ),
        (
            "save --key APP_KEY --file .env",
            "git does not ignore this file",
            false,
        ),
        (
            r#"run --key APP_KEY -- /bin/true "$(printf '\377')""#,
            "is not UTF-8",
            true,
        ),
    ] {
        launch(&fixture, &pane, args);
        assert_eq!(exit_code(&fixture), 2);
        let stderr = read(&fixture, "cli.err");
        assert!(stderr.contains(message), "{stderr}");
        assert_eq!(stderr.contains("herdr: usage:"), usage, "{stderr}");
        assert!(!stderr.contains("waiting for a person"), "{stderr}");
        assert_eq!(read(&fixture, "cli.out"), "");
        assert!(fixture.get(&pane).get("password_requests").is_none());
    }
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
fn a_save_refuses_a_non_utf8_resolved_path_before_requesting_a_value() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    std::os::unix::fs::symlink(
        OsStr::from_bytes(b".env.\xff"),
        fixture.server().base.join(".env.link"),
    )
    .unwrap();
    launch(&fixture, &pane, "save --key APP_KEY --file .env.link");
    finished(
        &fixture,
        2,
        "",
        "herdr: cannot save in .env.link: the path is not UTF-8\n",
    );
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
fn an_unplaced_command_is_refused_and_a_missing_socket_cannot_ask() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_herdr"));
    command
        .args([
            "secret", "run", "--key", "APP_KEY", "--", "/bin/sh", "-c", ":",
        ])
        .current_dir(&fixture.server().base)
        .env("HERDR_SOCKET_PATH", &fixture.server().socket_path)
        .env_remove("HERDR_CLIENT_SOCKET_PATH");
    let refused = command.output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
    assert!(refused.stdout.is_empty());
    assert_eq!(
        refused.stderr,
        b"herdr: this command belongs to no pane herdr knows, so nobody was asked\n"
    );
    assert!(record_entries(&mut fixture.ws()).is_empty());

    let missing = command.env_remove("HERDR_SOCKET_PATH").output().unwrap();
    assert_eq!(missing.status.code(), Some(3));
    assert!(missing.stdout.is_empty());
    assert_eq!(
        missing.stderr,
        b"herdr: the herdr server could not be asked; /bin/sh was not started\n"
    );
}

#[test]
fn help_explains_both_forms_and_shell_completion_lists_their_options() {
    let cli = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_herdr"))
            .args(args)
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
            .env_remove("HERDR_CONFIG_PATH")
            .env_remove("HERDR_SESSION")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(cli(&["--help"]).contains("herdr secret <run|save>"));
    for args in [
        &["secret", "--help"][..],
        &["secret", "run", "--help"],
        &["secret", "save", "--help"],
    ] {
        let help = cli(args);
        for text in [
            "herdr secret run (--key|--password|--code)",
            "herdr secret save (--key|--password)",
            "herdr secret run --key",
            "herdr secret save --key",
            "10 minutes per value",
            "1 to 5",
            "never prints the value",
            "128 +",
            "2  ",
            "3  ",
            "4  ",
        ] {
            assert!(help.contains(text), "missing {text:?} for {args:?}: {help}");
        }
    }
    let completion = cli(&["completion", "bash"]);
    assert!(completion.lines().any(|line| line.contains("--key")
        && line.contains("--password")
        && line.contains("--code")
        && line.contains("--for")
        && !line.contains("--file")));
    assert!(completion.lines().any(|line| line.contains("--key")
        && line.contains("--password")
        && line.contains("--for")
        && line.contains("--file")
        && !line.contains("--code")));
    let zsh = cli(&["completion", "zsh"]);
    for flag in ["key", "password", "code", "for"] {
        assert!(
            zsh.contains(&format!("*--{flag}[")),
            "--{flag} should be repeatable"
        );
    }
    assert!(zsh.contains("'--file[Settings file to write]"));
}
