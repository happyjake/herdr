use super::*;

#[test]
fn work_uses_branch_facts_from_the_same_newer_changes_listing() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let pane = fixture.pane_at(&root);
    let old = listed_work(fixture, &pane, 1);
    assert_eq!(section(&old, "checkout")["checkout"]["branch"], "main");
    assert_eq!(section(&old, "checkout")["ahead"], 0);
    lane_quiet(&stand_in);

    git(&root, &["switch", "-qc", "feature"]);
    fs::write(root.join("new.txt"), "committed on the feature branch\n").unwrap();
    commit(&root);
    let newer = complete(fixture, "pane.changes", json!({"pane_id":pane}));
    let changes = &newer["result"];
    assert_eq!(changes["checkout"]["branch"], "feature");
    assert_eq!(changes["total"], 1);
    lane_quiet(&stand_in);
    let reply = work(fixture, &pane, false);
    let row = section(&reply, "checkout");
    assert_eq!(row["total"], changes["total"]);
    assert_eq!(row["files"], changes["files"]);
    for key in ["branch", "default_branch", "on_default"] {
        assert_eq!(row["checkout"][key], changes["checkout"][key], "{reply}");
    }
    assert!(row.get("ahead").is_none_or(|ahead| ahead == 1), "{reply}");
    let catalog = checkouts(fixture, &pane);
    assert_eq!(catalog["checkouts"][0]["branch"], row["checkout"]["branch"]);
    assert_eq!(catalog["checkouts"][0]["ahead"], 1);
}
