//! A file's past while Git fails, refs move, or the disk holds something else.
use super::super::checkouts::base;
use super::*;

/// Asks until the reply is not pending or partial, for at most 8 s.
fn answered(fixture: &NamedFileServer, method: &str, params: Value) -> Value {
    until(|| {
        let reply = fixture.request(method, params.clone());
        let result = &reply["result"];
        (result["pending"] != true && result["partial"] != true).then_some(reply)
    })
}

#[test]
fn a_blame_git_cannot_run_is_a_git_failure_and_not_an_uncommitted_line() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::write(root.join("new.txt"), "new\n").unwrap();
    git(
        &root,
        &["config", "--local", "blame.ignoreRevsFile", "absent-list"],
    );
    let list = listed(fixture, &pane);
    let id = found(fixture, &pane, "story.txt");
    let reply = line_change(fixture, &pane, &id, 3);
    assert_eq!(code(&reply), "git_failed", "{reply}");
    // Git holds no commit for a file it does not track, whatever else fails.
    let reply = line_change(fixture, &pane, &file(&list, "new.txt")["id"], 1);
    assert_eq!(reply["result"]["uncommitted"], true, "{reply}");
}

#[test]
fn a_line_of_a_file_where_head_holds_a_folder_is_not_committed_yet() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::create_dir(root.join("tool")).unwrap();
    fs::write(root.join("tool/part.txt"), "part\n").unwrap();
    commit_all(&root, "add a folder");
    fs::remove_dir_all(root.join("tool")).unwrap();
    fs::write(root.join("tool"), "a file now\n").unwrap();
    let id = file(&listed(fixture, &pane), "tool")["id"].clone();
    let reply = line_change(fixture, &pane, &id, 1);
    assert_eq!(reply["result"]["uncommitted"], true, "{reply}");
}

#[test]
fn a_line_answer_read_while_head_was_amended_is_not_kept_for_the_old_head() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    // Learn the checkout's facts before git is stalled.
    commits(fixture, &pane);
    let old = rev(&root, "HEAD", "%H");
    let current = version(fixture, &pane, &id);
    let stall = root.join(".git/stall-blame");
    fs::write(&stall, "").unwrap();
    let after = stand_in.calls().lines().count();
    let reply = fixture.request(
        "pane.line.change",
        json!({"pane_id":pane,"file_id":id,"line":1,"version":current}),
    );
    assert_eq!(reply["result"]["pending"], true, "{reply}");
    stand_in.child_matching(after, |line| line.contains(" blame "));
    git(&root, &["commit", "-q", "--amend", "-m", "amended top"]);
    fs::remove_file(&stall).unwrap();
    lane_quiet(&stand_in);
    git(&root, &["reset", "-q", "--soft", &old]);
    let reply = line_change(fixture, &pane, &id, 1);
    assert_eq!(reply["result"]["commit"]["subject"], "add a top", "{reply}");
}

#[test]
fn a_failed_read_of_a_commits_change_is_a_git_failure_and_is_read_again() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let ids = history_ids(&history(fixture, &pane, &id));
    let params = json!({"pane_id":pane,"id":ids[1],"file_id":id});
    let fail = root.join(".git/fail");
    fs::write(&fail, "").unwrap();
    let reply = answered(fixture, "pane.commit.change", params.clone());
    assert_eq!(code(&reply), "git_failed", "{reply}");
    fs::remove_file(&fail).unwrap();
    let reply = until(|| {
        let reply = fixture.request("pane.commit.change", params.clone());
        reply["result"]["patch"].is_string().then_some(reply)
    });
    assert_eq!(reply["result"]["kind"], "edited", "{reply}");
}

#[test]
fn a_commit_git_holds_again_is_read_again() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let ids = history_ids(&history(fixture, &pane, &id));
    let params = json!({"pane_id":pane,"id":ids[1],"file_id":id});
    let oid = rev(&root, "HEAD~1", "%H");
    let object = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    let away = root.join(".git/object-away");
    fs::rename(&object, &away).unwrap();
    let reply = answered(fixture, "pane.commit.change", params.clone());
    assert_eq!(code(&reply), "commit_gone", "{reply}");
    fs::rename(&away, &object).unwrap();
    let reply = until(|| {
        let reply = fixture.request("pane.commit.change", params.clone());
        reply["result"]["patch"].is_string().then_some(reply)
    });
    assert_eq!(reply["result"]["kind"], "edited", "{reply}");
}

#[test]
fn a_card_git_fails_to_read_is_gone_only_when_its_commit_is() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let landed = commits(fixture, &pane)["landed"].clone();
    let params = json!({"pane_id":pane,"id":landed[1]["id"]});
    let object = |revision: &str| {
        let oid = rev(&root, revision, "%H");
        root.join(".git/objects").join(&oid[..2]).join(&oid[2..])
    };
    let (tip, commit) = (object("main"), object("main~1"));
    let away = root.join(".git/object-away");

    // Git holds the commit, and not the branch tip it is compared with.
    fs::rename(&tip, &away).unwrap();
    let reply = answered(fixture, "pane.commit.card", params.clone());
    fs::rename(&away, &tip).unwrap();
    assert_eq!(code(&reply), "git_failed", "{reply}");

    let fail = root.join(".git/fail");
    fs::write(&fail, "").unwrap();
    let reply = answered(fixture, "pane.commit.card", params.clone());
    fs::remove_file(&fail).unwrap();
    assert_eq!(code(&reply), "git_failed", "{reply}");

    fs::rename(&commit, &away).unwrap();
    let reply = answered(fixture, "pane.commit.card", params.clone());
    fs::rename(&away, &commit).unwrap();
    assert_eq!(code(&reply), "commit_gone", "{reply}");

    let reply = answered(fixture, "pane.commit.card", params);
    assert_eq!(reply["result"]["landed"], true, "{reply}");
}

#[test]
fn landed_commits_are_those_of_the_tip_they_are_kept_for() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    listed(fixture, &pane);
    lane_quiet(&stand_in);
    let old = rev(&root, "main", "%H");
    let stall = root.join(".git/stall-history");
    fs::write(&stall, "").unwrap();
    let after = stand_in.calls().lines().count();
    let reply = fixture.request("pane.commits", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], true, "{reply}");
    stand_in.child_matching(after, |line| line.contains(" log "));
    // The branch moves while the read runs, and moves back.
    git(&root, &["branch", "-f", "main", "HEAD"]);
    fs::remove_file(&stall).unwrap();
    lane_quiet(&stand_in);
    git(&root, &["branch", "-f", "main", &old]);
    let subjects: Vec<_> = commits(fixture, &pane)["landed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["subject"].clone())
        .collect();
    assert_eq!(subjects, ["create story", "snapshot"]);
}

#[test]
fn a_card_says_whether_the_tip_it_is_kept_for_holds_the_commit() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let ids = history_ids(&history(fixture, &pane, &id));
    lane_quiet(&stand_in);
    let old = rev(&root, "main", "%H");
    let stall = base(&stand_in).join("stall-message");
    fs::write(&stall, "").unwrap();
    let after = stand_in.calls().lines().count();
    let reply = fixture.request("pane.commit.card", json!({"pane_id":pane,"id":ids[0]}));
    assert_eq!(reply["result"]["pending"], true, "{reply}");
    stand_in.child_matching(after, |line| line.contains(" cat-file "));
    git(&root, &["branch", "-f", "main", "HEAD"]);
    fs::remove_file(&stall).unwrap();
    lane_quiet(&stand_in);
    git(&root, &["branch", "-f", "main", &old]);
    let reply = card(fixture, &pane, &ids[0]);
    assert_eq!(reply["result"]["landed"], false, "{reply}");
}

/// Asks until git's failure is no longer kept: the landed commits are read.
fn commits_after_a_failure(fixture: &NamedFileServer, pane: &str) {
    until(|| {
        let reply = fixture.request("pane.commits", json!({"pane_id":pane}));
        (reply["result"]["landed"][0]["subject"] == "create story").then_some(())
    });
}

fn git_failed_commits() -> Value {
    json!({
        "type":"pane_commits","checkout":null,"landed":[],"more":false,
        "partial":false,"age_ms":0,"took_ms":0,"reason":"git_failed"
    })
}

#[test]
fn a_git_failure_while_the_checkout_is_read_is_answered_and_not_waited_out() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let current = version(fixture, &pane, &id);
    let ids = history_ids(&history(fixture, &pane, &id));
    // A ref that moved makes the checkout's facts read again.
    git(&root, &["branch", "another"]);
    let fail = base(&stand_in).join("fail-status-story");
    fs::write(&fail, "").unwrap();
    let reply = answered(fixture, "pane.commits", json!({"pane_id":pane}));
    assert_eq!(reply["result"], git_failed_commits(), "{reply}");
    for (method, params) in [
        ("pane.commit.card", json!({"pane_id":pane,"id":ids[0]})),
        (
            "pane.line.change",
            json!({"pane_id":pane,"file_id":id,"line":3,"version":current}),
        ),
        ("pane.file.history", json!({"pane_id":pane,"file_id":id})),
    ] {
        let reply = answered(fixture, method, params);
        assert_eq!(code(&reply), "git_failed", "{method}: {reply}");
    }
    fs::remove_file(&fail).unwrap();
    commits_after_a_failure(fixture, &pane);
}

/// Asks once while `stall` holds git, lets git fail after the reply, and
/// asks again: the second reply must be the failure of that one process.
fn failure_after_the_hold(stall: &Path, fail: &Path, command: &str, stand_in: &StandIn) {
    let fixture = &stand_in.fixture;
    let (_root, pane) = story(fixture);
    if command == " log " {
        // The log is read once the checkout is known.
        listed(fixture, &pane);
        lane_quiet(stand_in);
    }
    fs::write(stall, "").unwrap();
    fs::write(fail, "").unwrap();
    let ran = || {
        lane_calls(stand_in)
            .iter()
            .filter(|line| line.contains(command))
            .count()
    };
    let ask = || fixture.request("pane.commits", json!({"pane_id":pane}));
    let after = stand_in.calls().lines().count();
    let reply = ask();
    assert_eq!(reply["result"]["partial"], true, "{reply}");
    stand_in.child_matching(after, |line| line.contains(command));
    fs::remove_file(stall).unwrap();
    lane_quiet(stand_in);
    assert_eq!(ran(), 1);
    let reply = ask();
    assert_eq!(reply["result"], git_failed_commits(), "{reply}");
    assert_eq!(ran(), 1, "the failure started git again");
    fs::remove_file(fail).unwrap();
    commits_after_a_failure(fixture, &pane);
}

#[test]
fn a_checkout_git_fails_to_read_after_the_hold_answers_the_next_request() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let (stall, fail) = (
        base(&stand_in).join("stall-status-story"),
        base(&stand_in).join("fail-status-story"),
    );
    failure_after_the_hold(&stall, &fail, " status ", &stand_in);
}

#[test]
fn landed_commits_git_fails_to_read_after_the_hold_answer_the_next_request() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let git_dir = stand_in.fixture.home.join("proj/story/.git");
    failure_after_the_hold(
        &git_dir.join("stall-history"),
        &git_dir.join("fail-history"),
        " log ",
        &stand_in,
    );
}

#[test]
fn a_failed_read_of_the_landed_commits_answers_with_its_reason() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::write(root.join(".git/fail-history"), "").unwrap();
    let reply = answered(fixture, "pane.commits", json!({"pane_id":pane}));
    assert_eq!(reply["result"], git_failed_commits(), "{reply}");
}

#[test]
fn a_branch_file_only_git_can_read_is_a_git_failure_and_not_waited_out() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let ids = history_ids(&history(fixture, &pane, &id));
    // Git reads past text after the object id.
    let tip = rev(&root, "main", "%H");
    fs::write(
        root.join(".git/refs/heads/main"),
        format!("{tip} trailing\n"),
    )
    .unwrap();
    assert_eq!(rev(&root, "main", "%H"), tip);
    let reply = answered(fixture, "pane.commits", json!({"pane_id":pane}));
    assert_eq!(reply["result"], git_failed_commits(), "{reply}");
    let reply = answered(
        fixture,
        "pane.commit.card",
        json!({"pane_id":pane,"id":ids[0]}),
    );
    assert_eq!(code(&reply), "git_failed", "{reply}");
}

/// Asks for commits while a request of `method` holds its line counts back.
fn commits_during_a_list(method: &str) {
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::write(root.join("story.txt"), "edited\n").unwrap();
    let stall = root.join(".git/stall-list");
    fs::write(&stall, "").unwrap();
    let reply = fixture.request(method, json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], true, "{reply}");
    // The list reads the checkout first, and its counts after that.
    stand_in.child_matching(0, |line| line.contains(" --numstat "));
    let reply = fixture.request("pane.commits", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], true, "{reply}");
    assert_eq!(reply["result"]["checkout"]["branch"], "feature", "{reply}");
    assert_eq!(
        reply["result"]["checkout"]["default_branch"], "main",
        "{reply}"
    );
    fs::remove_file(&stall).unwrap();
    assert_eq!(
        commits(fixture, &pane)["landed"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn waiting_commits_name_the_checkout_a_running_list_already_read() {
    let _lock = test_lock();
    commits_during_a_list("pane.changes");
}

#[test]
fn waiting_commits_name_the_checkout_a_running_work_list_already_read() {
    let _lock = test_lock();
    commits_during_a_list("pane.work");
}

#[test]
fn a_work_list_git_fails_to_read_does_not_answer_for_the_commits() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = story(fixture);
    // Only the work list asks git for the repository's worktrees.
    let stall = base(&stand_in).join("stall-worktrees");
    fs::write(&stall, "").unwrap();
    fs::write(base(&stand_in).join("fail-worktrees"), "").unwrap();
    fixture.request("pane.work", json!({"pane_id":pane}));
    stand_in.child_matching(0, |line| line.contains(" worktree list "));
    let server = fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ask = json!({"pane_id":pane});
    let joined = thread::scope(|scope| {
        let joined = scope.spawn(|| ws.request(&request("pane.commits", ask.clone())));
        thread::sleep(Duration::from_millis(60));
        fs::remove_file(&stall).unwrap();
        joined.join().unwrap()
    });
    assert!(joined["result"]["reason"].is_null(), "{joined}");
    let reply = answered(fixture, "pane.commits", ask);
    assert_eq!(
        reply["result"]["landed"][0]["subject"], "create story",
        "{reply}"
    );
}

/// A file named `then` that a commit moved into a folder of the same name,
/// after an edit under its first name.
fn moved_into_its_name(root: &Path, then: &str) {
    repo(root, "main");
    fs::create_dir_all(root.join(then).parent().unwrap()).unwrap();
    fs::write(root.join(then), "alpha\nbeta\ngamma\n").unwrap();
    commit_all(root, "create");
    fs::write(root.join(then), "alpha\nBETA\ngamma\n").unwrap();
    commit_all(root, "edit");
    let held = root.join("held.txt");
    fs::rename(root.join(then), &held).unwrap();
    fs::create_dir_all(root.join(then)).unwrap();
    fs::rename(&held, root.join(then).join("main.txt")).unwrap();
    commit_all(root, "move");
}

#[test]
fn history_goes_on_under_a_name_that_is_a_folder_today() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/moved");
    moved_into_its_name(&root, "tool");
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "tool/main.txt");
    let reply = history(fixture, &pane, &id);
    assert_eq!(whole_history(&reply), ["move", "edit", "create"], "{reply}");
    let ids = history_ids(&reply);
    let reply = commit_change(fixture, &pane, &ids[0], &id);
    assert_eq!(reply["result"]["kind"], "renamed", "{reply}");
    assert_eq!(reply["result"]["from"], "tool", "{reply}");
    let reply = commit_change(fixture, &pane, &ids[1], &id);
    assert_eq!(reply["result"]["path"], "tool", "{reply}");
    assert!(
        reply["result"]["patch"]
            .as_str()
            .is_some_and(|patch| patch.contains("\n-beta\n+BETA\n")),
        "{reply}"
    );
    // A rule that refuses the name then, and not today's, still refuses it.
    fixture.reload("extra_secrets = ['**/moved/tool']");
    let reply = answered(
        fixture,
        "pane.commit.change",
        json!({"pane_id":pane,"id":ids[1],"file_id":id}),
    );
    assert_eq!(code(&reply), "file_refused", "{reply}");
    let reply = answered(
        fixture,
        "pane.file.history",
        json!({"pane_id":pane,"file_id":id}),
    );
    assert_eq!(whole_history(&reply), ["move"], "{reply}");
}

#[test]
fn history_still_ends_at_a_refused_name_that_is_a_folder_today() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/refused");
    repo(&root, "main");
    fs::write(root.join(".env"), settings("hunter2-real")).unwrap();
    commit_all(&root, "create");
    git(&root, &["mv", ".env", "sample.conf"]);
    commit_all(&root, "move");
    fs::create_dir(root.join(".env")).unwrap();
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "sample.conf");
    let reply = history(fixture, &pane, &id);
    assert_eq!(whole_history(&reply), ["move"], "{reply}");
    let reply = commit_change(fixture, &pane, &history_ids(&reply)[0], &id);
    assert_eq!(reply["result"]["kind"], "new", "{reply}");
    assert!(reply["result"].get("from").is_none(), "{reply}");
}
