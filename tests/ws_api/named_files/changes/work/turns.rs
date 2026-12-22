//! Which checkouts a request reads, and in what order they get their turn.
//! The bounds are lowered for these tests, which release builds do not allow.
use super::*;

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
