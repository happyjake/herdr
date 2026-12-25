use super::*;

fn send_line(fixture: &Fixture, pane: &str, command: &str) {
    let reply = fixture.local("pane.send_text", json!({"pane_id": pane, "text": command}));
    assert_eq!(reply["result"]["type"], "ok");
    let reply = fixture.local(
        "pane.send_keys",
        json!({"pane_id": pane, "keys": ["Enter"]}),
    );
    assert_eq!(reply["result"]["type"], "ok");
}

fn prompt(fixture: &Fixture, pane: &str) -> Value {
    wait_for(Duration::from_secs(2), || {
        fixture.get(pane)["password_requests"]
            .as_array()?
            .iter()
            .find(|request| request["at"] == "prompt")
            .cloned()
    })
}

#[test]
fn hidden_line_in_plain_shell_opens_and_ends() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let mut ws = fixture.ws();

    send_line(&fixture, &pane, "read -rs ignored");
    let request = prompt(&fixture, &pane);
    assert_eq!(request["asks"], "other");
    assert_eq!(request["checked"], false);
    assert_eq!(request["requester"]["program"], "bash");
    assert_eq!(request["prompt"], "");
    assert!(request.get("ends_at").is_none());
    assert!(request.get("keep").is_none());

    fixture.local("pane.send_keys", json!({"pane_id": pane, "keys": ["C-c"]}));
    let record = wait_for(ASK_TIMEOUT, || {
        record_entries(&mut ws)
            .into_iter()
            .find(|entry| entry["id"] == request["id"])
    });
    assert_eq!(record["outcome"], "command_ended");
    assert_eq!(record["at"], "prompt");
    assert!(fixture.get(&pane).get("password_requests").is_none());
}

fn marker(fixture: &Fixture) -> String {
    let mut entropy = [0; 18];
    getrandom::fill(&mut entropy).unwrap();
    let value = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(entropy);
    fs::write(fixture.server().base.join("expected"), format!("{value}\n")).unwrap();
    value
}

fn answer(ws: &mut WsClient, request: &Value, value: &str) -> Value {
    ws.request(&call(
        "answer",
        "password_request.answer",
        json!({"request_id": request["id"], "password": value}),
    ))
}

#[test]
fn prompt_answer_reaches_the_reader_and_enters_retry_without_leaking() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let value = marker(&fixture);
    let mut ws = fixture.ws();
    send_line(
        &fixture,
        &pane,
        concat!(
            "/bin/bash -c 'read -r expected <expected; read -rs received; ",
            "if [ \"$received\" = \"$expected\" ]; then : >received; fi; read -rs ignored'",
        ),
    );
    let request = prompt(&fixture, &pane);
    assert_eq!(answer(&mut ws, &request, &value)["result"]["type"], "ok");
    wait_for(ASK_TIMEOUT, || {
        fixture
            .server()
            .base
            .join("received")
            .exists()
            .then_some(())
    });
    let retry = wait_for(ASK_TIMEOUT, || {
        fixture.get(&pane)["password_requests"]
            .as_array()?
            .iter()
            .find(|other| other["id"] != request["id"])
            .cloned()
    });
    assert_eq!(retry["again"], true);
    assert_eq!(retry["at"], "prompt");
    let records = record_entries(&mut ws);
    let record = records
        .iter()
        .find(|entry| entry["id"] == request["id"])
        .unwrap();
    assert_eq!(record["outcome"], "answered");
    assert_eq!(record["with"], "typed");
    assert!(!record.to_string().contains(&value));
    let screen = fixture.local("pane.read", json!({"pane_id": pane, "source": "visible"}));
    assert_eq!(screen["result"]["type"], "pane_read", "{screen}");
    assert!(!screen.to_string().contains(&value));
    let log = fs::read_to_string(server_log_path(&fixture.server().config_home)).unwrap();
    assert!(!log.contains(&value));
}

#[test]
fn declining_a_hidden_read_waits_for_a_new_read() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let mut ws = fixture.ws();
    send_line(&fixture, &pane, "read -rs ignored; : >first-read");
    let request = prompt(&fixture, &pane);
    let declined = ws.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": request["id"]}),
    ));
    assert_eq!(declined["result"]["type"], "ok");
    thread::sleep(Duration::from_millis(850));
    assert!(fixture.get(&pane).get("password_requests").is_none());
    assert!(!fixture.server().base.join("first-read").exists());
    assert_eq!(record_entries(&mut ws)[0]["outcome"], "declined");
    fixture.local(
        "pane.send_keys",
        json!({"pane_id": pane, "keys": ["Enter"]}),
    );
    wait_for(ASK_TIMEOUT, || {
        fixture
            .server()
            .base
            .join("first-read")
            .exists()
            .then_some(())
    });
    thread::sleep(Duration::from_millis(550));
    send_line(&fixture, &pane, "read -rs ignored");
    let next = prompt(&fixture, &pane);
    assert_ne!(next["id"], request["id"]);
    assert!(next.get("again").is_none());
}

#[test]
fn answer_after_the_foreground_reader_exits_never_reaches_the_next_reader() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let value = marker(&fixture);
    let mut ws = fixture.ws();
    send_line(
        &fixture,
        &pane,
        concat!(
            "/bin/bash -c 'read -rst 2 ignored'; : >reader-ended; ",
            "if read -rt 2 stray; then : >stray-input; fi; : >done",
        ),
    );
    let request = prompt(&fixture, &pane);
    wait_for(ASK_TIMEOUT, || {
        fixture
            .server()
            .base
            .join("reader-ended")
            .exists()
            .then_some(())
    });
    let reply = answer(&mut ws, &request, &value);
    assert_eq!(reply["error"]["code"], "password_request_closed", "{reply}");
    wait_for(ASK_TIMEOUT, || {
        fixture.server().base.join("done").exists().then_some(())
    });
    assert!(!fixture.server().base.join("stray-input").exists());
}

#[test]
fn password_entry_refuses_a_plain_shell_and_the_local_socket() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let value = marker(&fixture);
    let params = json!({"pane_id": pane, "command": "ssh host", "password": value});
    let mut ws = fixture.ws();
    let pong = ws.request(&call("ping", "ping", json!({})));
    assert_eq!(pong["result"]["capabilities"]["password_prompts"], true);
    let reply = ws.request(&call("type", "password_entry.type", params.clone()));
    assert_eq!(reply["error"]["code"], "password_entry_refused");
    let reply = fixture.local("password_entry.type", params);
    assert_eq!(reply["error"]["code"], "unsupported_transport");
}

#[test]
fn password_entry_reaches_an_ssh_terminal_without_opening_a_request() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let value = marker(&fixture);
    let executable = std::env::current_exe().unwrap();
    let stand_in = fixture.server().base.join("ssh");
    if fs::hard_link(&executable, &stand_in).is_err() {
        fs::copy(&executable, &stand_in).unwrap();
    }
    let mut ws = fixture.ws();
    send_line(
        &fixture,
        &pane,
        "./ssh --ignored --exact password_requests::prompts::ssh_terminal_child",
    );
    wait_for(ASK_TIMEOUT, || {
        fixture
            .server()
            .base
            .join("echo-ready")
            .exists()
            .then_some(())
    });
    thread::sleep(Duration::from_millis(600));
    assert!(fixture.get(&pane).get("far_shell").is_none());
    let mut params = json!({"pane_id": pane, "command": "./ssh", "password": value});
    let reply = ws.request(&call("echo", "password_entry.type", params.clone()));
    assert_eq!(reply["error"]["code"], "password_entry_refused");
    fixture.local(
        "pane.send_keys",
        json!({"pane_id": pane, "keys": ["Enter"]}),
    );
    let far = wait_for(ASK_TIMEOUT, || {
        fixture.get(&pane)["far_shell"]["command"]
            .as_str()
            .map(str::to_owned)
    });
    assert!(far.contains("./ssh"));
    assert!(fixture.get(&pane).get("password_requests").is_none());
    // Another command than the one that runs now reaches nothing.
    let reply = ws.request(&call("other", "password_entry.type", params.clone()));
    assert_eq!(reply["error"]["code"], "password_entry_refused", "{reply}");
    params["command"] = json!(far);
    let reply = ws.request(&call("type", "password_entry.type", params.clone()));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    wait_for(ASK_TIMEOUT, || {
        fixture
            .server()
            .base
            .join("received")
            .exists()
            .then_some(())
    });
    wait_for(ASK_TIMEOUT, || {
        fixture.get(&pane).get("far_shell").is_none().then_some(())
    });
    let reply = ws.request(&call("type", "password_entry.type", params));
    assert_eq!(reply["error"]["code"], "password_entry_refused", "{reply}");
    assert!(record_entries(&mut ws).is_empty());
}

#[test]
#[ignore = "run as the foreground process of the SSH entry fixture"]
fn ssh_terminal_child() {
    fs::write("echo-ready", []).unwrap();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    assert!(line.trim_end().is_empty());
    line.clear();

    let mut original = std::mem::MaybeUninit::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) },
        0
    );
    let original = unsafe { original.assume_init() };
    let mut raw = original;
    unsafe { libc::cfmakeraw(&mut raw) };
    assert_eq!(
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) },
        0
    );
    let read = std::io::stdin().read_line(&mut line);
    assert_eq!(
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &original) },
        0
    );
    read.unwrap();
    assert!(line == fs::read_to_string("expected").unwrap());
    fs::write("received", []).unwrap();
}

#[test]
fn a_focused_desktop_pane_delays_its_prompt() {
    let fixture = Fixture::start(&[("SHELL", "/bin/bash")]);
    let pane = fixture.pane();
    let base = &fixture.server().base;
    let client = spawn_herdr_with_launch_mode(
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        &base.join("desk-config"),
        &base.join("desk-runtime"),
        Some(&fixture.server().socket_path),
        None,
        "",
        &[
            ("HOME", base.join("home").to_str().unwrap()),
            ("TERM", "xterm-256color"),
        ],
        LaunchMode::Client,
    );
    let mut keyboard = client._master.take_writer().unwrap();
    send_line(
        &fixture,
        &pane,
        concat!(
            "/bin/bash -c 'printf \"\\033[?1004h\"; : >focus-ready; ",
            "while read -rsn 3 signal; do [ \"$signal\" = \"$(printf \"\\033[I\")\" ] && break; done; ",
            ": >focus-seen; read -rs ignored'",
        ),
    );
    wait_for(ASK_TIMEOUT, || {
        base.join("focus-ready").exists().then_some(())
    });
    wait_for(ASK_TIMEOUT, || {
        keyboard.write_all(b"\x1b[O\x1b[I").unwrap();
        base.join("focus-seen").exists().then_some(())
    });
    let started = Instant::now();
    thread::sleep(Duration::from_secs(2));
    assert!(fixture.get(&pane).get("password_requests").is_none());
    let request = wait_for(Duration::from_secs(10), || {
        fixture.get(&pane)["password_requests"]
            .as_array()?
            .first()
            .cloned()
    });
    assert_eq!(request["at"], "prompt");
    assert!(started.elapsed() >= Duration::from_millis(9750));
}
