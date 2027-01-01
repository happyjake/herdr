use super::*;

mod sign_in;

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
    let invoke = invocation(&format!("secret {args}"));
    format!("{invoke} >cli.out 2>cli.err; printf '%s\\n' \"$?\" >cli.status")
}

fn invocation(args: &str) -> String {
    let executable = env!("CARGO_BIN_EXE_herdr").replace('\'', "'\"'\"'");
    format!(
        "PATH=/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
         '{executable}' {args}"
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

fn make_linked_worktree(base: &Path) {
    let git = base.join("main/.git");
    let metadata = git.join("worktrees/linked");
    fs::create_dir_all(&metadata).unwrap();
    fs::create_dir_all(base.join("linked/sub")).unwrap();
    fs::write(
        base.join("linked/.git"),
        format!("gitdir: {}\n", metadata.display()),
    )
    .unwrap();
    fs::write(metadata.join("commondir"), "../..\n").unwrap();
    fs::write(
        metadata.join("gitdir"),
        format!("{}\n", base.join("linked/.git").display()),
    )
    .unwrap();
}

#[test]
fn secret_keep_matches_name_and_project_across_commands_and_worktrees() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let base = &fixture.server().base;
    make_linked_worktree(base);
    fs::create_dir_all(base.join("other")).unwrap();
    let keep = |directory: &str, name: &str, args: &str| {
        launch_in(
            &fixture,
            &pane,
            directory,
            &format!("run --key {name} {args}"),
        );
        let request = request(&fixture, &pane, name);
        answer(
            &mut fixture.ws(),
            &request,
            &format!("fixture-{}", std::process::id()),
        );
        assert_eq!(exit_code(&fixture), 0);
        request
    };
    let first = keep("main", "APP_KEY", "-- /usr/bin/true");
    let id = first["keep"]["id"]
        .as_str()
        .expect("eligible key has a keep id");
    let token = id.strip_prefix("k1_").unwrap();
    assert_eq!(token.len(), 43);
    assert_eq!(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token)
            .unwrap()
            .len(),
        32
    );
    assert_eq!(first["keep"]["grace"], true);
    let linked = keep(
        "linked/sub",
        "APP_KEY",
        "--for 'a new purpose' -- /bin/echo ok",
    );
    assert_eq!(linked["keep"], first["keep"]);
    assert_eq!(
        linked["secret"]["run"]["project"],
        first["secret"]["run"]["project"]
    );
    assert_eq!(
        first["secret"]["run"]["project"],
        base.join("main").canonicalize().unwrap().to_str().unwrap()
    );
    assert_ne!(
        keep("main", "SECOND_KEY", "-- /usr/bin/true")["keep"],
        first["keep"]
    );
    assert_ne!(
        keep("other", "APP_KEY", "-- /usr/bin/true")["keep"],
        first["keep"]
    );
}

#[test]
fn a_symlink_copy_of_a_linked_worktree_has_its_own_keep_identity() {
    use std::os::unix::fs::symlink;

    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let base = &fixture.server().base;
    make_linked_worktree(base);
    fs::create_dir_all(base.join("copy/sub")).unwrap();
    fs::write(base.join("linked/sub/config"), "fixture").unwrap();
    symlink("../../linked/sub/config", base.join("copy/sub/config")).unwrap();
    symlink("../linked/.git", base.join("copy/.git")).unwrap();

    let args = "run --key APP_KEY -- /usr/bin/true";
    launch_in(&fixture, &pane, "linked/sub", args);
    let original = request(&fixture, &pane, "APP_KEY");
    assert_eq!(original["keep"]["grace"], true);
    answer_with_grace(&fixture, &pane, &original);
    launch_in(&fixture, &pane, "linked/sub", args);
    assert_eq!(exit_code(&fixture), 0);
    assert!(fixture.get(&pane).get("password_requests").is_none());

    launch_in(&fixture, &pane, "copy/sub", args);
    let copied = wait_for(ASK_TIMEOUT, || {
        assert!(
            read(&fixture, "cli.status").is_empty(),
            "the copy was answered without approval"
        );
        fixture.get(&pane)["password_requests"].get(0).cloned()
    });
    assert_eq!(copied["keep"]["grace"], true);
    assert_ne!(copied["keep"]["id"], original["keep"]["id"]);
    assert_eq!(
        copied["secret"]["run"]["project"],
        base.join("copy").canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(
        fixture.ws().request(&call(
            "decline",
            "password_request.decline",
            json!({"request_id": copied["id"]}),
        ))["result"]["type"],
        "ok"
    );
    assert_eq!(exit_code(&fixture), 3);
}

fn launch_in(fixture: &Fixture, pane: &str, directory: &str, args: &str) {
    let base = &fixture.server().base;
    for file in ["cli.out", "cli.err", "cli.status"] {
        let _ = fs::remove_file(base.join(file));
    }
    let invoke = invocation(&format!("secret {args}"));
    send(
        fixture,
        pane,
        &format!(
            "(cd '{directory}' && {invoke}) >cli.out 2>cli.err; printf '%s\n' \"$?\" >cli.status"
        ),
    );
}

#[test]
fn a_grace_answers_only_the_same_terminal_and_requester() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let other = fixture.pane();
    let mut ws = fixture.ws();
    launch(&fixture, &pane, "run --key APP_KEY -- /usr/bin/true");
    let first = request(&fixture, &pane, "APP_KEY");
    let marker = secret_marker(first["id"].as_str().unwrap());
    let reply = ws.request(&call(
        "answer",
        "password_request.answer",
        json!({"request_id": first["id"], "password": marker, "with": "kept", "grace": true}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    assert_eq!(exit_code(&fixture), 0);
    let after = fixture.get(&pane);
    let grace = after["password_graces"]
        .get(0)
        .expect("the answer opened a grace");
    assert_eq!(grace["asks"], "key");
    assert_eq!(grace["requester"], first["requester"]);
    assert_eq!(
        grace["secret"],
        json!({"name": "APP_KEY", "project": first["secret"]["run"]["project"]})
    );
    assert_eq!(
        grace["ends_at"].as_u64().unwrap() - grace["opened_at"].as_u64().unwrap(),
        600
    );
    assert_eq!(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(grace["id"].as_str().unwrap().strip_prefix("pg_").unwrap())
            .unwrap()
            .len(),
        12
    );
    assert_eq!(record_entries(&mut ws)[0]["opened_grace"], true);

    let mut subscriber = fixture.ws();
    assert_eq!(
        subscriber.request(&call(
            "sub",
            "events.subscribe",
            json!({"live_only": true, "subscriptions": [
                {"type": "pane.updated"},
                {"type": "pane.agent_status_changed", "pane_id": pane},
            ]}),
        ))["result"]["type"],
        "subscription_started",
    );
    launch(
        &fixture,
        &pane,
        r#"run --key APP_KEY --for 'another task' -- /bin/sh -c 'printf %s "$APP_KEY"'"#,
    );
    wait_for(ASK_TIMEOUT, || {
        assert!(fixture.get(&pane).get("password_requests").is_none());
        read(&fixture, "cli.status").trim().parse::<i32>().ok()
    });
    assert_eq!(exit_code(&fixture), 0);
    assert_eq!(read(&fixture, "cli.out"), "••••");
    assert_eq!(
        fixture.get(&pane)["password_graces"],
        after["password_graces"]
    );
    assert!(subscriber
        .try_read_json(Duration::from_millis(300))
        .is_none());

    let entries = record_entries(&mut ws);
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0]["id"], first["id"]);
    assert_eq!(entries[0]["with"], "grace");
    assert_eq!(entries[0]["grace_of"], first["id"]);
    assert!(entries[0].get("by").is_none() && entries[0].get("keep").is_none());
    assert_eq!(entries[1]["with"], "kept");

    for (target, name, args) in [
        (
            other.as_str(),
            "APP_KEY",
            "run --key APP_KEY -- /usr/bin/true",
        ),
        (
            pane.as_str(),
            "OTHER_KEY",
            "run --key OTHER_KEY -- /usr/bin/true",
        ),
        (pane.as_str(), "APP_KEY", "save --key APP_KEY --file .env"),
    ] {
        launch(&fixture, target, args);
        let open = request(&fixture, target, name);
        if args.starts_with("save") {
            assert_eq!(open["keep"]["id"], first["keep"]["id"]);
            assert_eq!(open["keep"]["grace"], false);
            assert_eq!(
                ws.request(&call(
                    "deny-grace",
                    "password_request.answer",
                    json!({"request_id": open["id"], "password": marker, "grace": true}),
                ))["error"]["code"],
                "invalid_params"
            );
            assert_eq!(
                fixture.get(target)["password_requests"][0]["id"],
                open["id"]
            );
        }
        assert_eq!(
            ws.request(&call(
                "decline",
                "password_request.decline",
                json!({"request_id": open["id"]}),
            ))["result"]["type"],
            "ok",
        );
        assert_eq!(exit_code(&fixture), 3);
    }
}

fn open_grace(fixture: &Fixture, pane: &str, name: &str) -> (Value, String) {
    launch(fixture, pane, &format!("run --key {name} -- /usr/bin/true"));
    let open = request(fixture, pane, name);
    answer_with_grace(fixture, pane, &open)
}

fn answer_with_grace(fixture: &Fixture, pane: &str, open: &Value) -> (Value, String) {
    let marker = secret_marker(open["id"].as_str().unwrap());
    let reply = fixture.ws().request(&call(
        "answer",
        "password_request.answer",
        json!({"request_id": open["id"], "password": marker, "grace": true}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    assert_eq!(exit_code(fixture), 0);
    let pane = fixture.get(pane);
    let grace = pane["password_graces"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(grace["secret"]["name"], open["secret"]["name"]);
    (grace, marker)
}

struct StopReplacement<'a>(&'a Path);

impl Drop for StopReplacement<'_> {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(self.0) {
            let _ = writeln!(stream, "{}", call("stop", "server.stop", json!({})));
        }
    }
}

#[test]
fn managing_and_limited_connections_end_graces_and_publish_the_pane() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let mut managing = fixture.ws();
    let caps = managing.request(&call("ping", "ping", json!({})));
    assert_eq!(caps["result"]["capabilities"]["password_keep"], true);
    let (_, token) = minted_credential(&managing.request(&mint_request("mint", "limited")));
    let mut limited = WsClient::connect(fixture.server().ws_addr, &token);

    let (one, _) = open_grace(&fixture, &pane, "FIRST_KEY");
    let (two, _) = open_grace(&fixture, &pane, "SECOND_KEY");
    let before = fixture.get(&pane);
    assert_eq!(before["password_graces"], json!([one, two]));
    let snapshot = fixture.local("session.snapshot", json!({}));
    let snapshot_pane = snapshot["result"]["snapshot"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pane_id"] == pane)
        .unwrap();
    assert_eq!(snapshot_pane["password_graces"], before["password_graces"]);

    let mut subscriber = fixture.ws();
    assert_eq!(
        subscriber.request(&call(
            "sub",
            "events.subscribe",
            json!({"live_only": true, "subscriptions": [
                {"type": "pane.updated"},
                {"type": "pane.agent_status_changed", "pane_id": pane},
            ]}),
        ))["result"]["type"],
        "subscription_started",
    );
    let params = json!({"grace_id": one["id"]});
    assert_eq!(
        fixture.local("password_grace.end", params.clone())["error"]["code"],
        "unsupported_transport"
    );
    assert_eq!(
        fixture.get(&pane)["password_graces"],
        before["password_graces"]
    );
    for (client, params, expected) in [
        (&mut limited, params, json!([two])),
        (&mut managing, json!({"grace_id": two["id"]}), Value::Null),
    ] {
        let end = call("end", "password_grace.end", params);
        assert_eq!(client.request(&end)["result"]["type"], "ok");
        assert_eq!(
            client.request(&end)["error"]["code"],
            "password_grace_closed"
        );
        let event = subscriber.read_json(ASK_TIMEOUT);
        assert_eq!(event["event"], "pane_updated");
        assert_eq!(event["data"]["pane"]["pane_id"], pane);
        assert_eq!(event["data"]["pane"]["password_graces"], expected);
        assert_eq!(fixture.get(&pane)["password_graces"], expected);
        for field in [
            "agent_status",
            "agent_status_changed_at",
            "completion_seq",
            "state_labels",
        ] {
            assert_eq!(event["data"]["pane"][field], before[field]);
        }
    }
    assert!(subscriber
        .try_read_json(Duration::from_millis(300))
        .is_none());
}

#[test]
fn replacing_the_shell_and_closing_the_pane_end_its_graces() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let initial = fixture.pane();
    let tab = fixture.get(&initial)["tab_id"].clone();
    let applied = fixture.local(
        "layout.apply",
        json!({"tab_id": tab, "root": {
            "type": "pane", "cwd": fixture.server().base, "command": ["/bin/sh"]
        }}),
    );
    let pane = applied["result"]["layout"]["root"]["pane_id"]
        .as_str()
        .unwrap();
    // A restored launch pane respawns its regular shell when the launched
    // command exits.
    let socket = &fixture.server().socket_path;
    let _stop = StopReplacement(socket);
    let mut handoff = JsonLineReader::connect(socket);
    handoff.send_line(&call("handoff", "server.live_handoff", json!({})));
    let reply = handoff.read_json_line(Duration::from_secs(15));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    wait_for_socket(socket, ASK_TIMEOUT);
    wait_for_ws_listener(fixture.server().ws_addr, ASK_TIMEOUT);

    let (first, _) = open_grace(&fixture, pane, "APP_KEY");
    let terminal = fixture.get(pane)["terminal_id"].clone();
    let mut subscriber = fixture.ws();
    assert_eq!(
        subscriber.request(&call(
            "sub",
            "events.subscribe",
            json!({"live_only": true, "subscriptions": [{"type": "pane.updated"}]}),
        ))["result"]["type"],
        "subscription_started",
    );
    send(&fixture, pane, "exit");
    let update = wait_for_event_matching(
        &mut |timeout| subscriber.read_json(timeout),
        "pane_updated",
        ASK_TIMEOUT,
        |event| event["data"]["pane"]["pane_id"] == pane,
    );
    assert!(update["data"]["pane"].get("password_graces").is_none());
    assert_eq!(fixture.get(pane)["terminal_id"], terminal);
    let mut ws = fixture.ws();
    let end = |grace: &Value| {
        call(
            "end",
            "password_grace.end",
            json!({"grace_id": grace["id"]}),
        )
    };
    assert_eq!(
        ws.request(&end(&first))["error"]["code"],
        "password_grace_closed"
    );

    let (second, _) = open_grace(&fixture, pane, "APP_KEY");
    assert_eq!(
        fixture.local("pane.close", json!({"pane_id": pane}))["result"]["type"],
        "ok"
    );
    assert_eq!(
        ws.request(&end(&second))["error"]["code"],
        "password_grace_closed"
    );
}

#[test]
fn a_grace_survives_a_move_but_is_absent_from_hooks_persistence_and_handoff() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_LOG", "trace")]);
    let pane = fixture.pane();
    let plugin = fixture.server().base.join("plugin");
    fs::create_dir(&plugin).unwrap();
    let hooks = plugin.join("hooks.jsonl");
    let hook = format!(
        r#"printf '%s\n' "$HERDR_PLUGIN_EVENT_JSON" >> '{}'"#,
        hooks.display()
    );
    fs::write(
        plugin.join("herdr-plugin.toml"),
        format!(
            r#"id = "test.grace-events"
name = "Move hook fixture"
version = "0.1.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos"]

[[events]]
on = "pane.moved"
command = ["/bin/sh", "-c", {}]
"#,
            json!(hook)
        ),
    )
    .unwrap();
    let linked = fixture.local("plugin.link", json!({"path": plugin, "enabled": true}));
    assert_eq!(linked["result"]["type"], "plugin_linked", "{linked}");

    launch(&fixture, &pane, "run --key APP_KEY -- /usr/bin/true");
    let open = request(&fixture, &pane, "APP_KEY");
    let mut subscriber = fixture.ws();
    assert_eq!(
        subscriber.request(&call(
            "sub",
            "events.subscribe",
            json!({"live_only": true, "subscriptions": [
                {"type": "pane.updated"},
                {"type": "pane.agent_status_changed", "pane_id": pane}
            ]}),
        ))["result"]["type"],
        "subscription_started",
    );
    let (grace, marker) = answer_with_grace(&fixture, &pane, &open);
    let prefix = marker.split("-é").next().unwrap();
    let mut read_event = |timeout| {
        let event = subscriber.read_json(timeout);
        assert!(!event.to_string().contains(prefix));
        event
    };
    let opening = wait_for_event_matching(&mut read_event, "pane_updated", ASK_TIMEOUT, |event| {
        let updated = &event["data"]["pane"];
        updated["pane_id"] == pane && updated["password_graces"][0]["id"] == grace["id"]
    });
    assert!(opening["data"]["pane"].get("password_requests").is_none());
    wait_for_event_matching(
        &mut read_event,
        "pane.agent_status_changed",
        ASK_TIMEOUT,
        |event| {
            event["data"]["pane_id"] == pane && event["data"].get("password_requests").is_none()
        },
    );
    let snapshot = fixture
        .ws()
        .request(&call("snapshot", "session.snapshot", json!({})));
    assert!(!snapshot.to_string().contains(prefix));
    let snapshot_pane = snapshot["result"]["snapshot"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pane_id"] == pane)
        .unwrap();
    assert_eq!(snapshot_pane["password_graces"], json!([grace]));
    let moved = fixture.local(
        "pane.move",
        json!({"pane_id": pane, "destination": {"type": "new_workspace"}}),
    );
    let moved = &moved["result"]["move_result"]["pane"];
    let pane = moved["pane_id"].as_str().unwrap();
    assert_eq!(moved["password_graces"], json!([grace]));
    let hook = wait_for(ASK_TIMEOUT, || {
        fs::read_to_string(&hooks)
            .ok()
            .filter(|text| !text.is_empty())
    });
    assert!(hook.contains(pane));
    assert!(!hook.contains("password_graces") && !hook.contains(prefix));
    let label = "persisted while a grace is active";
    let renamed = fixture.local("pane.rename", json!({"pane_id": pane, "label": label}));
    assert_eq!(renamed["result"]["pane"]["label"], label);
    let session = fixture.data_dir.join("session.json");
    let saved = wait_for(Duration::from_secs(12), || {
        fs::read_to_string(&session)
            .ok()
            .filter(|text| text.contains(label))
    });
    assert!(!saved.contains("password_graces") && !saved.contains(prefix));
    assert!(!files_contain(&fixture.server().base, prefix.as_bytes()));

    let manifest = capture_handoff_manifest(&fixture);
    assert!(manifest.contains(label));
    assert!(!manifest.contains("password_graces") && !manifest.contains(prefix));
    let (_, live_marker) = open_grace(&fixture, pane, "APP_KEY");
    let live_prefix = live_marker.split("-é").next().unwrap();

    let socket = &fixture.server().socket_path;
    let _stop = StopReplacement(socket);
    let mut handoff = JsonLineReader::connect(socket);
    handoff.send_line(&call("handoff", "server.live_handoff", json!({})));
    let reply = handoff.read_json_line(Duration::from_secs(15));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    wait_for_socket(socket, ASK_TIMEOUT);
    let imported = fixture.get(pane);
    assert_eq!(imported["pane_id"], pane);
    assert!(imported.get("password_graces").is_none());
    assert!(!files_contain(&fixture.server().base, prefix.as_bytes()));
    assert!(!files_contain(
        &fixture.server().base,
        live_prefix.as_bytes()
    ));
    // The same scan sees the marker once we deliberately record it as a
    // correlation ID in this isolated server's trace log.
    let log = server_log_path(&fixture.server().config_home);
    let ping = unix_request(socket, &call(prefix, "ping", json!({})));
    assert_eq!(ping["result"]["type"], "pong");
    assert!(wait_for_log_contains(&log, prefix, ASK_TIMEOUT));
    assert!(files_contain(&fixture.server().base, prefix.as_bytes()));
    assert_eq!(
        fixture.local("server.stop", json!({}))["result"]["type"],
        "ok"
    );
    wait_for(ASK_TIMEOUT, || (!socket.exists()).then_some(()));
}

fn capture_handoff_manifest(fixture: &Fixture) -> String {
    let base = &fixture.server().base;
    let manifest = base.join("captured-manifest");
    let script = base.join("capture-import");
    let exe = std::env::current_exe().unwrap();
    let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nFIXTURE_MANIFEST={} FIXTURE_HANDOFF=\"$3\" FIXTURE_TOKEN=\"$4\" \
             exec {} --ignored --exact password_requests::secret_cli::capture_manifest_child\n",
            quote(&manifest),
            quote(&exe),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let reply = fixture.local("server.live_handoff", json!({"import_exe": script}));
    assert_eq!(reply["error"]["code"], "handoff_failed", "{reply}");
    fs::read_to_string(manifest).unwrap()
}

#[test]
#[ignore = "run as a manifest reader on an isolated handoff socket"]
fn capture_manifest_child() {
    let path = PathBuf::from(std::env::var_os("FIXTURE_HANDOFF").unwrap());
    let mut reader = JsonLineReader::connect(&path);
    reader.send_line(&std::env::var("FIXTURE_TOKEN").unwrap());
    let line = reader.read_raw_line(ASK_TIMEOUT);
    fs::write(std::env::var_os("FIXTURE_MANIFEST").unwrap(), line).unwrap();
    reader.send_line("fixture capture complete");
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

fn refuses_launch_prefix(prefix: &str) {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let invoke = invocation(&format!(
        "{prefix} secret run --key K -- /usr/bin/true --version"
    ));
    send(
        &fixture,
        &pane,
        &format!("{invoke} >cli.out 2>cli.err; printf '%s\\n' \"$?\" >cli.status"),
    );
    let status = wait_for(ASK_TIMEOUT, || {
        assert!(
            fixture.get(&pane).get("password_requests").is_none(),
            "{prefix} opened a password request"
        );
        read(&fixture, "cli.status").trim().parse::<i32>().ok()
    });
    assert_eq!(status, 2, "{prefix}: {}", read(&fixture, "cli.err"));
    let stderr = read(&fixture, "cli.err");
    assert!(
        stderr.contains("secret must be herdr's first argument"),
        "{stderr}"
    );
    assert!(stderr.contains("herdr: usage:"), "{stderr}");
    assert!(read(&fixture, "cli.out").is_empty());
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
fn remote_prefix_cannot_ask_in_the_local_pane() {
    refuses_launch_prefix("--remote=example");
}

#[test]
fn session_prefix_cannot_use_the_inherited_socket() {
    refuses_launch_prefix("--session=other");
}

#[test]
fn handoff_prefix_cannot_become_a_program_argument() {
    refuses_launch_prefix("--handoff");
}

#[test]
fn runs_with_one_value_and_distinguishes_the_program_exit_code() {
    let _lock = test_lock();
    let mut fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let invoke = invocation(
        r#"secret run --key APP_KEY --for 'launch check' -- /bin/sh -c 'printf "%s/%s\n" "$APP_KEY" "$1"; exit 2' sh --help"#,
    );
    send(
        &fixture,
        &pane,
        &format!(
            "{{ {invoke} 2>cli.err; printf '%s\\n' \"$?\" >cli.exit; }} | /usr/bin/tee cli.out; \
             /bin/mv cli.exit cli.status"
        ),
    );
    let request = request(&fixture, &pane, "APP_KEY");
    assert_eq!(request["asks"], "key");
    assert_eq!(request["secret"]["purpose"], "launch check");
    assert!(request["secret"].get("step").is_none());
    let marker = format!("run-answer-{}", request["id"].as_str().unwrap());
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
    let rendered = wait_for(ASK_TIMEOUT, || {
        let read = fixture.local("pane.read", json!({"pane_id": pane, "source": "recent"}));
        assert_eq!(read["result"]["type"], "pane_read");
        let text = read["result"]["read"]["text"].as_str().unwrap();
        text.lines()
            .any(|line| line.trim() == "••••/--help")
            .then(|| text.to_owned())
    });
    stop(&mut fixture);
    assert_eq!(
        (
            rendered.contains(&marker),
            files_contain(&fixture.server().base, marker.as_bytes())
        ),
        (false, false),
        "marker found in pane or isolated files"
    );
}

#[test]
fn one_answer_reaches_the_program_under_every_name() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    // The program must not see the inherited value of an --also name.
    let run = command(
        r#"run --password APP_PASSWORD --also OTHER_NAME --also PGPASSWORD -- /bin/sh -c '[ "$OTHER_NAME" = "$APP_PASSWORD" ] && [ "$PGPASSWORD" = "$APP_PASSWORD" ] && echo matched && echo "$OTHER_NAME"'"#,
    );
    send(&fixture, &pane, &format!("PGPASSWORD=previous {run}"));
    let request = request(&fixture, &pane, "APP_PASSWORD");
    assert_eq!(request["asks"], "password");
    assert!(request["secret"].get("step").is_none());
    let marker = secret_marker(request["id"].as_str().unwrap());
    answer(&mut fixture.ws(), &request, &marker);
    finished(
        &fixture,
        0,
        "matched\n••••\n",
        concat!(
            "herdr: waiting for a person to enter APP_PASSWORD (up to 10 minutes)\n",
            "herdr: APP_PASSWORD was received\n",
        ),
    );
}

fn stop(fixture: &mut Fixture) {
    assert_eq!(
        fixture.local("server.stop", json!({}))["result"]["type"],
        "ok"
    );
    let server = fixture.server.as_mut().unwrap();
    let status = wait_for(ASK_TIMEOUT, || server.child.child.try_wait().unwrap());
    assert!(status.success());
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

const THREE: &str = r#"run --key FIRST --for 'first API' --password SECOND --code THIRD --for 'sign in' -- /bin/sh -c ': > started; case "$FIRST:$SECOND:$THIRD" in first-*:second-*:third-*) printf "matched\n";; *) printf "mismatch\n";; esac'"#;

#[test]
fn runs_only_after_all_three_answers_in_argument_order() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    launch(&fixture, &pane, THREE);
    let mut ws = fixture.ws();
    let mut previous = Value::Null;
    for (step, name, kind, purpose, prefix) in [
        (1, "FIRST", "key", json!("first API"), "first"),
        (2, "SECOND", "password", Value::Null, "second"),
        (3, "THIRD", "code", json!("sign in"), "third"),
    ] {
        let request = next_request(&fixture, &pane, name, &previous);
        assert_eq!(request["asks"], kind);
        assert_eq!(request.get("keep").is_some(), kind != "code");
        assert_eq!(request["secret"]["step"], step);
        assert_eq!(request["secret"]["steps"], 3);
        assert_eq!(request["secret"]["purpose"], purpose);
        assert!(!fixture.server().base.join("started").exists());
        let marker = format!(
            "{prefix}-{}",
            secret_marker(request["id"].as_str().unwrap())
        );
        answer(&mut ws, &request, &marker);
        previous = request["id"].clone();
    }
    finished(
        &fixture,
        0,
        "matched\n",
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
    launch_detached(&fixture, &pane, THREE);
    let mut ws = fixture.ws();
    answer_first(&fixture, &pane, &mut ws);
    let closed = fixture.local("pane.close", json!({"pane_id": pane}));
    assert_eq!(closed["result"]["type"], "ok", "{closed}");
    run_stopped(&fixture, "the pane was closed");
    assert_eq!(record_entries(&mut ws).len(), 2);
}

fn launch_detached(fixture: &Fixture, pane: &str, args: &str) {
    let executable = std::env::current_exe().unwrap();
    let executable = executable.to_str().unwrap().replace('\'', "'\"'\"'");
    let args = args.replace('\'', "'\"'\"'");
    send(
        fixture,
        pane,
        &format!(
            "set +m; SECRET_TEST_ARGS='{args}' '{executable}' --ignored --exact \
             password_requests::secret_cli::detached_cli_child \
             </dev/null >detached.log 2>&1 &"
        ),
    );
    wait_for(ASK_TIMEOUT, || {
        read(fixture, "detached.pid").ends_with('\n').then_some(())
    });
    fs::write(fixture.server().base.join("detached.start"), b"").unwrap();
}

#[test]
#[ignore = "run as a detached child of the test pane"]
fn detached_cli_child() {
    use std::os::unix::process::CommandExt;

    // Closing the terminal must leave the CLI alive to get the server's reply.
    assert!(unsafe { libc::setsid() } >= 0);
    fs::write("detached.pid", format!("{}\n", std::process::id())).unwrap();
    // Wait for the test to see the session leader before starting the CLI.
    wait_for(ASK_TIMEOUT + ASK_TIMEOUT, || {
        Path::new("detached.start").exists().then_some(())
    });
    let args = std::env::var("SECRET_TEST_ARGS").unwrap();
    let error = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command(&args))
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
fn a_passing_preflight_runs_before_the_request_without_input_or_the_value() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    // cat ends only if its input is at the end. The command also records
    // whether a requested variable is set, without depending on its value.
    launch(
        &fixture,
        &pane,
        r#"run --key APP_KEY --also OTHER_KEY --preflight 'test "$0" = /bin/sh || exit 9; cat >input; echo "${APP_KEY-unset}/${OTHER_KEY-unset}" >seen; echo checked; echo detail >&2' -- /bin/sh -c 'test -n "$APP_KEY" && echo started'"#,
    );
    let request = request(&fixture, &pane, "APP_KEY");
    let base = &fixture.server().base;
    // The request is still open, so these were written before any answer.
    assert_eq!(fs::read(base.join("input")).unwrap(), b"");
    assert_eq!(read(&fixture, "seen"), "unset/unset\n");
    assert_eq!(read(&fixture, "cli.out"), "checked\n");
    let marker = secret_marker(request["id"].as_str().unwrap());
    answer(&mut fixture.ws(), &request, &marker);
    finished(
        &fixture,
        0,
        "checked\nstarted\n",
        concat!(
            "detail\n",
            "herdr: waiting for a person to enter APP_KEY (up to 10 minutes)\n",
            "herdr: APP_KEY was received\n",
        ),
    );
    assert_eq!(read(&fixture, "seen"), "unset/unset\n");
}

#[test]
fn a_preflight_runs_once_for_several_requested_values() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    launch(
        &fixture,
        &pane,
        "run --key FIRST --key SECOND --preflight 'echo ran >>runs' -- /usr/bin/true",
    );
    let mut ws = fixture.ws();
    let second = answer_first(&fixture, &pane, &mut ws);
    assert_eq!(read(&fixture, "runs"), "ran\n");
    answer(
        &mut ws,
        &second,
        &secret_marker(second["id"].as_str().unwrap()),
    );
    assert_eq!(exit_code(&fixture), 0);
    assert_eq!(read(&fixture, "runs"), "ran\n");
}

#[test]
fn a_failing_preflight_asks_nobody_and_starts_nothing() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    for (command, status) in [
        ("echo checked; echo detail >&2; exit 7", "exit status: 7"),
        (
            "echo checked; echo detail >&2; kill -KILL $$",
            "signal: 9 (SIGKILL)",
        ),
    ] {
        launch(
            &fixture,
            &pane,
            &format!("run --key APP_KEY --preflight '{command}' -- /bin/sh -c ': >started'"),
        );
        finished(
            &fixture,
            2,
            "checked\n",
            &format!(
                "detail\nherdr: the preflight command failed ({status}), so nobody was asked\n"
            ),
        );
        assert!(fixture.get(&pane).get("password_requests").is_none());
    }
    assert!(!fixture.server().base.join("started").exists());
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
fn refused_preflight_options_and_programs_run_no_command_and_ask_nobody() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    for (args, message) in [
        (
            "run --key APP_KEY --preflight '' -- /usr/bin/true",
            "give a command after --preflight",
        ),
        (
            "run --key APP_KEY --preflight '  ' -- /usr/bin/true",
            "give a command after --preflight",
        ),
        (
            "run --key APP_KEY --preflight ': >ran' --preflight ': >ran' -- /usr/bin/true",
            "give --preflight only once",
        ),
        (
            "save --key APP_KEY --preflight ': >ran' --file .env",
            "--preflight can only be used with run",
        ),
        (
            "sign-in --preflight ': >ran' -- /usr/bin/true",
            "--preflight can only be used with run",
        ),
        ("ask --preflight ': >ran'", "choose run, save or sign-in"),
        (
            "run --key APP_KEY --preflight ': >ran' -- ./missing-command",
            "./missing-command could not be resolved",
        ),
    ] {
        launch(&fixture, &pane, args);
        assert_eq!(exit_code(&fixture), 2, "{args}");
        let stderr = read(&fixture, "cli.err");
        assert!(stderr.contains(message), "{args}: {stderr}");
        assert_eq!(read(&fixture, "cli.out"), "");
        assert!(fixture.get(&pane).get("password_requests").is_none());
        assert!(!fixture.server().base.join("ran").exists(), "{args}");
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

fn cli(args: &[&str]) -> String {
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
}

#[test]
fn help_explains_exit_three_after_partial_answers() {
    let help = cli(&["secret", "run", "--help"]);
    for text in [
        "3  Not every value was given, or the server could not be asked.",
        "Values already given are dropped. The program did not start",
    ] {
        assert!(help.contains(text), "help needs to say {text:?}");
    }
}

#[test]
fn run_help_lists_the_program_as_required() {
    let help = cli(&["secret", "run", "--help"]);
    let (_, arguments) = help.split_once("\nArguments:\n").unwrap();
    assert_eq!(arguments.lines().next().unwrap().trim(), "<PROGRAM>...");
}

#[test]
fn secret_help_explains_each_form_and_shell_completion_lists_its_options() {
    assert!(cli(&["--help"]).contains("herdr secret <run|save|sign-in>"));
    assert!(cli(&["--session", "secret", "--help"]).contains("Usage: herdr [options]"));
    for args in [
        &["secret", "--help"][..],
        &["secret", "run", "--help"],
        &["secret", "save", "--help"],
        &["secret", "sign-in", "--help"],
    ] {
        let help = cli(args);
        for text in [
            "herdr secret run (--key|--password|--code)",
            "herdr secret save (--key|--password)",
            "herdr secret sign-in [--for TEXT] [--code-back] -- PROGRAM",
            "herdr secret run --key",
            "herdr secret save --key",
            "herdr secret sign-in --for",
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
        && line.contains("--also")
        && line.contains("--preflight")
        && !line.contains("--file")));
    assert!(completion.lines().any(|line| line.contains("--key")
        && line.contains("--password")
        && line.contains("--for")
        && line.contains("--file")
        && !line.contains("--code")
        && !line.contains("--also")
        && !line.contains("--preflight")));
    assert!(completion.lines().any(|line| line.contains("--code-back")
        && line.contains("--for")
        && !line.contains("--key")
        && !line.contains("--file")));
    let zsh = cli(&["completion", "zsh"]);
    for flag in ["key", "password", "code", "for", "also"] {
        assert!(
            zsh.contains(&format!("*--{flag}[")),
            "--{flag} should be repeatable"
        );
    }
    assert!(zsh.contains("'--file[Settings file to write]"));
}
