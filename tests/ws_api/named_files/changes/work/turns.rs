//! Which checkouts a request reads, and in what order they get their turn.
//! The bounds are lowered for these tests, which release builds do not allow.
use super::*;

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
