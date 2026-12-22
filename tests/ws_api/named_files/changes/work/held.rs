use super::*;

fn clean_names(fixture: &NamedFileServer, count: usize) -> Vec<String> {
    let root = fixture.home.join("named");
    repo(&root, "main");
    let names = (0..count)
        .map(|index| {
            let folder = root.join(format!("{index:04}"));
            fs::create_dir(&folder).unwrap();
            let path = folder.join("file.txt");
            fs::write(&path, "tracked and clean\n").unwrap();
            path.to_str().unwrap().to_owned()
        })
        .collect();
    commit(&root);
    names
}

fn register_names(fixture: &NamedFileServer, pane: &str, names: &[String]) {
    for batch in names.chunks(180) {
        super::checkouts::name_files(fixture, pane, batch);
    }
}

fn start_named_count(stand_in: &StandIn, pane: &str, offset: usize) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        work(&stand_in.fixture, pane, true);
        if !calls_to(stand_in, offset, "named").is_empty() {
            return;
        }
        assert!(
            Instant::now() < until,
            "NOT complete: Named checkout never began its count"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn work_keeps_own_within_the_hold_across_seven_asks_with_3600_clean_names() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let names = clean_names(fixture, 3600);
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    assert_eq!(counted(fixture, &pane, 1)["total"], 1);
    register_names(fixture, &pane, &names);
    start_named_count(&stand_in, &pane, 0);
    lane_quiet(&stand_in);

    let mut observations = Vec::new();
    for ask in 0..7 {
        let start = Instant::now();
        let reply = work(fixture, &pane, true);
        observations.push((start.elapsed(), reply));
        if ask < 6 {
            thread::sleep(Duration::from_millis(500));
        }
    }
    for (index, (elapsed, reply)) in observations.iter().enumerate() {
        assert!(
            elapsed <= &Duration::from_millis(250),
            "ask {}: {elapsed:?}, {reply}",
            index + 1
        );
        assert_eq!(reply["total"], 1, "ask {}: {elapsed:?}, {reply}", index + 1);
        assert_eq!(section(reply, "own")["total"], 1, "{reply}");
    }
    eprintln!(
        "test result timing (3,600 Named files): all seven replies carried own, slowest {:?}",
        observations
            .iter()
            .map(|(elapsed, _)| *elapsed)
            .max()
            .unwrap()
    );
}

#[test]
fn work_refreshes_a_fresh_listing_when_its_untracked_file_becomes_a_directory() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("own");
    repo(&root, "main");
    let changed = root.join("untracked.txt");
    fs::write(&changed, "untracked\n").unwrap();
    let pane = fixture.pane_at(&root);
    let first = listed_work(fixture, &pane, 1);
    assert_eq!(first["total"], 1);
    assert_eq!(section(&first, "own")["files"][0]["path"], "untracked.txt");
    lane_quiet(&stand_in);
    fs::remove_file(&changed).unwrap();
    fs::create_dir(changed).unwrap();
    let stall = base(&stand_in).join("stall-status-own");
    fs::write(&stall, "").unwrap();
    let before = lane_calls(&stand_in).len();

    let stale = work(fixture, &pane, false);
    assert!(
        section(&stale, "own")["age_ms"]
            .as_u64()
            .unwrap_or_default()
            < 2000,
        "{stale}"
    );
    assert_eq!(stale["partial"], true, "{stale}");
    assert_eq!(stale["retry_ms"], 500, "{stale}");
    assert_eq!(section(&stale, "own")["files"], json!([]));
    until(|| {
        calls_to(&stand_in, before, "own")
            .iter()
            .any(|line| line.contains(" status "))
            .then_some(())
    });
    fs::remove_file(stall).unwrap();
    thread::sleep(Duration::from_millis(500));
    let retry = work_until(fixture, &pane, false, |reply| reply["partial"] == false);
    let changes = complete(fixture, "pane.changes", json!({"pane_id":pane}));
    assert_eq!(
        retry["total"], changes["result"]["total"],
        "{retry}, {changes}"
    );
    assert_eq!(retry["total"], 0);
    assert_eq!(retry["hidden"], changes["result"]["hidden"]);
    assert_eq!(section(&retry, "own")["files"], changes["result"]["files"]);
}

#[test]
fn work_drops_a_displaced_repository_after_named_discovery_finishes() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let oldest = checkout(fixture, "oldest");
    name_file(
        fixture,
        &pane,
        &oldest.join("base.txt").canonicalize().unwrap(),
    );
    // Fill reach without filling the work list, which has its own cap.
    for index in 0..14 {
        let root = fixture.home.join(format!("other-{index}"));
        repo(&root, "main");
        name_file(
            fixture,
            &pane,
            &root.join("base.txt").canonicalize().unwrap(),
        );
    }
    let newest = checkout(fixture, "newest");
    let file = newest.join("base.txt").canonicalize().unwrap();
    name_file(fixture, &pane, &file);
    fs::remove_file(&file).unwrap();
    // Filling the reach slots can take longer than the own listing's age.
    // Start the displacement with both displayed sections settled, and the
    // own one young enough to stay so for the next request.
    let held = work_until(fixture, &pane, false, |report| {
        report["partial"] == false
            && sections(report).len() == 2
            && section(report, "own")["age_ms"].as_u64().unwrap() < 1000
            && sections(report)
                .iter()
                .all(|section| section["files"].is_array())
    });
    let id = &section(&held, "oldest")["checkout"]["id"];
    fs::write(fixture.home.join("slow-named-walk"), "").unwrap();
    fs::write(file, "restored work\n").unwrap();

    let first = work(fixture, &pane, true);
    assert!(names(&first).contains(&"oldest"), "{first}");
    assert_eq!(first["partial"], false, "{first}");
    let refused = fixture.request("pane.changes", json!({"pane_id":pane,"checkout_id":id}));
    assert_eq!(code(&refused), "checkout_unknown");
    let next = work_until(fixture, &pane, true, |reply| {
        !names(reply).contains(&"oldest")
    });
    assert!(names(&next).contains(&"own"), "{next}");
}

#[test]
#[ignore = "manual release-profile sample"]
fn measure_work_warm_count_with_thousands_of_clean_names() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let names = clean_names(fixture, 4000);
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    assert_eq!(counted(fixture, &pane, 1)["total"], 1);
    for (old, count) in [(0, 0), (0, 400), (400, 4000)] {
        let offset = lane_calls(&stand_in).len();
        register_names(fixture, &pane, &names[old..count]);
        if count > old {
            start_named_count(&stand_in, &pane, offset);
        }
        lane_quiet(&stand_in);
        let mut samples = Vec::new();
        for _ in 0..20 {
            let start = Instant::now();
            let reply = work(fixture, &pane, true);
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(section(&reply, "own")["total"], 1, "{reply}");
            thread::sleep(Duration::from_millis(500));
        }
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "MEASURE warm count with {count} clean names: median {:.2} ms",
            (samples[9] + samples[10]) / 2.0
        );
    }
}

#[test]
#[ignore = "manual release-profile sample"]
fn measure_work_three_cold_counts_with_eight_large_checkouts() {
    let _lock = test_lock();
    let seed = unique_test_dir();
    repo(&seed, "main");
    untracked(&seed, 21_999);
    commit(&seed);
    for trial in 1..=3 {
        let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
        let fixture = &stand_in.fixture;
        let clone = |index| {
            let root = fixture.home.join(format!("large-{index}"));
            git(
                &fixture.home,
                &[
                    "clone",
                    "-q",
                    seed.to_str().unwrap(),
                    root.to_str().unwrap(),
                ],
            );
            fs::write(root.join("base.txt"), "changed\n").unwrap();
            root
        };
        let pane = fixture.pane_at(&clone(0));
        let by = agent(fixture, &pane);
        for index in 1..8 {
            started(&by, &pane, &clone(index));
        }
        by.stop();
        let start = Instant::now();
        let reply = work(fixture, &pane, true);
        let elapsed = start.elapsed();
        let started = lane_calls(&stand_in);
        let own = super::checkouts::data_commands(&calls_to(&stand_in, 0, "large-0"));
        eprintln!("MEASURE cold count {trial}: first {:.2} ms, took_ms {}, Git processes started {}, header {}, own data commands {:?}",
            elapsed.as_secs_f64() * 1000.0, reply["took_ms"], started.len(),
            if sections(&reply).iter().any(|row| row["why"].as_array().is_some_and(|why| why.contains(&json!("own")))) { "known" } else { "pending" }, own);
    }
    fs::remove_dir_all(seed).unwrap();
}
