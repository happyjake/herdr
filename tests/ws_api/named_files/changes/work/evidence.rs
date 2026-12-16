use super::*;

#[test]
fn work_newer_count_supersedes_a_clean_full_list_for_named_membership() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_SECTION_REFRESH_MS", "250")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "named");
    name_file(fixture, &pane, &root.join("base.txt"));
    assert_eq!(listed_work(fixture, &pane, 1)["total"], 1);
    commit(&root);
    work_until(fixture, &pane, false, |reply| {
        reply["pending"] == 0 && reply["reason"] == "no_checkout"
    });

    fs::write(root.join("new.txt"), "new work\n").unwrap();
    name_file(fixture, &pane, &root.join("new.txt"));
    assert_eq!(counted(fixture, &pane, 1)["total"], 1);
    let list = work(fixture, &pane, false);
    assert_eq!(names(&list), ["named"], "{list}");
    assert_eq!(list["total"], 1);
    assert_eq!(
        listed_work(fixture, &pane, 1)["sections"][0]["files"][0]["path"],
        "new.txt"
    );
}

#[test]
fn work_uses_newer_named_evidence_counted_by_checkouts() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_COUNT_REFRESH_MS", "300")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "catalog");
    commit(&root);
    name_file(fixture, &pane, &root.join("base.txt"));
    work_until(fixture, &pane, true, |reply| {
        reply["reason"] == "no_checkout"
    });
    fs::write(root.join("base.txt"), "edited after the work count\n").unwrap();
    thread::sleep(Duration::from_millis(350));
    let checkouts = until(|| {
        let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
        let result = &reply["result"];
        (result["checkouts"][0]["work"] == true).then(|| result.clone())
    });
    assert_eq!(checkouts["checkouts"][0]["work"], true, "{checkouts}");
    assert_eq!(checkouts["checkouts"][0]["total"], 1);

    for count_only in [true, false] {
        let reply = work(fixture, &pane, count_only);
        assert_eq!(names(&reply), ["catalog"], "{reply}");
        assert_eq!(reply["total"], 1);
    }
}

#[test]
fn work_failed_refresh_keeps_named_membership_until_a_successful_read() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_WORK_SECTION_REFRESH_MS", "350"),
    ]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "failing");
    name_file(fixture, &pane, &root.join("base.txt"));
    assert_eq!(counted(fixture, &pane, 1)["total"], 1);
    let flag = base(&stand_in).join("fail-status-failing");
    fs::write(&flag, "").unwrap();
    thread::sleep(Duration::from_millis(400));
    let before = lane_calls(&stand_in).len();
    work(fixture, &pane, true);
    until(|| (!calls_to(&stand_in, before, "failing").is_empty()).then_some(()));
    lane_quiet(&stand_in);
    let failed = work(fixture, &pane, true);
    assert_eq!(names(&failed), ["failing"], "{failed}");
    assert_eq!(sections(&failed)[0]["reason"], "git_failed");
    assert_eq!(sections(&failed)[0]["why"], json!(["named"]));
    assert_eq!(failed["pending"], 0);
    assert_eq!(failed["partial"], false);
    fs::remove_file(flag).unwrap();
    let recovered = work_until(fixture, &pane, true, |reply| reply["total"] == 1);
    assert_eq!(names(&recovered), ["failing"]);
}
