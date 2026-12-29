use super::checkouts::{base, card, commits, complete, lane_calls, stand_in};
use super::*;

const GITHUB_ORIGIN: &str = "https://github.com/Fixture/Source.git";
const ORIGIN_BASE: &str = "https://github.com/Fixture/Source/issues/";
const TRACKER: &str = "Board-Owner/Issues_Repo.git";
const TRACKER_BASE: &str = "https://github.com/Board-Owner/Issues_Repo/issues/";
const POLL_INTERVAL: Duration = Duration::from_millis(1100);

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

fn read_with_base(
    fixture: &NamedFileServer,
    pane: &str,
    named_files: bool,
    expected: Option<&str>,
) -> Value {
    if expected.is_some() {
        until(|| {
            let reply = read(fixture, pane, named_files);
            reply["result"]["read"]
                .get("issue_base")
                .is_some()
                .then_some(reply)
        })
    } else {
        read(fixture, pane, named_files)
    }
}

#[test]
fn checkout_issue_tracker_is_used_by_read_open_and_card() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    for (name, origin, trackers, expected) in [
        ("origin", GITHUB_ORIGIN, &[][..], Some(ORIGIN_BASE)),
        ("override", GITHUB_ORIGIN, &[TRACKER], Some(TRACKER_BASE)),
        ("absent", "https://example.invalid/team/source", &[], None),
        (
            "local",
            "https://example.invalid/team/source",
            &[TRACKER],
            Some(TRACKER_BASE),
        ),
        (
            "malformed",
            GITHUB_ORIGIN,
            &["../Issues"],
            Some(ORIGIN_BASE),
        ),
        (
            "duplicate",
            GITHUB_ORIGIN,
            &["First/Board", "Second/Board"],
            Some(ORIGIN_BASE),
        ),
    ] {
        let root = fixture.home.join(name);
        repo(&root, "main");
        local_config(&root, "remote.origin.url", origin);
        for tracker in trackers {
            git(
                &root,
                &["config", "--local", "--add", "herdr.issueTracker", tracker],
            );
        }
        let pane = fixture.pane_at(&root);
        fixture.print(&pane, "base.txt\nrows ready\n");
        let plain = read_with_base(&fixture, &pane, false, expected);
        let marked = read_with_base(&fixture, &pane, true, expected);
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
        assert_base(&read(&fixture, &pane, false)["result"]["read"], expected);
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
    let open = until(|| {
        let reply = fixture.request(
            "pane.file.open",
            json!({"pane_id":outside,"file_id":file_id}),
        );
        assert_eq!(reply["result"]["text"]["content"], "original\n", "{reply}");
        reply["result"].get("issue_base").is_some().then_some(reply)
    });
    assert_eq!(open["result"]["text"]["content"], "original\n", "{open}");
    assert_base(&open["result"], Some(TRACKER_BASE));

    let pane = fixture.pane_at(&linked);
    let result = read_with_base(&fixture, &pane, false, Some(TRACKER_BASE));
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

#[test]
fn issue_tracker_survives_normal_polling_intervals() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    local_config(&root, "herdr.issueTracker", TRACKER);
    let pane = fixture.pane_at(&root);

    let first = read(&fixture, &pane, false);
    assert_eq!(first["result"]["type"], "pane_read", "{first}");
    assert_base(&first["result"]["read"], None);
    let trackers: Vec<_> = (0..8)
        .map(|_| {
            thread::sleep(POLL_INTERVAL);
            let reply = read(&fixture, &pane, false);
            assert_eq!(reply["result"]["type"], "pane_read", "{reply}");
            reply["result"]["read"].get("issue_base").cloned()
        })
        .collect();
    assert_eq!(trackers, vec![Some(json!(TRACKER_BASE)); 8]);
}

#[test]
fn polling_reads_share_a_stalled_issue_tracker_lookup() {
    let _lock = test_lock();
    let probe = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &probe.fixture;
    let root = fixture.home.join("repo");
    repo(&root, "main");
    local_config(&root, "remote.origin.url", GITHUB_ORIGIN);
    let pane = fixture.pane_at(&root);
    let stall = root.join(".git/stall-origin");
    fs::write(&stall, "").unwrap();
    let origin_reads = || {
        lane_calls(&probe)
            .iter()
            .filter(|call| call.ends_with(" --get-all remote.origin.url"))
            .count()
    };

    let start = Instant::now();
    let first = read(fixture, &pane, false);
    assert!(start.elapsed() < Duration::from_millis(200), "{first}");
    assert_eq!(first["result"]["type"], "pane_read", "{first}");
    assert_base(&first["result"]["read"], None);
    until(|| (origin_reads() == 1).then_some(()));
    for _ in 1..20 {
        thread::sleep(Duration::from_millis(15));
        let reply = read(fixture, &pane, false);
        assert_eq!(reply["result"]["type"], "pane_read", "{reply}");
        assert_base(&reply["result"]["read"], None);
    }
    assert_eq!(origin_reads(), 1);
    fs::remove_file(stall).unwrap();
    let healed = until(|| {
        let reply = read(fixture, &pane, false);
        reply["result"]["read"]
            .get("issue_base")
            .is_some()
            .then_some(reply)
    });
    assert_base(&healed["result"]["read"], Some(ORIGIN_BASE));
    assert_eq!(origin_reads(), 1);
}

#[test]
fn issue_tracker_refresh_detects_a_new_nested_checkout() {
    checkout_created_in_pane_folder(Some(ORIGIN_BASE));
}

#[test]
fn issue_tracker_refresh_detects_a_checkout_in_a_previously_plain_folder() {
    checkout_created_in_pane_folder(None);
}

fn checkout_created_in_pane_folder(previous: Option<&str>) {
    let _lock = test_lock();
    let probe = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &probe.fixture;
    let parent = fixture.home.join("parent");
    if previous.is_some() {
        repo(&parent, "main");
        local_config(&parent, "remote.origin.url", GITHUB_ORIGIN);
    }
    let folder = parent.join("nested");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("note.txt"), "note\n").unwrap();
    let pane = fixture.pane_at(&folder);
    fixture.print(&pane, "note.txt\nrows ready\n");
    let before = read_with_base(fixture, &pane, true, previous);
    assert_base(&before["result"]["read"], previous);
    let id = &before["result"]["read"]["files"][0]["id"];
    let opened = fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":id}));
    assert_eq!(opened["result"]["text"]["content"], "note\n", "{opened}");
    assert_base(&opened["result"], previous);

    git(&folder, &["init", "-q", "-b", "main"]);
    local_config(&folder, "herdr.issueTracker", TRACKER);
    // Keep the new lookup in flight through the second poll.
    let delay = base(&probe).join("delay-every");
    fs::write(&delay, "1.5").unwrap();
    let before = lane_calls(&probe).len();
    thread::sleep(POLL_INTERVAL);
    let refreshing = read(fixture, &pane, false);
    assert_eq!(refreshing["result"]["type"], "pane_read", "{refreshing}");
    assert_base(&refreshing["result"]["read"], previous);

    thread::sleep(POLL_INTERVAL);
    assert!(
        lane_calls(&probe)[before..]
            .iter()
            .any(|call| call.ends_with(" --get-all herdr.issueTracker")),
        "the first poll did not start a tracker refresh"
    );
    let awaiting = read(fixture, &pane, false);
    assert_eq!(awaiting["result"]["type"], "pane_read", "{awaiting}");
    let tracker = awaiting["result"]["read"].get("issue_base");
    assert!(
        tracker.is_none() || tracker == Some(&json!(TRACKER_BASE)),
        "{awaiting}"
    );

    fs::remove_file(delay).unwrap();
    thread::sleep(POLL_INTERVAL);
    let refreshed = read(fixture, &pane, false);
    assert_eq!(refreshed["result"]["type"], "pane_read", "{refreshed}");
    assert_base(&refreshed["result"]["read"], Some(TRACKER_BASE));
    let opened = fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":id}));
    assert_eq!(opened["result"]["text"]["content"], "note\n", "{opened}");
    assert_base(&opened["result"], Some(TRACKER_BASE));
}

#[test]
fn commit_file_open_rejects_a_pane_closed_during_tracker_lookup() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    let _lock = test_lock();
    let probe = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &probe.fixture;
    let root = fixture.home.join("repo");
    repo(&root, "main");
    fixture.pane();
    let stall = root.join(".git/stall-origin");
    for attempt in 0..4 {
        local_config(&root, "remote.origin.url", GITHUB_ORIGIN);
        let pane = fixture.pane_at(&root);
        let id = commits(fixture, &pane)["landed"][0]["id"].clone();
        let files = complete(
            fixture,
            "pane.commit.files",
            json!({"pane_id":pane,"id":id}),
        );
        let file_id = &files["result"]["files"][0]["id"];
        let params = json!({"pane_id":pane,"file_id":file_id});
        until(|| {
            let warm = fixture.request("pane.file.open", params.clone());
            assert_eq!(warm["result"]["text"]["content"], "original\n", "{warm}");
            (warm["result"]["issue_base"] == ORIGIN_BASE).then_some(())
        });

        local_config(
            &root,
            "remote.origin.url",
            &format!("https://github.com/Fixture/Updated-{attempt}.git"),
        );
        fs::write(&stall, "").unwrap();
        let offset = lane_calls(&probe).len();
        let mut socket =
            UnixStream::connect(&fixture.server.as_ref().unwrap().socket_path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(socket, "{}", request("pane.file.open", params)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !lane_calls(&probe)[offset..]
            .iter()
            .any(|call| call.ends_with(" --get-all remote.origin.url"))
        {
            assert!(Instant::now() < deadline, "origin lookup did not start");
            thread::sleep(Duration::from_millis(2));
        }
        let closed = fixture.request("pane.close", json!({"pane_id":pane}));
        assert_eq!(closed["result"]["type"], "ok", "{closed}");
        fs::remove_file(&stall).unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        if reply["error"]["code"] == "pane_not_found" {
            assert!(reply.get("result").is_none(), "{reply}");
            return;
        }
        // The optional lookup can time out before the close is processed.
        assert_eq!(reply["result"]["type"], "pane_file", "{reply}");
        assert!(reply["result"].get("issue_base").is_none(), "{reply}");
    }
    panic!("the optional tracker lookup finished before every close");
}

#[test]
fn a_delayed_tracker_keeps_a_cached_commit_file_preview_available() {
    let _lock = test_lock();
    let probe = stand_in(&[
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
        ("HERDR_TEST_COMMIT_STALL_PREVIEW", "1"),
    ]);
    let fixture = &probe.fixture;
    let root = fixture.home.join("repo");
    repo(&root, "main");
    local_config(&root, "remote.origin.url", GITHUB_ORIGIN);
    let pane = fixture.pane_at(&root);
    let id = commits(fixture, &pane)["landed"][0]["id"].clone();
    let files = complete(
        fixture,
        "pane.commit.files",
        json!({"pane_id":pane,"id":id}),
    );
    let file_id = &files["result"]["files"][0]["id"];
    let open = || fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":file_id}));
    let stall = root.join(".git/stall-origin");
    fs::write(&stall, "").unwrap();
    assert_base(&read(fixture, &pane, false)["result"]["read"], None);
    until(|| {
        lane_calls(&probe)
            .iter()
            .any(|call| call.ends_with(" --get-all remote.origin.url"))
            .then_some(())
    });
    let cold = open();
    assert_eq!(cold["result"]["text"]["content"], "original\n", "{cold}");
    assert_base(&cold["result"], None);
    fs::remove_file(stall).unwrap();
    let original = until(|| {
        let reply = open();
        assert_eq!(reply["result"]["type"], "pane_file", "{reply}");
        reply["result"].get("issue_base").is_some().then_some(reply)
    });
    assert_eq!(
        original["result"]["text"]["content"], "original\n",
        "{original}"
    );
    assert_base(&original["result"], Some(ORIGIN_BASE));

    local_config(
        &root,
        "remote.origin.url",
        "https://github.com/Fixture/Updated.git",
    );
    let delay = base(&probe).join("delay-every");
    fs::write(&delay, "0.1").unwrap();
    let reply = open();
    assert_eq!(reply["result"]["text"]["content"], "original\n", "{reply}");
    assert_eq!(
        reply["result"]["file"]["version"],
        original["result"]["file"]["version"]
    );
    assert_base(&reply["result"], None);
    fs::remove_file(delay).unwrap();
    let updated = until(|| {
        let reply = open();
        assert_eq!(reply["result"]["type"], "pane_file", "{reply}");
        reply["result"].get("issue_base").is_some().then_some(reply)
    });
    assert_base(
        &updated["result"],
        Some("https://github.com/Fixture/Updated/issues/"),
    );
    #[cfg(debug_assertions)]
    {
        let renders = fs::read_to_string(base(&probe).join("preview-renders")).unwrap();
        assert_eq!(renders.lines().count(), 1, "{renders}");
    }
}

#[test]
fn pane_authority_shares_external_trackers_and_keeps_commit_previews_scoped() {
    let _lock = test_lock();
    let f = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")],
    );
    let root = f.home.parent().unwrap().join("project");
    repo(&root, "main");
    local_config(&root, "herdr.issueTracker", TRACKER);
    let pane = f.pane_at(&root);
    let second = f.pane_at(&root);
    read_with_base(&f, &pane, true, Some(TRACKER_BASE));
    assert_base(
        &read(&f, &second, true)["result"]["read"],
        Some(TRACKER_BASE),
    );
    assert_base(
        &read(&f, &pane, false)["result"]["read"],
        Some(TRACKER_BASE),
    );
    let id = commits(&f, &pane)["landed"][0]["id"].clone();
    let files = complete(&f, "pane.commit.files", json!({"pane_id":pane,"id":id}));
    let file = &files["result"]["files"][0]["id"];
    let reply = until(|| {
        let response = f.request("pane.file.open", json!({"pane_id":pane,"file_id":file}));
        (response["error"]["code"] != "file_busy").then_some(response)
    });
    assert_base(&reply["result"], Some(TRACKER_BASE));
}
