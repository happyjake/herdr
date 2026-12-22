use super::*;
use std::os::unix::fs::MetadataExt as _;

fn index_snapshot(root: &Path) -> (Vec<u8>, u64, std::time::SystemTime) {
    let path = root.join(".git/index");
    let stat = path.metadata().unwrap();
    (
        fs::read(path).unwrap(),
        stat.ino(),
        stat.modified().unwrap(),
    )
}

fn touch(path: &Path, seconds: u64) {
    fs::File::open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
        .unwrap();
}

fn count(fixture: &NamedFileServer, pane: &str) -> Value {
    until(|| {
        let result = count_once(fixture, pane);
        (result["partial"] == false).then_some(result)
    })
}

fn count_once(fixture: &NamedFileServer, pane: &str) -> Value {
    let reply = count_reply(fixture, pane);
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_changes", "{reply}");
    result.clone()
}

fn count_reply(fixture: &NamedFileServer, pane: &str) -> Value {
    fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}))
}

fn hunks(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = fixture.request("pane.change.hunks", json!({"pane_id":pane,"id":id}));
        let result = &reply["result"];
        assert_eq!(result["type"], "pane_change_hunks", "{reply}");
        (result["pending"] != true).then(|| result.clone())
    })
}

#[test]
fn opening_a_rename_after_it_was_undone_reports_it_gone() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let text = "first\n".to_owned() + &"unchanged line\n".repeat(20);
    fs::write(root.join("base.txt"), &text).unwrap();
    commit(&root);
    git(&root, &["mv", "base.txt", "renamed.txt"]);
    fs::write(root.join("renamed.txt"), text.replacen("first", "edit", 1)).unwrap();
    git(&root, &["add", "--", "renamed.txt"]);
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let row = file(&report, "renamed.txt");
    assert_eq!(row["kind"], "renamed");
    git(&root, &["mv", "renamed.txt", "base.txt"]);
    let reply = open(&fixture, &pane, &row["id"]);
    assert_eq!(reply["error"]["code"], "change_gone", "{reply}");
}

#[test]
fn a_kept_patch_checks_index_only_changes() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("patch-index");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    assert_eq!(open(fixture, &pane, id)["result"]["kind"], "edited");
    git(&root, &["rm", "--cached", "-f", "base.txt"]);
    let answer = open(fixture, &pane, id);
    assert_eq!(answer["result"]["kind"], "deleted", "{answer}");
}

#[test]
fn a_kept_missing_patch_checks_for_new_edits() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("patch-gone");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    git(&root, &["checkout", "--", "base.txt"]);
    assert_eq!(open(fixture, &pane, id)["error"]["code"], "change_gone");
    fs::write(root.join("base.txt"), "new edit\n").unwrap();
    let answer = open(fixture, &pane, id);
    assert_eq!(answer["result"]["kind"], "edited", "{answer}");
}

#[test]
fn the_next_patch_tap_retries_a_git_failure() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("patch-failure");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let fault = root.join(".git/fail");
    fs::write(&fault, "").unwrap();
    let failed = open(fixture, &pane, id);
    assert_eq!(failed["error"]["code"], "git_failed", "{failed}");
    fs::remove_file(fault).unwrap();
    let recovered = open(fixture, &pane, id);
    assert_eq!(recovered["result"]["kind"], "edited", "{recovered}");
}

#[test]
fn a_failed_patch_reports_busy_when_no_checkout_slot_is_available() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("patch-failure");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let fault = root.join(".git/fail");
    fs::write(&fault, "").unwrap();
    let failed = open(fixture, &pane, id);
    assert_eq!(failed["error"]["code"], "git_failed", "{failed}");
    let checkouts: Vec<_> = (0..4).map(|n| stand_in.checkout(&n.to_string())).collect();
    for (root, pane) in &checkouts {
        fs::write(root.join(".git/stall"), "").unwrap();
        assert_eq!(count_once(fixture, pane)["partial"], true);
    }
    fs::remove_file(fault).unwrap();
    let reply = fixture.request("pane.change.open", json!({"pane_id":pane,"id":id}));
    assert_eq!(reply["error"]["code"], "changes_busy", "{reply}");
}

#[test]
fn a_kept_missing_link_patch_does_not_hide_a_new_link_spelling() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let link = root.join("link.txt");
    let set_target = |target| {
        if link.symlink_metadata().is_ok() {
            fs::remove_file(&link).unwrap();
        }
        std::os::unix::fs::symlink(target, &link).unwrap();
    };
    set_target("base.txt");
    commit(&root);
    set_target("./base.txt");
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let id = &file(&report, "link.txt")["id"];
    set_target("base.txt");
    assert_eq!(open(&fixture, &pane, id)["error"]["code"], "change_gone");
    set_target("./base.txt");
    let answer = open(&fixture, &pane, id);
    assert_eq!(answer["result"]["kind"], "edited", "{answer}");
}

#[test]
fn a_retargeted_link_patch_is_fresh_for_directories_and_missing_paths() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for folder in ["first-dir", "second-dir"] {
        fs::create_dir(root.join(folder)).unwrap();
    }
    let links = [
        ("folder-link.txt", "first-dir", "second-dir"),
        ("dangling-link.txt", "missing-first", "missing-second"),
    ];
    for (name, _, _) in links {
        std::os::unix::fs::symlink("base.txt", root.join(name)).unwrap();
    }
    commit(&root);
    let retarget = |name, target| {
        let link = root.join(name);
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(target, link).unwrap();
    };
    for (name, first, _) in links {
        retarget(name, first);
    }
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    for (name, first, second) in links {
        let id = &file(&report, name)["id"];
        let before = open(&fixture, &pane, id);
        assert!(before["result"]["patch"]
            .as_str()
            .unwrap()
            .contains(&format!("+{first}\n")));
        retarget(name, second);
        let after = open(&fixture, &pane, id);
        assert!(after["result"]["patch"]
            .as_str()
            .unwrap()
            .contains(&format!("+{second}\n")));
        assert_ne!(before["result"]["hash"], after["result"]["hash"]);
    }
}

#[test]
fn an_expired_patch_reports_busy_when_no_checkout_slot_is_available() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("patch");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    assert_eq!(open(fixture, &pane, id)["result"]["kind"], "edited");
    let checkouts: Vec<_> = (0..4).map(|n| stand_in.checkout(&n.to_string())).collect();
    for (root, pane) in &checkouts {
        fs::write(root.join(".git/stall"), "").unwrap();
        assert_eq!(count_once(fixture, pane)["partial"], true);
    }
    fs::write(root.join("base.txt"), "a different edit\n").unwrap();
    let reply = fixture.request("pane.change.open", json!({"pane_id":pane,"id":id}));
    assert_eq!(reply["error"]["code"], "changes_busy", "{reply}");
}

#[test]
fn file_taps_queue_behind_their_own_checkout_at_capacity() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let checkouts: Vec<_> = (0..4).map(|n| stand_in.checkout(&n.to_string())).collect();
    let (root, pane) = &checkouts[0];
    let report = listed(fixture, pane);
    let id = &file(&report, "base.txt")["id"];
    for (root, pane) in &checkouts[1..] {
        fs::write(root.join(".git/stall"), "").unwrap();
        assert_eq!(count_once(fixture, pane)["partial"], true);
    }
    thread::sleep(Duration::from_secs(2));
    let stall = root.join(".git/stall");
    fs::write(&stall, "").unwrap();
    assert_eq!(changes(fixture, pane)["retry_ms"], 500);
    let before = stand_in.calls().lines().count();
    for method in ["pane.change.open", "pane.change.hunks"] {
        let reply = fixture.request(method, json!({"pane_id":pane,"id":id}));
        assert_eq!(reply["result"]["pending"], true, "{reply}");
    }
    fs::remove_file(stall).unwrap();
    // Both operations must run without another tap.
    stand_in.child_matching(before, |line| line.contains(" -U3 "));
    stand_in.child_matching(before, |line| line.contains(" -U0 "));
}

#[test]
fn unmerged_content_equal_to_the_base_is_not_listed() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    git(&root, &["checkout", "-qb", "other"]);
    fs::write(root.join("base.txt"), "their version\n").unwrap();
    commit(&root);
    git(&root, &["checkout", "main"]);
    fs::write(root.join("base.txt"), "our version\n").unwrap();
    commit(&root);
    assert!(!git_command(&root)
        .args(["merge", "other"])
        .output()
        .unwrap()
        .status
        .success());
    git(&root, &["checkout", "--ours", "--", "base.txt"]);
    assert_eq!(git(&root, &["diff", "HEAD", "--", "base.txt"]), "");
    assert!(git(&root, &["status", "--porcelain"]).starts_with("UU "));
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    assert_eq!(report["total"], 0, "{report}");
}

#[test]
fn change_diffs_pin_prefixes_with_noprefix_configured() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("prefixes");
    git(&root, &["config", "--local", "diff.noprefix", "true"]);
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let patch = open(fixture, &pane, id);
    assert!(
        patch["result"]["patch"]
            .as_str()
            .unwrap()
            .starts_with("diff --git a/base.txt b/base.txt\n"),
        "{patch}"
    );
    let result = hunks(fixture, &pane, id);
    assert_eq!(result["total"], 1, "{result}");
    let calls = stand_in.calls();
    let command = calls.lines().find(|line| line.contains(" -U0 ")).unwrap();
    assert!(
        command.contains(" --src-prefix=a/ ") && command.contains(" --dst-prefix=b/ "),
        "{command}"
    );
}

#[test]
fn issue_links_use_the_first_origin_url() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for url in [
        "https://github.com/example/first",
        "https://github.com/example/second",
    ] {
        git(
            &root,
            &["config", "--local", "--add", "remote.origin.url", url],
        );
    }
    let pane = fixture.pane_at(&root);
    let base = until(|| {
        let reply = fixture.request(
            "pane.read",
            json!({"pane_id":pane,"source":"recent","lines":24}),
        );
        reply["result"]["read"]["issue_base"]
            .as_str()
            .map(str::to_owned)
    });
    assert_eq!(base, "https://github.com/example/first/issues/");
}

#[test]
fn a_kept_line_answer_withdraws_a_different_blame() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("line");
    fs::write(root.join("base.txt"), "committed line\nother line\n").unwrap();
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let version = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}))["result"]
        ["version"]
        .clone();
    let ask = |line| {
        fixture.request(
            "pane.line.change",
            json!({"pane_id":pane,"file_id":id,"line":line,"version":version}),
        )
    };
    until(|| (ask(1)["result"]["uncommitted"] == true).then_some(()));
    fs::write(root.join(".git/stall-blame"), "").unwrap();
    let before = stand_in.calls().lines().count();
    assert_eq!(ask(2)["result"]["pending"], true);
    let child = stand_in.child_matching(before, |line| line.contains(" blame "));
    assert!(alive(child));
    assert_eq!(ask(1)["result"]["uncommitted"], true);
    let deadline = Instant::now() + Duration::from_secs(2);
    while alive(child) {
        assert!(
            Instant::now() < deadline,
            "the superseded blame is still running"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_failed_blame_checks_whether_head_contains_the_path() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("blame-ignore");
    git(
        &root,
        &[
            "config",
            "--local",
            "blame.ignoreRevsFile",
            "missing-ignore-file",
        ],
    );
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let version = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}))["result"]
        ["version"]
        .clone();
    // HEAD holds the file, so the failure is Git's.
    until(|| {
        let reply = fixture.request(
            "pane.line.change",
            json!({"pane_id":pane,"file_id":id,"line":1,"version":version}),
        );
        assert!(reply["result"]["uncommitted"].is_null(), "{reply}");
        (reply["error"]["code"] == "git_failed").then_some(())
    });
    assert!(
        stand_in
            .calls()
            .lines()
            .any(|line| line.contains(" ls-tree ") && line.contains(" HEAD -- base.txt")),
        "no HEAD probe after the failed blame"
    );
}

#[test]
fn change_review_touched_entries_never_write_the_index_or_change_the_list() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    for method in ["count", "list", "patch", "hunks"] {
        let fixture = &stand_in.fixture;
        let (root, pane) = stand_in.checkout(method);
        for (path, contents) in [
            ("clean.txt", b"clean\n".as_slice()),
            ("clean.dat", b"clean\0binary"),
            ("staged.txt", b"before staging\n"),
        ] {
            fs::write(root.join(path), contents).unwrap();
        }
        commit(&root);
        fs::write(root.join("base.txt"), "real edit\n").unwrap();
        fs::write(root.join("staged.txt"), "staged edit\n").unwrap();
        git(&root, &["add", "--", "staged.txt"]);

        let previous = matches!(method, "patch" | "hunks").then(|| listed(fixture, &pane));
        let trace = root.join(".git/trace-index.jsonl");
        fs::write(root.join(".git/trace-index"), "").unwrap();
        for path in ["clean.txt", "clean.dat", "staged.txt"] {
            touch(&root.join(path), 1_700_000_000);
        }
        let before = index_snapshot(&root);
        let answer = match method {
            "count" => count(fixture, &pane),
            "list" => listed(fixture, &pane),
            "patch" => {
                let row = file(previous.as_ref().unwrap(), "staged.txt");
                let answer = open(fixture, &pane, &row["id"])["result"].clone();
                assert_eq!(answer["hash"], row["hash"], "{answer}");
                assert!(answer["patch"].as_str().unwrap().contains("+staged edit\n"));
                answer
            }
            "hunks" => {
                let row = file(previous.as_ref().unwrap(), "staged.txt");
                let answer = hunks(fixture, &pane, &row["id"]);
                assert_eq!(answer["hash"], row["hash"], "{answer}");
                assert_eq!(answer["total"], 1);
                answer
            }
            _ => unreachable!(),
        };
        let after = index_snapshot(&root);
        assert!(after.0 == before.0, "{method} changed index bytes");
        assert_eq!(after.1, before.1, "{method} replaced the index");
        assert_eq!(after.2, before.2, "{method} changed the index mtime");
        assert!(!root.join(".git/index.lock").exists(), "{method}");
        let events = fs::read_to_string(trace).unwrap();
        assert!(
            !events.contains("do_write_index"),
            "{method} wrote the index"
        );
        if matches!(method, "count" | "list") {
            assert_eq!(answer["total"], 2, "{method}: {answer}");
        }
        if method == "list" {
            let rows = answer["files"].as_array().unwrap();
            assert_eq!(
                rows.iter()
                    .map(|row| row["path"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["base.txt", "staged.txt"]
            );
            assert!(file(&answer, "staged.txt")["hash"].is_string());
        }
    }
}

fn edit_twice(root: &Path) {
    fs::write(root.join("base.txt"), "first\nkeep\nkeep\nkeep\nlast\n").unwrap();
    commit(root);
    fs::write(
        root.join("base.txt"),
        "first edited\nkeep\nkeep\nkeep\nlast\n",
    )
    .unwrap();
    git(root, &["add", "--", "base.txt"]);
    fs::write(
        root.join("base.txt"),
        "first edited\nkeep\nkeep\nkeep\nlast edited\n",
    )
    .unwrap();
}

#[test]
fn change_review_kept_file_answers_follow_the_newest_change_list() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    edit_twice(&root);
    let pane = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    let row = file(&list, "base.txt");
    let id = &row["id"];
    let previous = hunks(&fixture, &pane, id);
    assert_eq!(previous["total"], 2);
    let patch = open(&fixture, &pane, id);
    assert_eq!(previous["hash"], patch["result"]["hash"]);
    let stat = || {
        fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}))["result"]["version"]
            .clone()
    };
    let version = stat();

    git(&root, &["commit", "-qm", "commit staged line"]);
    assert_eq!(stat(), version, "the working file was not touched");
    let changed = list_when(&fixture, &pane, |list| file(list, "base.txt")["added"] == 1);
    let new_hash = &file(&changed, "base.txt")["hash"];
    assert!(new_hash.is_string());
    assert_ne!(*new_hash, previous["hash"]);
    for (method, kind) in [
        ("pane.change.hunks", "pane_change_hunks"),
        ("pane.change.open", "pane_change"),
    ] {
        let reply = fixture.request(method, json!({"pane_id":pane,"id":id}));
        let result = &reply["result"];
        assert_eq!(result["type"], kind, "{reply}");
        if result["pending"] != true {
            assert_eq!(&result["hash"], new_hash, "{reply}");
            if method == "pane.change.hunks" {
                assert_eq!(result["total"], 1, "{reply}");
                assert_eq!(result["hunks"][0]["new_start"], 5);
            } else {
                assert!(!result["patch"]
                    .as_str()
                    .unwrap()
                    .contains("+first edited\n"));
            }
        }
    }

    // Seed the kept one-line answer, then commit the remaining edit without
    // first refreshing the list or changing the working file.
    assert_eq!(hunks(&fixture, &pane, id)["hash"], *new_hash);
    git(&root, &["add", "--", "base.txt"]);
    git(&root, &["commit", "-qm", "commit the remaining edit"]);
    assert_eq!(stat(), version);
    let params = json!({"pane_id":pane,"id":id});
    let reply = fixture.request("pane.change.hunks", params.clone());
    let after_commit = if reply["result"]["pending"] == true {
        until(|| {
            let reply = fixture.request("pane.change.hunks", params.clone());
            (reply["result"]["pending"] != true).then_some(reply)
        })
    } else {
        reply
    };
    assert_eq!(
        after_commit["error"]["code"], "change_gone",
        "{after_commit}"
    );
}

#[test]
fn change_review_hunks_wait_for_validation_after_an_index_only_change() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let params = json!({"pane_id":pane,"id":id});
    let in_flight = root.join(".git/stall-hunks");
    let stall = root.join(".git/stall-hunks-retry");
    fs::write(&in_flight, "").unwrap();
    fs::write(&stall, "").unwrap();
    let offset = stand_in.calls().lines().count();
    let reply = fixture.request("pane.change.hunks", params.clone());
    assert_eq!(reply["result"]["pending"], true, "{reply}");
    let child = stand_in.child_matching(offset, |line| line.contains(" -U0 "));
    until(|| root.join(".git/hunks-printed").exists().then_some(()));
    fs::remove_file(in_flight).unwrap();
    until(|| (!alive(child)).then_some(()));
    let stat = || {
        fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}))["result"]["version"]
            .clone()
    };
    let version = stat();
    git(&root, &["rm", "--cached", "--", "base.txt"]);
    assert_eq!(stat(), version, "the working file was not touched");

    let reply = fixture.request("pane.change.hunks", params.clone());
    assert_eq!(reply["result"]["pending"], true, "{reply}");
    assert_eq!(reply["result"]["retry_ms"], 500);
    fs::remove_file(stall).unwrap();
    let checked = hunks(fixture, &pane, id);
    assert_eq!(checked["kind"], "deleted", "{checked}");
    assert_eq!(checked["whole"], true);
    assert_ne!(checked["hash"], file(&report, "base.txt")["hash"]);
}

#[test]
fn change_review_ready_hunks_wait_for_a_new_check_on_the_next_read() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    let report = listed(fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let first = hunks(fixture, &pane, id);
    let stall = root.join(".git/stall-hunks-retry");
    fs::write(&stall, "").unwrap();
    let reply = fixture.request("pane.change.hunks", json!({"pane_id":pane,"id":id}));
    assert_eq!(reply["result"]["pending"], true, "{reply}");
    fs::remove_file(stall).unwrap();
    assert_eq!(hunks(fixture, &pane, id), first);
}

fn commands(stand_in: &StandIn) -> Vec<String> {
    stand_in
        .calls()
        .lines()
        .filter(|line| line.contains("--no-optional-locks"))
        .map(str::to_owned)
        .collect()
}

fn job_commands(calls: &[String]) -> &[String] {
    let second = calls
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.contains("--git-common-dir --git-path objects"))
        .map_or(calls.len(), |(i, _)| i);
    &calls[..second]
}

#[test]
fn change_review_kept_list_limits_taps_and_reuses_working_ids() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join("second.txt"), "original second\n").unwrap();
    commit(&root);
    fs::write(root.join("base.txt"), "working change\n").unwrap();
    fs::write(root.join("second.txt"), "second working change\n").unwrap();
    let report = listed(fixture, &pane);
    assert_eq!(report["total"], 2);
    assert!(file(&report, "base.txt")["hash"].is_string());
    for (method, path, flag) in [
        ("pane.change.hunks", "base.txt", "-U0"),
        ("pane.change.open", "second.txt", "-U3"),
    ] {
        let before = commands(&stand_in).len();
        let id = &file(&report, path)["id"];
        let result = until(|| {
            let reply = fixture.request(method, json!({"pane_id":pane,"id":id}));
            assert!(reply["result"].is_object(), "{reply}");
            (reply["result"]["pending"] != true).then(|| reply["result"].clone())
        });
        assert_eq!(result["hash"], file(&report, path)["hash"]);
        let calls = commands(&stand_in);
        let job = job_commands(&calls[before..]);
        assert_eq!(job.len(), 2, "{method}: {job:#?}");
        assert!(
            job[0].contains("--git-common-dir --git-path objects"),
            "{job:#?}"
        );
        assert!(job[1].contains(&format!(" {flag} ")), "{job:#?}");
        thread::sleep(Duration::from_millis(350));
    }

    thread::sleep(Duration::from_secs(2));
    let before = commands(&stand_in).len();
    let ordinal = stand_in.calls().lines().count();
    assert_eq!(changes(fixture, &pane)["total"], 2);
    let refresh = stand_in.child_matching(ordinal, |line| line.contains(" --numstat "));
    until(|| (!alive(refresh)).then_some(()));
    // Queue a file job behind the refresh. Its layout probe marks the end
    // of the refresh, even on a host that pauses between Git commands.
    let _ = hunks(fixture, &pane, &file(&report, "second.txt")["id"]);
    until(|| {
        let calls = commands(&stand_in);
        (calls[before..]
            .iter()
            .filter(|line| line.contains("--git-common-dir --git-path objects"))
            .count()
            >= 2)
            .then_some(())
    });
    let calls = commands(&stand_in);
    let refresh = job_commands(&calls[before..]);
    assert!(
        refresh.iter().any(|line| line.contains(" --numstat ")),
        "{refresh:#?}"
    );
    assert!(
        !refresh.iter().any(|line| line.contains(" --patch ")),
        "{refresh:#?}"
    );
}

#[test]
fn change_review_tap_uses_new_base_before_the_list_refreshes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    edit_twice(&root);
    let pane = fixture.pane_at(&root);
    let previous = listed(&fixture, &pane);
    let id = &file(&previous, "base.txt")["id"];
    git(&root, &["commit", "-qm", "advance comparison base"]);

    let marks = hunks(&fixture, &pane, id);
    let patch = open(&fixture, &pane, id);
    assert_eq!(marks["hunks"].as_array().unwrap().len(), 1, "{marks}");
    assert_eq!(marks["hunks"][0]["new_start"], 5);
    assert!(!patch["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+first edited\n"));
    assert_eq!(marks["hash"], patch["result"]["hash"]);
    let next = list_when(&fixture, &pane, |list| file(list, "base.txt")["added"] == 1);
    assert_eq!(file(&next, "base.txt")["hash"], marks["hash"]);
}

#[test]
fn change_review_addition_hash_survives_staging_and_committing() {
    use std::os::unix::fs::PermissionsExt as _;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    git(&root, &["switch", "-qc", "topic"]);
    let path = root.join("addition.txt");
    fs::write(&path, "same contents\n").unwrap();
    let pane = fixture.pane_at(&root);
    let initial = listed(&fixture, &pane);
    let hash = file(&initial, "addition.txt")["hash"].clone();
    assert!(hash.is_string(), "{initial}");
    let id = &file(&initial, "addition.txt")["id"];
    assert_eq!(hunks(&fixture, &pane, id)["hash"], hash);
    assert_eq!(open(&fixture, &pane, id)["result"]["hash"], hash);

    git(&root, &["add", "--", "addition.txt"]);
    let staged = list_when(&fixture, &pane, |reply| {
        file(reply, "addition.txt")["untracked"] != true
    });
    assert_eq!(file(&staged, "addition.txt")["hash"], hash, "{staged}");
    git(&root, &["commit", "-qm", "add file on branch"]);
    let committed = list_when(&fixture, &pane, |reply| {
        file(reply, "addition.txt")["uncommitted"] == false
    });
    assert_eq!(
        file(&committed, "addition.txt")["hash"],
        hash,
        "{committed}"
    );

    fs::write(&path, "different contents\n").unwrap();
    let edit = list_when(&fixture, &pane, |reply| {
        let new_hash = &file(reply, "addition.txt")["hash"];
        new_hash.is_string() && *new_hash != hash
    });
    let edit_hash = &file(&edit, "addition.txt")["hash"];
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let mode = list_when(&fixture, &pane, |reply| {
        let new_hash = &file(reply, "addition.txt")["hash"];
        new_hash.is_string() && new_hash != edit_hash
    });
    assert_ne!(file(&mode, "addition.txt")["hash"], hash);
}

#[test]
fn change_review_first_retry_after_a_save_gets_fresh_hunks() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    let list = listed(fixture, &pane);
    let id = &file(&list, "base.txt")["id"];
    let stall = root.join(".git/stall-hunks");
    fs::write(&stall, "").unwrap();
    let params = json!({"pane_id":pane,"id":id});
    let first = fixture.request("pane.change.hunks", params.clone());
    assert_eq!(first["result"]["pending"], true, "{first}");
    assert_eq!(first["result"]["retry_ms"], 500, "{first}");
    until(|| root.join(".git/hunks-printed").exists().then_some(()));
    fs::write(root.join("base.txt"), "saved\nwith another line\n").unwrap();
    fs::remove_file(stall).unwrap();
    thread::sleep(Duration::from_millis(500));

    let ready = fixture.request("pane.change.hunks", params);
    let result = &ready["result"];
    assert_eq!(result["type"], "pane_change_hunks", "{ready}");
    assert!(result.get("pending").is_none(), "{ready}");
    assert_eq!(result["hunks"][0]["new_lines"], 2, "{ready}");
}

#[test]
fn change_review_one_count_finishes_when_git_takes_seven_seconds() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("slow-count");
    fs::write(root.join(".git/delay"), "7").unwrap();
    let first = count_once(&stand_in.fixture, &pane);
    assert_eq!(first["partial"], true, "{first}");

    thread::sleep(Duration::from_secs(8));
    let next = count_once(&stand_in.fixture, &pane);
    assert_eq!(next["partial"], false, "{next}");
    assert_eq!(next["total"], 1, "{next}");
    assert!(next["took_ms"].as_u64().unwrap() >= 7_000, "{next}");
}

#[test]
fn change_review_slow_count_finishes_when_another_requesting_pane_stays_open() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let (root, pane) = stand_in.checkout("closing-pane");
    let next_pane = fixture.pane_at(&root);
    fs::write(root.join(".git/delay"), "7").unwrap();
    assert_eq!(count_once(fixture, &pane)["partial"], true);
    assert_eq!(count_once(fixture, &next_pane)["partial"], true);
    let closed = fixture.request("pane.close", json!({"pane_id":pane}));
    assert_eq!(closed["result"]["type"], "ok", "{closed}");

    thread::sleep(Duration::from_secs(8));
    let next = count_once(fixture, &next_pane);
    assert_eq!(next["partial"], false, "{next}");
    assert_eq!(next["total"], 1, "{next}");
    assert!(next["took_ms"].as_u64().unwrap() >= 7_000, "{next}");
}

#[test]
fn change_review_slow_count_refresh_is_kept_between_fifteen_second_polls() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("slow-refresh");
    let original = count(&stand_in.fixture, &pane);
    assert_eq!(original["total"], 1);
    // Let the kept count age enough to start a refresh.
    thread::sleep(Duration::from_secs(2));
    fs::write(root.join("added.txt"), "second change\n").unwrap();
    fs::write(root.join(".git/delay"), "7").unwrap();
    let old = count_once(&stand_in.fixture, &pane);
    assert_eq!(old["partial"], false, "{old}");
    assert_eq!(old["total"], 1, "{old}");
    assert_eq!(old["retry_ms"], 500, "{old}");

    thread::sleep(Duration::from_secs(15));
    let next = count_once(&stand_in.fixture, &pane);
    assert_eq!(next["partial"], false, "{next}");
    assert_eq!(next["total"], 2, "{next}");
    assert!(next["took_ms"].as_u64().unwrap() >= 7_000, "{next}");
    assert_eq!(next["retry_ms"], 500, "{next}");
}

#[test]
fn change_review_closed_panes_free_all_four_count_slots() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let checkouts: Vec<_> = (0..5).map(|n| stand_in.checkout(&n.to_string())).collect();
    let children: Vec<_> = checkouts[..4]
        .iter()
        .map(|(root, pane)| {
            fs::write(root.join(".git/stall"), "").unwrap();
            let after = stand_in.calls().lines().count();
            assert_eq!(count_once(fixture, pane)["partial"], true);
            let child = stand_in.child(after);
            assert!(alive(child));
            child
        })
        .collect();
    for (_, pane) in &checkouts[..4] {
        let closed = fixture.request("pane.close", json!({"pane_id":pane}));
        assert_eq!(closed["result"]["type"], "ok", "{closed}");
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let pane = &checkouts[4].1;
    loop {
        let reply = count_reply(fixture, pane);
        assert!(
            Instant::now() < deadline,
            "live checkout did not get a count within 3 seconds of closing the four panes: {reply}"
        );
        if reply["result"]["partial"] == false {
            assert_eq!(reply["result"]["total"], 1, "{reply}");
            assert!(children.into_iter().all(|child| !alive(child)));
            break;
        }
        assert!(
            reply["error"]["code"] == "changes_busy" || reply["result"]["partial"] == true,
            "{reply}"
        );
        thread::sleep(Duration::from_millis(35));
    }
}

#[test]
fn change_review_silent_hunks_releases_the_checkout_for_a_count() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let (root, pane) = stand_in.checkout("one");
    let list = listed(fixture, &pane);
    let id = &file(&list, "base.txt")["id"];
    fs::write(root.join(".git/stall-hunks-retry"), "").unwrap();
    let after = stand_in.calls().lines().count();
    let start = Instant::now();
    let first = fixture.request("pane.change.hunks", json!({"pane_id":pane,"id":id}));
    assert_eq!(first["result"]["pending"], true, "{first}");
    let child = stand_in.child_matching(after, |line| line.contains(" -U0 "));
    assert!(alive(child));
    while alive(child) {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "silent hunks Git child was still alive after 8 seconds"
        );
        thread::sleep(Duration::from_millis(35));
    }
    assert!(start.elapsed() >= Duration::from_secs(5));

    fs::write(root.join("added.txt"), "second change\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let reply = count_once(fixture, &pane);
        assert!(Instant::now() < deadline, "live count was blocked: {reply}");
        if reply["partial"] == false && reply["total"] == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(35));
    }
}

#[test]
fn change_review_stuck_git_is_reaped_after_its_kind_specific_lease() {
    struct Trial {
        kind: &'static str,
        start: Instant,
        child: i32,
        window: std::ops::Range<Duration>,
        reaped: Option<Duration>,
    }

    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let list_checkout = stand_in.checkout("list");
    let count_checkout = stand_in.checkout("count");
    let shared_checkout = stand_in.checkout("shared");
    let mut trials = Vec::new();
    for (kind, (root, pane), min, max) in [
        ("list", &list_checkout, 5, 8),
        ("count", &count_checkout, 18, 22),
        ("list shared with a count", &shared_checkout, 18, 22),
    ] {
        fs::write(root.join(".git/stall"), "").unwrap();
        let after = stand_in.calls().lines().count();
        let start = Instant::now();
        let first = if kind == "count" {
            count_once(fixture, pane)
        } else {
            changes(fixture, pane)
        };
        assert_eq!(first["partial"], true, "{first}");
        let child = stand_in.child(after);
        assert!(alive(child));
        let start = if root == &shared_checkout.0 {
            let count_start = Instant::now();
            assert_eq!(count_once(fixture, pane)["partial"], true);
            assert_eq!(changes(fixture, pane)["partial"], true);
            assert!(alive(child));
            // Both requests joined the same stalled command.
            assert_eq!(stand_in.calls().lines().count(), after + 1);
            count_start
        } else {
            start
        };
        trials.push(Trial {
            kind,
            start,
            child,
            window: Duration::from_secs(min)..Duration::from_secs(max),
            reaped: None,
        });
    }

    // Observe independent checkouts together so the long leases run in parallel.
    let deadline = Instant::now() + Duration::from_secs(23);
    while trials.iter().any(|trial| trial.reaped.is_none()) {
        assert!(
            Instant::now() < deadline,
            "expired Git child was not reaped"
        );
        for trial in &mut trials {
            if trial.reaped.is_none() && !alive(trial.child) {
                trial.reaped = Some(trial.start.elapsed());
            }
        }
        thread::sleep(Duration::from_millis(35));
    }
    for Trial {
        kind,
        window,
        reaped,
        ..
    } in trials
    {
        let elapsed = reaped.unwrap();
        assert!(
            window.contains(&elapsed),
            "{kind} Git child was reaped after {elapsed:?}, expected {window:?}"
        );
    }
    let (root, pane) = list_checkout;
    fs::remove_file(root.join(".git/stall")).unwrap();
    list_when(fixture, &pane, |reply| reply["total"] == 1);
}
