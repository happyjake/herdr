//! Which checkouts a request reads, and in what order they get their turn.
//! The bounds are lowered for these tests, which release builds do not allow.
use super::*;

fn read_at_least_once(stand_in: &StandIn, names: &[String]) -> bool {
    names.iter().all(|name| status_reads(stand_in, name) > 0)
}

/// Clean linked worktrees of `root`, each holding a file the pane has named.
fn named_worktrees(fixture: &NamedFileServer, pane: &str, root: &Path, n: usize) -> Vec<String> {
    (0..n)
        .map(|index| {
            let name = format!("named-{index}");
            let folder = linked(root, &name).canonicalize().unwrap();
            name_file(fixture, pane, &folder.join("base.txt"));
            name
        })
        .collect()
}

#[test]
fn work_starts_no_more_reads_than_its_budget_at_once() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_CHECKOUTS_LIMIT", "4"),
    ]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let mut all = named_worktrees(fixture, &pane, &own, 8);
    all.push("own".to_owned());
    let stall = base(&stand_in).join("stall-status");
    fs::write(&stall, "").unwrap();
    work_until(fixture, &pane, true, |reply| {
        reply["pending"].as_u64().unwrap_or(0) >= 4
    });
    work(fixture, &pane, true);
    fs::remove_file(stall).unwrap();
    super::super::checkouts::settled_calls(&stand_in, 0);
    let read: Vec<_> = all
        .iter()
        .filter(|name| status_reads(&stand_in, name) > 0)
        .collect();
    assert_eq!(read.len(), 4, "{read:?}");
    assert!(read.iter().any(|name| *name == "own"), "{read:?}");

    // The others follow, each once.
    work_until(fixture, &pane, true, |reply| {
        reply["partial"] == false && read_at_least_once(&stand_in, &all)
    });
    for name in &all[..8] {
        assert_eq!(status_reads(&stand_in, name), 1, "{name}");
    }
}

#[test]
fn work_does_not_repeat_reads_whose_answers_the_lane_dropped() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_CHECKOUTS_LIMIT", "3"),
        ("HERDR_TEST_KEPT_CHECKOUTS", "5"),
    ]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("root");
    repo(&root, "main");
    let pane = fixture.pane();
    let named = named_worktrees(fixture, &pane, &root, 8);
    work_until(fixture, &pane, true, |reply| {
        reply["partial"] == false && read_at_least_once(&stand_in, &named)
    });
    lane_quiet(&stand_in);
    let before = lane_calls(&stand_in).len();
    for _ in 0..8 {
        let reply = work(fixture, &pane, true);
        assert_eq!(reply["partial"], false, "{reply}");
        thread::sleep(Duration::from_millis(200));
    }
    lane_quiet(&stand_in);
    let calls = lane_calls(&stand_in)[before..].to_vec();
    assert!(calls.is_empty(), "{calls:#?}");
}

#[test]
fn work_gives_a_new_checkout_and_the_longest_unread_ones_a_turn() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_CHECKOUTS_LIMIT", "3"),
        ("HERDR_TEST_WORK_SECTION_LIMIT", "2"),
        ("HERDR_TEST_WORK_NAMED_REFRESH_MS", "2000"),
    ]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    let clean: Vec<_> = (0..5).map(|index| format!("clean-{index}")).collect();
    for name in &clean {
        started(&by, &pane, &linked(&own, name));
    }
    work_until(fixture, &pane, true, |reply| {
        reply["pending"] == 0 && read_at_least_once(&stand_in, &clean)
    });

    let late = linked(&own, "late");
    fs::write(late.join("base.txt"), "changed\n").unwrap();
    started(&by, &pane, &late);
    by.stop();
    work_until(fixture, &pane, true, |reply| {
        names(reply) == ["own", "late"]
    });
    for name in &clean {
        fs::write(fixture.home.join(name).join("base.txt"), "changed later\n").unwrap();
        let reply = work_until(fixture, &pane, true, |reply| {
            names(reply) == ["own", name.as_str()]
        });
        assert_eq!(reply["more"], 5, "{reply}");
    }
}

#[test]
fn work_dates_a_checkout_that_other_reads_keep_fresh() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("HERDR_TEST_WORK_SECTION_LIMIT", "2"),
        ("HERDR_TEST_WORK_NAMED_REFRESH_MS", "4000"),
    ]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    let spare = checkout(fixture, "spare");
    fs::File::open(spare.join("base.txt"))
        .unwrap()
        .set_times(
            fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .unwrap();
    started(&by, &pane, &spare);
    started(&by, &pane, &checkout(fixture, "shown"));
    by.stop();
    let first = work_until(fixture, &pane, true, |reply| {
        names(reply) == ["own", "shown"] && reply["pending"] == 0
    });
    assert_eq!(first["more"], 1, "{first}");
    let catalog = checkouts(fixture, &pane);
    let id = &super::super::checkouts::entry(&catalog, "spare")["id"];
    fs::write(spare.join("base.txt"), "changed last\n").unwrap();
    work_until(fixture, &pane, true, |reply| {
        let changes = fixture.request("pane.changes", json!({"pane_id":pane,"checkout_id":id}));
        assert_eq!(changes["result"]["type"], "pane_changes", "{changes}");
        names(reply) == ["own", "spare"]
    });
}

#[test]
fn work_shows_a_deletion_before_a_clean_checkout() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_WORK_SECTION_LIMIT", "2")],
    );
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(&fixture, &pane);
    for name in ["left", "right"] {
        let root = fixture.home.join(name);
        repo(&root, "main");
        started(&by, &pane, &root);
    }
    by.stop();
    let catalog = checkouts(&fixture, &pane);
    let id = |name: &str| super::super::checkouts::entry(&catalog, name)["id"].to_string();
    // The smaller id wins a tie, so the deletion goes into the other one.
    let last = if id("left") < id("right") {
        "right"
    } else {
        "left"
    };
    fs::remove_file(fixture.home.join(last).join("base.txt")).unwrap();
    let reply = work_until(&fixture, &pane, true, |reply| {
        names(reply) == ["own", last] && reply["pending"] == 0
    });
    assert_eq!(reply["total"], 1, "{reply}");
    assert!(section(&reply, last).get("changed_ms").is_none(), "{reply}");
}

#[test]
fn checkouts_mark_work_beyond_the_section_limit() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_WORK_SECTION_LIMIT", "2")],
    );
    let pane = fixture.pane_at(&checkout(&fixture, "own"));
    let by = agent(&fixture, &pane);
    for name in ["first", "second", "third"] {
        started(&by, &pane, &checkout(&fixture, name));
    }
    by.stop();
    assert_eq!(counted(&fixture, &pane, 2)["more"], 2);
    let catalog = checkouts(&fixture, &pane);
    for name in ["own", "first", "second", "third"] {
        let entry = super::super::checkouts::entry(&catalog, name);
        assert_eq!(entry["work"], true, "{entry}");
    }
}

#[test]
fn work_reads_a_checkout_at_once_when_another_request_finds_it_changed() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_WORK_SECTION_LIMIT", "2"),
        ("HERDR_TEST_COUNT_REFRESH_MS", "1200"),
    ]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    let spare = fixture.home.join("spare");
    repo(&spare, "main");
    started(&by, &pane, &spare);
    started(&by, &pane, &checkout(fixture, "older"));
    by.stop();
    let first = work_until(fixture, &pane, true, |reply| {
        reply["partial"] == false && names(reply) == ["own", "older"]
    });
    assert_eq!(first["more"], 1, "{first}");

    thread::sleep(Duration::from_millis(1300));
    fs::write(spare.join("base.txt"), "changed last\n").unwrap();
    until(|| {
        let catalog = checkouts(fixture, &pane);
        (super::super::checkouts::entry(&catalog, "spare")["total"] == 1).then_some(())
    });
    let before = status_reads(&stand_in, "spare");
    let reply = work_until(fixture, &pane, true, |reply| {
        names(reply) == ["own", "spare"]
    });
    assert!(section(&reply, "spare")["changed_ms"].is_u64(), "{reply}");
    lane_quiet(&stand_in);
    for _ in 0..3 {
        work(fixture, &pane, true);
        thread::sleep(Duration::from_millis(100));
    }
    lane_quiet(&stand_in);
    assert_eq!(status_reads(&stand_in, "spare"), before + 1);
}
