use super::*;

#[test]
fn work_slow_named_discovery_keeps_counted_sections_and_finishes_across_asks() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let mut paths = Vec::new();
    for index in 0..8 {
        let root = checkout(fixture, &format!("named-{index}"));
        for n in 0..32 {
            let file = root.join(format!("row-{n}.txt"));
            fs::write(&file, "untracked\n").unwrap();
            paths.push(file.to_str().unwrap().to_owned());
        }
    }
    super::checkouts::name_files(fixture, &pane, &paths);
    let first = counted(fixture, &pane, 8);
    assert_eq!(first["total"], 264);
    let flag = fixture.home.join("slow-named-walk");
    fs::write(&flag, "").unwrap();
    thread::sleep(Duration::from_millis(600));
    let from_cache = work(fixture, &pane, true);
    assert_eq!(from_cache["total"], 264, "{from_cache}");
    assert_eq!(sections(&from_cache).len(), 8);

    let cold = fixture.pane();
    super::checkouts::name_files(fixture, &cold, &paths);
    let reply = work(fixture, &cold, true);
    assert_eq!(reply["partial"], true, "{reply}");
    assert!(reply["pending"].as_u64().unwrap_or_default() > 0, "{reply}");
    let ready = work_until(fixture, &cold, true, |reply| {
        reply["total"] == 264 && reply["partial"] == false
    });
    assert_eq!(sections(&ready).len(), 8);
}
