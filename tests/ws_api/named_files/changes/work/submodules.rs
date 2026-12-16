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
