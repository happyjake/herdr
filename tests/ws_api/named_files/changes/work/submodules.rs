use super::*;

fn submodule(fixture: &NamedFileServer) -> PathBuf {
    let source = fixture.home.join("module-source");
    repo(&source, "main");
    let superproject = fixture.home.join("superproject");
    repo(&superproject, "main");
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            "module",
        ],
    );
    commit(&superproject);
    let root = superproject.join("module");
    fs::write(root.join("base.txt"), "submodule edit\n").unwrap();
    root
}

#[test]
fn work_own_submodule_matches_the_pane_changes_count() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&submodule(fixture));
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"count_only":true}),
    );
    assert_eq!(changes["result"]["total"], 1);
    let reply = work_until(fixture, &pane, true, |reply| reply["partial"] == false);
    assert_eq!(names(&reply), ["module"], "{reply}");
    let facts = section(&reply, "module");
    assert_eq!(facts["total"], changes["result"]["total"]);
    assert_eq!(
        facts["checkout"]["branch"],
        changes["result"]["checkout"]["branch"]
    );
    assert_eq!(
        facts["checkout"]["default_branch"],
        changes["result"]["checkout"]["default_branch"]
    );
    assert_eq!(facts["why"], json!(["own"]));
}

#[test]
fn work_started_submodule_matches_the_pane_changes_count() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let by = agent(fixture, &pane);
    let child = started(&by, &pane, &submodule(fixture));
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":child,"count_only":true}),
    );
    assert_eq!(changes["result"]["total"], 1);
    let reply = work_until(fixture, &pane, true, |reply| reply["partial"] == false);
    assert_eq!(names(&reply), ["module"], "{reply}");
    let facts = section(&reply, "module");
    assert_eq!(facts["total"], changes["result"]["total"]);
    assert_eq!(facts["checkout"]["id"], changes["result"]["checkout"]["id"]);
    assert_eq!(facts["why"], json!(["started"]));
}

#[test]
fn checkouts_of_a_pane_in_a_submodule_list_the_submodule() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let source = fixture.home.join("module-source");
    repo(&source, "main");
    let superproject = fixture.home.join("superproject");
    repo(&superproject, "main");
    // The name of its Git directory is not the name of its folder.
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "--name",
            "stored",
            source.to_str().unwrap(),
            "module",
        ],
    );
    commit(&superproject);
    let root = superproject.join("module");
    fs::write(root.join("base.txt"), "submodule edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let reply = complete(fixture, "pane.checkouts", json!({"pane_id":pane}));
    let list = reply["result"]["checkouts"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{reply}");
    let entry = &list[0];
    for (field, value) in [
        ("repo", json!("module")),
        ("name", json!("module")),
        ("branch", json!("main")),
        ("own", json!(true)),
        ("main", json!(true)),
        ("ahead", json!(0)),
        ("total", json!(1)),
    ] {
        assert_eq!(entry[field], value, "{field}: {reply}");
    }
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":entry["id"]}),
    );
    assert_eq!(changes["result"]["checkout"]["id"], entry["id"]);
    assert_eq!(changes["result"]["total"], 1, "{changes}");
}
