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

#[test]
fn work_keeps_changed_times_and_order_after_other_change_reads() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_COUNT_REFRESH_MS", "1500")]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    let edited_at = 1_700_000_000_u64;
    for (index, name) in ["older", "newer"].into_iter().enumerate() {
        let root = checkout(fixture, name);
        let time = UNIX_EPOCH + Duration::from_secs(edited_at + index as u64);
        fs::File::open(root.join("base.txt"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
        started(&by, &pane, &root);
    }
    by.stop();
    let check = |reply: &Value| {
        assert_eq!(names(reply), ["own", "newer", "older"], "{reply}");
        assert_eq!(
            section(reply, "newer")["changed_ms"],
            (edited_at + 1) * 1000,
            "{reply}"
        );
        assert_eq!(
            section(reply, "older")["changed_ms"],
            edited_at * 1000,
            "{reply}"
        );
    };
    let first = counted(fixture, &pane, 3);
    check(&first);

    let newer = &section(&first, "newer")["checkout"]["id"];
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":newer}),
    );
    assert_eq!(changes["result"]["total"], 1, "{changes}");
    check(&work(fixture, &pane, true));

    // Every count the checkout list gives is then younger than the work reads.
    thread::sleep(Duration::from_millis(1600));
    let catalog = checkouts(fixture, &pane);
    assert_eq!(catalog["checkouts"].as_array().unwrap().len(), 3);
    check(&work(fixture, &pane, true));

    // A newer read that finds the checkout clean has no change to date.
    let root = fixture.home.join("newer");
    git(&root, &["checkout", "-q", "--", "base.txt"]);
    until(|| {
        let params = json!({"pane_id":pane,"checkout_id":newer});
        let changes = fixture.request("pane.changes", params);
        (changes["result"]["total"] == 0).then_some(())
    });
    let clean = work(fixture, &pane, true);
    assert_eq!(names(&clean), ["own", "older", "newer"], "{clean}");
    assert!(
        section(&clean, "newer").get("changed_ms").is_none(),
        "{clean}"
    );
}

#[test]
fn work_keeps_the_change_time_while_commits_or_withheld_files_remain() {
    let _lock = test_lock();
    let fixture = &NamedFileServer::start();
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    for name in ["left", "middle", "right"] {
        let root = fixture.home.join(name);
        repo(&root, "main");
        started(&by, &pane, &root);
    }
    by.stop();
    let catalog = checkouts(fixture, &pane);
    let id = |name: &str| super::super::checkouts::entry(&catalog, name)["id"].clone();
    // Without a time the smallest id would come first, so it stays clean.
    let mut others = ["left", "middle", "right"];
    others.sort_by_key(|name| id(name).to_string());
    let [clean, withheld, undone] = others;
    let topic = |name: &str, file: &str| {
        let root = fixture.home.join(name);
        git(&root, &["switch", "-qc", "topic"]);
        fs::write(root.join(file), "SECRET=1\n").unwrap();
        commit(&root);
        root
    };
    topic(withheld, ".env");
    // The time of a commit is known to the second.
    thread::sleep(Duration::from_millis(1100));
    let root = topic(undone, "added.txt");
    git(&root, &["rm", "-q", "added.txt"]);
    commit(&root);

    let expected = ["own", undone, withheld, clean];
    let first = work_until(fixture, &pane, true, |reply| {
        reply["partial"] == false && names(reply) == expected
    });
    for name in [withheld, undone] {
        assert_eq!(section(&first, name)["total"], 0, "{first}");
        assert!(section(&first, name)["changed_ms"].is_u64(), "{first}");
        let list = json!({"pane_id":pane,"checkout_id":id(name)});
        complete(fixture, "pane.changes", list);
    }
    let after = work(fixture, &pane, true);
    assert_eq!(names(&after), expected, "{after}");
    for name in [withheld, undone] {
        let times = [&first, &after].map(|reply| &section(reply, name)["changed_ms"]);
        assert_eq!(times[0], times[1], "{after}");
    }
}
