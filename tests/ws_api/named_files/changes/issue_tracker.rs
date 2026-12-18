use super::checkouts::{card, commits, complete};
use super::*;

const GITHUB_ORIGIN: &str = "https://github.com/Fixture/Source.git";
const ORIGIN_BASE: &str = "https://github.com/Fixture/Source/issues/";
const TRACKER: &str = "Board-Owner/Issues_Repo.git";
const TRACKER_BASE: &str = "https://github.com/Board-Owner/Issues_Repo.git/issues/";

fn local_config(root: &Path, key: &str, value: &str) {
    git(root, &["config", "--local", key, value]);
}

fn read(fixture: &NamedFileServer, pane: &str, named_files: bool) -> Value {
    fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":named_files}),
    )
}

fn assert_base(result: &Value, expected: Option<&str>) {
    assert_eq!(
        result.get("issue_base"),
        expected.map(Value::from).as_ref(),
        "{result}"
    );
}

#[test]
fn checkout_issue_tracker_is_used_by_read_open_and_card() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    for (name, origin, tracker, expected) in [
        ("origin", GITHUB_ORIGIN, None, Some(ORIGIN_BASE)),
        ("override", GITHUB_ORIGIN, Some(TRACKER), Some(TRACKER_BASE)),
        ("absent", "https://example.invalid/team/source", None, None),
        (
            "local",
            "https://example.invalid/team/source",
            Some(TRACKER),
            Some(TRACKER_BASE),
        ),
        (
            "malformed",
            GITHUB_ORIGIN,
            Some("../Issues"),
            Some(ORIGIN_BASE),
        ),
    ] {
        let root = fixture.home.join(name);
        repo(&root, "main");
        local_config(&root, "remote.origin.url", origin);
        if let Some(tracker) = tracker {
            local_config(&root, "herdr.issueTracker", tracker);
        }
        let pane = fixture.pane_at(&root);
        fixture.print(&pane, "base.txt\nrows ready\n");
        let plain = read(&fixture, &pane, false);
        let marked = read(&fixture, &pane, true);
        assert_eq!(plain["result"]["type"], "pane_read", "{plain}");
        assert_eq!(marked["result"]["type"], "pane_read", "{marked}");
        assert_base(&plain["result"]["read"], expected);
        assert_base(&marked["result"]["read"], expected);

        let file_id = &marked["result"]["read"]["files"][0]["id"];
        let open = fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":file_id}));
        assert_eq!(open["result"]["text"]["content"], "original\n", "{open}");
        assert_base(&open["result"], expected);

        let id = commits(&fixture, &pane)["landed"][0]["id"].clone();
        let card = card(&fixture, &pane, &id);
        assert_eq!(card["result"]["type"], "pane_commit", "{card}");
        assert_base(&card["result"], expected);
        assert!(card["result"].get("issue_repos").is_none(), "{card}");
    }
}

#[test]
fn issue_tracker_follows_the_pane_folder_and_the_opened_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("source");
    repo(&root, "main");
    local_config(&root, "herdr.issueTracker", TRACKER);
    let linked = fixture.home.join("linked");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );

    let outside = fixture.pane();
    let path = linked.join("base.txt");
    fixture.print(&outside, &format!("{}\nrows ready\n", path.display()));
    let outside_read = read(&fixture, &outside, true);
    assert_eq!(
        outside_read["result"]["type"], "pane_read",
        "{outside_read}"
    );
    assert_base(&outside_read["result"]["read"], None);
    let file_id = &outside_read["result"]["read"]["files"][0]["id"];
    let open = fixture.request(
        "pane.file.open",
        json!({"pane_id":outside,"file_id":file_id}),
    );
    assert_eq!(open["result"]["text"]["content"], "original\n", "{open}");
    assert_base(&open["result"], Some(TRACKER_BASE));

    let pane = fixture.pane_at(&linked);
    let result = read(&fixture, &pane, false);
    assert_eq!(result["result"]["type"], "pane_read", "{result}");
    assert_base(&result["result"]["read"], Some(TRACKER_BASE));
}

#[test]
fn issue_tracker_changes_refresh_a_cached_commit_file_preview() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    local_config(&root, "remote.origin.url", GITHUB_ORIGIN);
    let pane = fixture.pane_at(&root);
    let id = commits(&fixture, &pane)["landed"][0]["id"].clone();
    let files = complete(
        &fixture,
        "pane.commit.files",
        json!({"pane_id":pane,"id":id}),
    );
    let file_id = &files["result"]["files"][0]["id"];
    let open = || {
        until(|| {
            let reply =
                fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":file_id}));
            (reply["error"]["code"] != "file_busy").then_some(reply)
        })
    };
    let before = open();
    assert_eq!(
        before["result"]["text"]["content"], "original\n",
        "{before}"
    );
    assert_base(&before["result"], Some(ORIGIN_BASE));
    local_config(&root, "herdr.issueTracker", TRACKER);
    let after = open();
    assert_eq!(
        after["result"]["file"]["version"],
        before["result"]["file"]["version"]
    );
    assert_base(&after["result"], Some(TRACKER_BASE));
}
