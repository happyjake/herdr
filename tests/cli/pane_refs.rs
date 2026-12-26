use super::*;

#[test]
fn pane_refs_follow_declared_reach_for_panes_and_agents() {
    let session = Session::new();
    let id = &session.starter;
    let socket = &session.socket;
    assert!(session.pane(id).get("pane_ref").is_none());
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
