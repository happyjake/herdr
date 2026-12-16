use super::*;

fn append(fixture: &NamedFileServer, pane: &str, text: &str, marker: &str) {
    fs::write(fixture.home.join("rows.pty"), format!("{text}\n{marker}\n")).unwrap();
    let sent = fixture.request(
        "pane.send_text",
        json!({"pane_id":pane,"text":"cat \"$HOME/rows.pty\""}),
    );
    assert_eq!(sent["result"]["type"], "ok");
    fixture.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    let waited = fixture.request(
        "pane.wait_for_output",
        json!({
            "pane_id":pane,"source":"recent","lines":24,
            "match":{"type":"substring","value":marker},"timeout_ms":4000
        }),
    );
    assert_eq!(waited["result"]["type"], "output_matched", "{waited}");
}

#[test]
fn work_rereading_terminal_text_does_not_rename_a_clean_file() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "clean");
    commit(&root);
    let path = root.join("base.txt");
    name_file(fixture, &pane, &path);
    work_until(fixture, &pane, true, |reply| {
        reply["reason"] == "no_checkout"
    });
    lane_quiet(&stand_in);
    let offset = lane_calls(&stand_in).len();
    let mut previous = None;
    for _ in 0..3 {
        let read = fixture.request(
            "pane.read",
            json!({
                "pane_id":pane, "source":"recent", "lines":24, "named_files":true
            }),
        );
        let marks = &read["result"]["read"]["files"];
        assert!(!marks.as_array().unwrap().is_empty());
        assert_eq!(previous.get_or_insert_with(|| marks.clone()), marks);
        assert_eq!(work(fixture, &pane, true)["reason"], "no_checkout");
        lane_quiet(&stand_in);
    }
    assert!(
        calls_to(&stand_in, offset, "clean").is_empty(),
        "identical reads started Git"
    );

    append(fixture, &pane, "unrelated output", "unrelated ready");
    let read = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "lines":24, "named_files":true
        }),
    );
    assert!(!read["result"]["read"]["files"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(work(fixture, &pane, true)["reason"], "no_checkout");
    lane_quiet(&stand_in);
    assert!(
        calls_to(&stand_in, offset, "clean").is_empty(),
        "old name in new output started Git"
    );

    append(
        fixture,
        &pane,
        path.to_str().unwrap(),
        "printed again ready",
    );
    let read = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "lines":24, "named_files":true
        }),
    );
    assert!(
        read["result"]["read"]["files"].as_array().unwrap().len() >= 2,
        "{read}"
    );
    work(fixture, &pane, true);
    until(|| (!calls_to(&stand_in, offset, "clean").is_empty()).then_some(()));
}
