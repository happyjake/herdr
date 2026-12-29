use super::*;

#[test]
fn pane_refs_follow_declared_reach_for_panes_and_agents() {
    let session = Session::new();
    let id = &session.starter;
    let socket = &session.socket;
    let pane = session.pane(id);
    assert!(pane.get("pane_ref").is_none());
    let terminal_id = pane["terminal_id"].as_str().unwrap();
    for mode in ["--table", "--brief"] {
        let output = run_cli(
            socket,
            &[
                "pane",
                "list",
                mode,
                "--fields",
                "pane_ref,pane_id,terminal_id",
            ],
        );
        assert!(output.status.success(), "{output:?}");
        let projected = String::from_utf8(output.stdout).unwrap();
        assert!(
            projected.contains(id) && projected.contains(terminal_id),
            "{mode}: {projected}"
        );
    }
    for reach in [
        "A.b_c-2",
        "a",
        "user@host",
        " alpha ",
        "-alpha",
        "alpha.",
        "a/b",
        "é",
        "",
    ] {
        fs::write(
            session
                .base
                .join("config")
                .join(app_dir_name())
                .join("config.toml"),
            format!("onboarding = false\n[websocket_api]\nreach = {reach:?}\n"),
        )
        .unwrap();
        run_cli_json(socket, &["server", "reload-config"]);
        let expected = match reach {
            "A.b_c-2" | "a" => Some(json!(format!("{reach}/{id}"))),
            _ => None,
        };
        if let Some(reference) = &expected {
            assert_eq!(session.pane(reference.as_str().unwrap())["pane_id"], *id);
        } else {
            let error = cli_error(socket, &["pane", "get", &format!("a/{id}")]);
            assert_eq!(error["code"], "pane_on_other_server");
            assert!(error["message"]
                .as_str()
                .unwrap()
                .contains("has not declared its own name"));
        }
        let snapshot = run_cli_json(socket, &["api", "snapshot"]);
        let get = send_request(
            socket,
            &json!({"id":"get","method":"pane.get","params":{"pane_id":id}}).to_string(),
        );
        for info in [
            &get["result"]["pane"],
            &session.pane(id),
            &run_cli_json(socket, &["pane", "current"])["result"]["pane"],
            &run_cli_json(socket, &["agent", "get", id])["result"]["agent"],
            &run_cli_json(socket, &["pane", "list"])["result"]["panes"][0],
            &run_cli_json(socket, &["agent", "list"])["result"]["agents"][0],
            &snapshot["result"]["snapshot"]["panes"][0],
            &snapshot["result"]["snapshot"]["agents"][0],
        ] {
            assert_eq!(info["pane_id"], *id, "{info}");
            assert_eq!(info.get("pane_ref"), expected.as_ref(), "{reach:?}: {info}");
        }
    }
}

fn cli_error(socket: &Path, args: &[&str]) -> Value {
    command_error(args, run_cli(socket, args))
}

fn command_error(args: &[&str], output: std::process::Output) -> Value {
    assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
    serde_json::from_slice::<Value>(&output.stderr)
        .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&output.stderr)))
        ["error"]
        .clone()
}

#[test]
fn pane_refs_work_as_ids_without_changing_names_or_payloads() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    let socket = &session.socket;
    let id = &session.starter;
    let target = format!("alpha/{id}");
    assert_eq!(session.pane(&target)["pane_id"], *id);
    assert_eq!(
        run_cli_json(socket, &["pane", "current", "--pane", &target])["result"]["pane"]["pane_id"],
        *id
    );
    run_cli_json(socket, &["agent", "rename", &target, "alpha"]);
    for name in ["alpha", &target] {
        assert_eq!(
            run_cli_json(socket, &["agent", "get", name])["result"]["agent"]["pane_id"],
            *id
        );
    }
    assert_eq!(
        cli_error(socket, &["pane", "get", "alpha/wZZZZZ:p1"]),
        cli_error(socket, &["pane", "get", "wZZZZZ:p1"])
    );
    let literal = "beta/w1:p1";
    let split = run_cli_json(socket, &["pane", "split", &target, "--direction", "right"]);
    let child = split["result"]["pane"]["pane_ref"].as_str().unwrap();
    assert!(run_cli(socket, &["pane", "run", child, "echo beta/w1:p1"])
        .status
        .success());
    run_cli_json(
        socket,
        &[
            "pane",
            "wait-output",
            child,
            "--match",
            literal,
            "--timeout",
            "3000",
        ],
    );
    let terminal_id = split["result"]["pane"]["terminal_id"].as_str().unwrap();
    for target in [child, terminal_id] {
        let read = run_cli(socket, &["pane", "read", target]);
        assert!(read.status.success() && String::from_utf8_lossy(&read.stdout).contains(literal));
    }

    let stale = "term_deadbeef";
    let error = cli_error(socket, &["pane", "read", stale]);
    assert_eq!(error["code"], "pane_not_found");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains(stale) && message.contains("not live"),
        "{message}"
    );
    assert!(
        message.contains("herdr pane list") && message.contains("pane_ref"),
        "{message}"
    );
    assert!(message.contains("same server and session"), "{message}");
    assert!(
        message.contains("--fields pane_ref,pane_id,terminal_id"),
        "{message}"
    );
    assert!(!message.contains("last recorded"), "{message}");
}

#[test]
fn pane_refs_refuse_every_foreign_cli_target_without_touching_the_pane() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    let socket = &session.socket;
    let split = run_cli_json(
        socket,
        &[
            "pane",
            "split",
            &session.starter,
            "--direction",
            "right",
            "--no-focus",
        ],
    );
    let id = split["result"]["pane"]["pane_id"].as_str().unwrap();
    let target = format!("Alpha/{id}");
    let expected = json!({"code":"pane_on_other_server","message":format!("{id} is on Alpha; this server is alpha. Run the command there.")});
    let topology = || pane_topology_snapshot(&run_cli_json(socket, &["pane", "list"]));
    let before = topology();
    assert_eq!(session.pane(id)["focused"], false);
    let read = || run_cli(socket, &["pane", "read", id]).stdout;
    assert!(run_cli(
        socket,
        &["pane", "run", id, "printf '%s%s\\n' rea dy; exec /bin/cat"]
    )
    .status
    .success());
    run_cli_json(
        socket,
        &[
            "pane",
            "wait-output",
            id,
            "--match",
            "ready",
            "--timeout",
            "3000",
        ],
    );
    let text = read();
    assert!(String::from_utf8_lossy(&text).contains("ready"));
    for path in [&["pane"][..], &["agent"], &["plugin", "pane"]] {
        let help = run_cli(socket, &[path, &["--help"]].concat());
        let help = String::from_utf8(help.stdout).unwrap();
        let commands = help
            .split_once("Commands:\n")
            .unwrap()
            .1
            .lines()
            .take_while(|line| line.starts_with("  "));
        for line in commands {
            let name = line.split_whitespace().next().unwrap();
            let mut args = path.to_vec();
            args.push(name);
            let operands: &[&str] = match (path[0], name) {
                (_, "list") => continue,
                ("pane", "current" | "layout" | "process-info" | "edges") => &["--pane", &target],
                ("pane", "focus" | "resize" | "neighbor" | "swap") => {
                    &["--pane", &target, "--direction", "left"]
                }
                ("pane", "split") => &[&target, "--direction", "right"],
                ("pane", "move") => &[&target, "--new-tab"],
                ("pane", "input") => &[&target, "--right-click", "pane"],
                ("pane", "wait-output") => &[&target, "--match", "$", "--timeout", "100"],
                ("pane", "report-agent") => &[
                    &target, "--source", "test", "--agent", "test", "--state", "idle",
                ],
                ("pane", "report-agent-session" | "release-agent") => {
                    &[&target, "--source", "test", "--agent", "test"]
                }
                ("pane", "report-metadata") => &[&target, "--source", "test", "--title", "test"],
                ("agent", "start") => &["test", "--kind", "pi", "--pane", &target],
                ("agent", "wait") => &[&target, "--timeout", "100"],
                ("plugin", "open") => &[
                    "--plugin",
                    "test",
                    "--entrypoint",
                    "test",
                    "--target-pane",
                    &target,
                ],
                (_, "send-keys") => &[&target, "Enter"],
                (_, "rename" | "prompt" | "run" | "send-text") => &[&target, "marker"],
                _ => &[&target],
            };
            args.extend_from_slice(operands);
            assert_eq!(cli_error(socket, &args), expected, "{args:?}");
        }
    }
    let focus = send_request(
        socket,
        &json!({"id":"focus","method":"pane.focus","params":{"pane_id":target}}).to_string(),
    );
    assert_eq!(focus["error"], expected);
    assert_eq!(topology(), before);
    assert_eq!(read(), text);
    for action in ["observe", "control"] {
        assert_eq!(
            cli_error(socket, &["terminal", "session", action, &target]),
            expected
        );
    }
}

#[test]
fn pane_refs_do_not_guess_at_malformed_targets() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    for input in [
        "a/b/w1:p1",
        "beta/wI:p1",
        "beta/w1:pL",
        "alpha/w:p1",
        "beta/w1:p",
        "beta/w1:p1x",
        "user@host/w1:p1",
    ] {
        assert_eq!(
            cli_error(&session.socket, &["pane", "get", input])["code"],
            "pane_not_found",
            "{input}"
        );
    }
}

fn with_caller(
    session: &Session,
    caller: impl AsRef<std::ffi::OsStr>,
    args: &[&str],
) -> std::process::Output {
    crate::support::herdr_command()
        .env("HERDR_SOCKET_PATH", &session.socket)
        .env("HERDR_PANE_ID", caller)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn pane_refs_refuse_foreign_inherited_callers_before_any_change() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    let caller = format!("beta/{}", session.starter);
    let topology = || pane_topology_snapshot(&run_cli_json(&session.socket, &["pane", "list"]));
    let before = topology();
    let check = |args: &[&str]| {
        let output = with_caller(&session, &caller, args);
        assert_eq!(topology(), before, "{args:?} changed the pane layout");
        let error = command_error(args, output);
        assert_eq!(error["code"], "pane_on_other_server", "{args:?}: {error}");
    };
    check(&["pane", "split", "--direction", "right"]);
    check(&["pane", "split", "--current", "--direction", "right"]);
    check(&["pane", "current"]);
    for name in ["current", "layout", "process-info", "edges"] {
        check(&["pane", name, "--current"]);
    }
    check(&["pane", "input", "--current", "--right-click", "pane"]);
    let checkout = session.base.join("checkout");
    let workspace = session.pane(&session.starter)["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    for (_, args) in create_lanes(&session.starter, &workspace, checkout.to_str().unwrap()) {
        check(&args);
    }
    assert!(!checkout.exists());
}

#[test]
fn pane_refs_split_the_callers_tab_even_when_another_tab_is_focused() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    let id = &session.starter;
    let own = format!("alpha/{id}");
    let focused = run_cli_json(&session.socket, &["tab", "create", "--focus"]);
    let tab = &focused["result"]["root_pane"]["tab_id"];
    let original = session.tab_of(id);
    assert_ne!(*tab, original);
    let split = &["pane", "split", "--direction", "right"];
    let current = &["pane", "current"];
    let pane = |caller: &str, args: &[&str]| {
        parse_cli_json_output(args, with_caller(&session, caller, args))["result"]["pane"].clone()
    };
    for caller in [id, &own] {
        assert_eq!(pane(caller, current)["pane_id"], *id);
        assert_eq!(pane(caller, split)["tab_id"], original);
    }
}

#[test]
fn pane_refs_only_missing_or_blank_callers_fall_back_to_focus() {
    use std::os::unix::ffi::OsStrExt;
    let session = Session::new();
    let tab = session.tab_of(&session.starter);
    let split = &["pane", "split", "--direction", "right"];
    for caller in ["", " \t "] {
        let response = parse_cli_json_output(split, with_caller(&session, caller, split));
        assert_eq!(response["result"]["pane"]["tab_id"], tab);
    }
    assert_eq!(
        run_cli_json(&session.socket, split)["result"]["pane"]["tab_id"],
        tab
    );
    for caller in [
        std::ffi::OsStr::from_bytes(b"\xff"),
        std::ffi::OsStr::new("bad/value"),
    ] {
        let invalid = with_caller(&session, caller, split);
        assert_eq!(command_error(split, invalid)["code"], "pane_not_found");
    }
}

#[test]
fn pane_refs_validate_explicit_creation_callers_before_creating_anything() {
    let session = Session::with_config("onboarding = false\n[websocket_api]\nreach = \"alpha\"\n");
    for (method, mut params) in [
        ("tab.create", json!({})),
        ("workspace.create", json!({})),
        ("worktree.create", json!({"branch":"test"})),
        ("pane.split", json!({"direction":"right"})),
    ] {
        params["caller_pane_id"] = json!(format!("beta/{}", session.starter));
        let response = send_request(
            &session.socket,
            &json!({"id":"create","method":method,"params":params}).to_string(),
        );
        assert_eq!(
            response["error"]["code"], "pane_on_other_server",
            "{method}: {response}"
        );
    }
    assert_eq!(
        run_cli_json(&session.socket, &["pane", "list"])["result"]["panes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
