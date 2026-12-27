use super::*;

#[test]
fn placed_shell_gets_its_own_pane_with_a_stale_correct_or_missing_id() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    let created = run_cli_json(&session.socket, &["tab", "create"]);
    let caller = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    assert_ne!(caller, session.starter);
    let foreign = format!("other/{}", session.starter);
    for claim in [
        Some(session.starter.as_str()),
        Some(caller),
        None,
        Some(&foreign),
    ] {
        let env = claim.map_or_else(
            || "unset HERDR_PANE_ID".into(),
            |id| format!("export HERDR_PANE_ID={}", shell_quote(id)),
        );
        let reply = session.base.join("current.json");
        let command = format!(
            "({env}; HERDR_SOCKET_PATH={} {} pane current) > {out}.tmp 2>&1; mv {out}.tmp {out}",
            shell_quote(session.socket.to_str().unwrap()),
            shell_quote(env!("CARGO_BIN_EXE_herdr")),
            out = shell_quote(reply.to_str().unwrap()),
        );
        assert!(run_cli(&session.socket, &["pane", "run", caller, &command])
            .status
            .success());
        crate::support::wait_for_file(&reply, Duration::from_secs(5));
        let response: Value = serde_json::from_slice(&fs::read(&reply).unwrap()).unwrap();
        fs::remove_file(reply).unwrap();
        let result = &response["result"];
        assert_eq!(result["pane"]["pane_id"], caller, "{claim:?}: {response}");
        assert_eq!(result["caller_placed"], true);
        assert_eq!(result["pane"]["pane_ref"], format!("alpha/{caller}"));
    }
}

#[test]
fn outside_caller_gets_its_named_pane_or_the_focused_pane() {
    let session = Session::new();
    let focused = run_cli_json(&session.socket, &["tab", "create", "--focus"]);
    let focused = focused["result"]["root_pane"]["pane_id"].as_str().unwrap();
    assert_ne!(focused, session.starter);
    for (claim, expected) in [
        (Some(&session.starter), session.starter.as_str()),
        (None, focused),
    ] {
        let args = ["pane", "current"];
        let mut cmd = crate::support::herdr_command();
        if let Some(id) = claim {
            cmd.env("HERDR_PANE_ID", id);
        }
        let output = cmd
            .env("HERDR_SOCKET_PATH", &session.socket)
            .args(args)
            .output()
            .unwrap();
        let response = parse_cli_json_output(&args, output);
        assert_eq!(response["result"]["pane"]["pane_id"], expected);
        assert_eq!(response["result"]["caller_placed"], false);
    }
}

#[test]
fn private_caller_gets_the_same_replies_as_before_the_private_pane_existed() {
    use std::os::unix::fs::PermissionsExt;

    let (mut session, mut ws) = websocket_session("?private=1");
    let launcher = session.base.join("launcher");
    let dir = session.base.join("private");
    fs::create_dir(&dir).unwrap();
    let agent = InPaneReporter::write(&dir, "runner", &session.socket);
    let plan = json!({
        "argv": ["/usr/bin/env", "-u", "HERDR_PRIVATE", "-u", "HERDR_PANE_ID", agent.command()],
        "env": {}, "stays": []
    });
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\ncat >/dev/null\necho {}\n",
            shell_quote(&plan.to_string())
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let config_path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        format!("{config}\n[private_panes]\nlauncher = {launcher:?}\n"),
    )
    .unwrap();
    run_cli_json(&session.socket, &["server", "reload-config"]);

    let tab = run_cli_json(&session.socket, &["tab", "create"]);
    let named = tab["result"]["root_pane"]["pane_id"].as_str().unwrap();
    assert_ne!(named, session.starter);
    let foreign = format!("other/{named}");
    let requests = [
        &["pane", "current"][..],
        &["pane", "current", "--pane", named],
        &["pane", "current", "--pane", &foreign],
    ];
    let before = requests.map(|args| {
        let output = run_cli(&session.socket, args);
        let bytes = if output.status.success() {
            output.stdout
        } else {
            output.stderr
        };
        (
            output.status.code().unwrap(),
            serde_json::from_slice::<Value>(&bytes).unwrap(),
        )
    });
    for ((code, reply), pane) in before.iter().zip([session.starter.as_str(), named]) {
        assert_eq!(*code, 0);
        assert_eq!(reply["result"]["pane"]["pane_id"], pane);
        assert_eq!(reply["result"]["caller_placed"], false);
    }
    assert_eq!(before[2].1["error"]["code"], "pane_on_other_server");

    let spawn = json!({"id":"private","method":"pane.spawn_private","params":{"key":"rig","cwd":dir,"focus":true}});
    ws.send(tungstenite::Message::text(spawn.to_string()))
        .unwrap();
    let created: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert!(created["result"]["pane_id"].is_string(), "{created}");
    ws.close(None).unwrap();
    agent.wait_until_started(Duration::from_secs(5));
    for (args, expected) in requests.into_iter().zip(before) {
        let (code, output) = agent.run(args);
        let reply: Value = serde_json::from_str(&output).unwrap();
        assert_eq!((code, reply), expected, "{args:?}");
    }
    agent.stop();
    session.stop();
}
