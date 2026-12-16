use super::*;

#[test]
fn work_matches_allowed_deleted_names_in_reachable_checkouts() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    fs::write(root.join("obsolete.txt"), "old\n").unwrap();
    fs::write(root.join("own-copy.txt"), "old\n").unwrap();
    commit(&root);
    let sibling = linked(&root, "sibling");
    let pane = fixture.pane_at(&root);
    name_file(
        fixture,
        &pane,
        &sibling.join("obsolete.txt").canonicalize().unwrap(),
    );
    name_file(
        fixture,
        &pane,
        &root.join("own-copy.txt").canonicalize().unwrap(),
    );
    let checkouts = checkouts(fixture, &pane);
    let id = &checkouts["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "sibling")
        .unwrap()["id"];
    fs::remove_file(sibling.join("obsolete.txt")).unwrap();
    fs::remove_file(root.join("own-copy.txt")).unwrap();
    let files = fixture.request("pane.files", json!({"pane_id":pane}));
    assert_eq!(
        files["result"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["gone"] == true)
            .count(),
        2,
        "{files}"
    );
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":id}),
    );
    assert_eq!(changes["result"]["files"][0]["kind"], "deleted");

    let work = work_until(fixture, &pane, false, |reply| reply["partial"] == false);
    assert_eq!(names(&work), ["own", "sibling"], "{work}");
    assert_eq!(section(&work, "own")["why"], json!(["own", "named"]));
    let deletion = section(&work, "sibling");
    assert_eq!(deletion["why"], json!(["named"]));
    assert_eq!(deletion["files"][0]["kind"], "deleted");

    fixture.reload("extra_secrets = ['obsolete.txt']");
    let refused = work_until(fixture, &pane, true, |reply| reply["partial"] == false);
    assert_eq!(names(&refused), ["own"], "{refused}");
}
