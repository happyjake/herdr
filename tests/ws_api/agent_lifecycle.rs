use super::*;
use serde_json::{json, Value};

#[test]
fn command_pane_keeps_reported_agent_until_it_returns_to_a_shell() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let server = start_ws_test_server_at(
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        base.clone(),
        &[("HOME", base.to_str().unwrap())],
    );
    let call = |method: &str, params: Value| {
        let response = unix_request(
            &server.socket_path,
            &json!({"id": method, "method": method, "params": params}).to_string(),
        );
        assert!(response.get("error").is_none(), "{response}");
        response
    };
    call("workspace.create", json!({"cwd": base, "focus": true}));
    let created = call(
        "layout.apply",
        json!({"root": {
            "type": "pane",
            "command": ["/bin/sh", "-c", "printf 'command-ready\n'; IFS= read -r line"],
        }}),
    );
    let pane_id = created["result"]["layout"]["root"]["pane_id"]
        .as_str()
        .unwrap();
    let wait_output = |value: &str| {
        let response = call(
            "pane.wait_for_output",
            json!({"pane_id": pane_id, "source": "recent",
                "match": {"type": "substring", "value": value}, "timeout_ms": 4000}),
        );
        assert_eq!(response["result"]["type"], "output_matched", "{response}");
    };
    let report = || {
        call(
            "pane.report_agent",
            json!({"pane_id": pane_id, "source": "custom:fixture",
                "agent": "fixture-agent", "state": "working"}),
        );
    };
    let pane = || call("pane.get", json!({"pane_id": pane_id}))["result"]["pane"].clone();
    let enter = |text: &str| {
        call(
            "pane.send_input",
            json!({"pane_id": pane_id, "text": text, "keys": ["Enter"]}),
        );
    };
    let wait_for_pane = |matches: &dyn Fn(&Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let current = pane();
            if matches(&current) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "unexpected pane state: {current}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    };

    wait_output("command-ready");
    report();
    assert_eq!(pane()["agent"], "fixture-agent");
    // The command shell has no foreground child while held in its read builtin.
    thread::sleep(Duration::from_secs(3));
    let held = pane();
    assert_eq!(held["agent"], "fixture-agent", "{held}");
    assert_eq!(held["agent_status"], "working", "{held}");

    call("server.live_handoff", json!({}));
    wait_for_socket(&server.socket_path, Duration::from_secs(5));
    thread::sleep(Duration::from_secs(3));
    let held = pane();
    assert_eq!(held["agent"], "fixture-agent", "{held}");
    assert_eq!(held["agent_status"], "working", "{held}");

    enter("finish");
    wait_for_pane(&|pane| pane["agent"].is_null() && pane["ended_agent"] == "fixture-agent");
    // Launch a child from the respawned interactive shell. It holds the
    // foreground until the second Enter tells it to return to the shell.
    enter(r#"sh -c 'printf "%s-%s\n" child ready; IFS= read -r line'"#);
    wait_output("child-ready");
    report();
    assert_eq!(pane()["agent"], "fixture-agent");
    enter("finish");
    wait_for_pane(&|pane| pane["agent"].is_null());

    cleanup_spawned_herdr(server.child, server.base);
}
