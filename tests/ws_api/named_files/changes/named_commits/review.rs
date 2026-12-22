use super::*;

fn until_time<T>(limit: Duration, mut get: impl FnMut() -> Option<T>) -> Option<T> {
    let started = Instant::now();
    loop {
        if let Some(value) = get() {
            return Some(value);
        }
        if started.elapsed() >= limit {
            return None;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

pub(super) fn next_commit(root: &Path, name: &str) -> String {
    fs::write(root.join(name), name).unwrap();
    commit(root);
    tip(root)
}

fn seen(fixture: &NamedFileServer, pane: &str, hash: &str) -> Option<Value> {
    marks(&read(fixture, pane, true, 24))
        .iter()
        .find(|mark| mark_text(mark) == hash)
        .map(|mark| mark["id"].clone())
}

fn group(list: &Value, id: &Value) -> Option<Value> {
    list["groups"]
        .as_array()?
        .iter()
        .find(|group| {
            group["commits"]
                .as_array()
                .is_some_and(|commits| commits.iter().any(|commit| &commit["id"] == id))
        })
        .map(|group| group["checkout"].clone())
}

fn batch_commands(stand: &StandIn) -> usize {
    lane_calls(stand)
        .iter()
        .filter(|line| line.contains("--disambiguate="))
        .count()
}

#[test]
#[cfg(debug_assertions)]
fn named_commits_later_repository_answers_after_a_stall() {
    let _lock = test_lock();
    let stand = stand_in(&[("HERDR_TEST_COMMIT_JOB_MS", "3600")]);
    let f = &stand.fixture;
    let own = checkout(f, "own");
    let second = checkout(f, "second");
    let third = checkout(f, "third");
    let own_hash = tip(&own);
    let third_hash = next_commit(&third, "third.txt");
    let pane = f.pane_at(&own);
    name_file(f, &pane, &third.join("base.txt"));
    name_file(f, &pane, &second.join("base.txt"));
    fs::write(second.join(".git/stall"), "").unwrap();
    print(f, &pane, &format!("{own_hash}\n{third_hash}"));
    let start = Instant::now();
    assert!(
        until_time(Duration::from_millis(900), || seen(f, &pane, &own_hash)).is_some(),
        "own hash never marked"
    );
    assert!(
        until_time(
            Duration::from_millis(2600).saturating_sub(start.elapsed()),
            || seen(f, &pane, &third_hash)
        )
        .is_some(),
        "third hash missed its share after the stall"
    );
    assert!(marks(&read(f, &pane, true, 24))
        .iter()
        .any(|mark| mark_text(mark) == own_hash));
}

#[test]
fn named_commits_later_repositories_answer_after_a_failure() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let own = checkout(f, "own");
    let second = checkout(f, "second");
    let third = checkout(f, "third");
    let second_hash = next_commit(&second, "second.txt");
    let third_hash = next_commit(&third, "third.txt");
    let pane = f.pane_at(&own);
    name_file(f, &pane, &third.join("base.txt"));
    name_file(f, &pane, &second.join("base.txt"));
    fs::write(own.join(".git/fail"), "").unwrap();
    print(f, &pane, &format!("{second_hash}\n{third_hash}"));
    assert!(
        until_time(Duration::from_secs(2), || {
            let read = read(f, &pane, true, 24);
            (marks(&read).len() == 2).then_some(())
        })
        .is_some(),
        "first repository failure discarded the later confirmations"
    );
}

#[test]
fn named_commits_retry_a_miss_when_reach_grows_during_confirmation() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let own = checkout(f, "own");
    let other = checkout(f, "second");
    let pane = f.pane_at(&own);
    let prior = show(f, &pane, &tip(&own));
    let here = next_commit(&own, "here.txt");
    let there = next_commit(&other, "there.txt");

    let stall = stand.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    let before = lane_calls(&stand).len();
    print(f, &pane, &format!("{here}\n{there}"));
    read(f, &pane, true, 24);
    let pid = stand.child_matching(before, |call| call.contains(" cat-file "));
    name_file(f, &pane, &other.join("base.txt"));
    // The existing group's branch shows when the new reach judgment was published.
    git(&own, &["branch", "-m", "renamed"]);
    assert!(
        until_time(Duration::from_secs(10), || {
            let checkout = group(&named(f, &pane), &prior)?;
            (checkout["branch"] == "renamed").then_some(())
        })
        .is_some(),
        "reach did not refresh during confirmation"
    );
    assert!(alive(pid), "confirmation ended before reach changed");
    fs::remove_file(stall).unwrap();

    assert!(
        until_time(Duration::from_secs(6), || {
            let list = named(f, &pane);
            let other = list["groups"]
                .as_array()?
                .iter()
                .find(|group| group["checkout"]["name"] == "second")?;
            let short = other["commits"][0]["short"].as_str()?;
            there.starts_with(short).then_some(())
        })
        .is_some(),
        "the first batch missed the new repository and never retried the hash"
    );
}

#[test]
#[cfg(debug_assertions)]
fn named_commits_interrupted_word_retries_on_the_same_text() {
    let _lock = test_lock();
    let stand = stand_in(&[("HERDR_TEST_COMMIT_RETRY_MS", "6500")]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let pane = f.pane_at(&root);
    let hash = tip(&root);
    let stall = stand.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    print(f, &pane, &hash);
    let start = Instant::now();
    read(f, &pane, true, 24);
    let pid = stand.child_matching(0, |call| call.contains(" cat-file "));
    assert!(
        until_time(Duration::from_secs(7), || (!alive(pid)).then_some(())).is_some(),
        "unwanted Git was not reaped"
    );
    fs::remove_file(stall).unwrap();
    assert!(seen(f, &pane, &hash).is_none());
    assert_eq!(batch_commands(&stand), 1);
    assert!(
        until_time(Duration::from_secs(4), || seen(f, &pane, &hash)).is_some(),
        "unchanged interrupted hash was not retried"
    );
    assert!(start.elapsed() >= Duration::from_millis(6500));
    assert_eq!(batch_commands(&stand), 2);
}

#[test]
fn named_commits_confirm_a_new_hash_after_a_displaced_batch() {
    let _lock = test_lock();
    let stand = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let fresh = tip(&root);
    let interrupted = next_commit(&root, "interrupted.txt");
    let pane = f.pane_at(&root);
    let stall = stand.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    let pid = stalled_confirmation(&stand, &root, &pane);
    assert!(alive(pid));

    let reply = f.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    assert_eq!(reply["result"]["type"], "pane_work", "{reply}");
    assert!(
        until_time(Duration::from_secs(4), || {
            (!alive(pid) && named(f, &pane)["pending"] == 0).then_some(())
        })
        .is_some(),
        "foreground work did not displace the confirmation"
    );
    fs::remove_file(stall).unwrap();
    print(f, &pane, &fresh);
    assert!(
        until_time(Duration::from_secs(6), || seen(f, &pane, &fresh)).is_some(),
        "the new hash waited for the interrupted hash's retry interval"
    );
    let old_prefix = format!("--disambiguate={}", &interrupted[..7]);
    assert_eq!(
        lane_calls(&stand)
            .iter()
            .filter(|call| call.contains(&old_prefix))
            .count(),
        1,
        "the interrupted hash was retried early"
    );
}

#[test]
#[cfg(debug_assertions)]
fn named_commits_broken_repository_has_a_retry_interval() {
    let _lock = test_lock();
    let stand = stand_in(&[("HERDR_TEST_COMMIT_RETRY_MS", "3200")]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let pane = f.pane_at(&root);
    fs::write(root.join(".git/fail"), "").unwrap();
    print(f, &pane, &tip(&root));
    let start = Instant::now();
    assert!(until_time(Duration::from_millis(2900), || {
        read(f, &pane, true, 24);
        assert!(batch_commands(&stand) <= 1, "retried before the interval");
        None::<()>
    })
    .is_none());
    assert_eq!(named(f, &pane)["pending"], 0);
    assert!(
        until_time(Duration::from_secs(3), || {
            read(f, &pane, true, 24);
            (batch_commands(&stand) == 2).then_some(())
        })
        .is_some(),
        "no retry after the interval"
    );
    assert!(start.elapsed() >= Duration::from_millis(3200));
}

#[test]
fn named_commits_pending_word_starts_when_only_the_list_is_polled() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let first = tip(&root);
    let second = next_commit(&root, "second.txt");
    let pane = f.pane_at(&root);
    let id = show(f, &pane, &first);
    thread::sleep(Duration::from_secs(1));
    print(f, &pane, &second);
    read(f, &pane, true, 24);
    assert_eq!(batch_commands(&stand), 1, "started inside the cooldown");
    assert!(
        until_time(Duration::from_secs(3), || {
            let list = named(f, &pane);
            (list["pending"] == 0
                && list["groups"][0]["commits"]
                    .as_array()
                    .is_some_and(|values| values.len() == 2 && values[1]["id"] == id))
            .then_some(())
        })
        .is_some(),
        "the queued hash stayed pending"
    );
    assert_eq!(batch_commands(&stand), 2);
}

pub(super) fn stalled_confirmation(stand: &StandIn, root: &Path, pane: &str) -> i32 {
    let before = lane_calls(stand).len();
    print(&stand.fixture, pane, &tip(root));
    read(&stand.fixture, pane, true, 24);
    stand.child_matching(before, |call| call.contains(" cat-file "))
}

#[test]
fn named_commits_stalled_batches_yield_to_cold_pane_work() {
    let _lock = test_lock();
    let stand = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let f = &stand.fixture;
    let one = checkout(f, "one");
    let two = checkout(f, "two");
    let three = checkout(f, "three");
    fs::write(three.join("base.txt"), "edited\n").unwrap();
    let panes = [f.pane_at(&one), f.pane_at(&two), f.pane_at(&three)];
    fs::write(stand.log.with_file_name("stall-message"), "").unwrap();
    let pids = [
        stalled_confirmation(&stand, &one, &panes[0]),
        stalled_confirmation(&stand, &two, &panes[1]),
    ];
    assert!(pids.into_iter().all(alive));
    let before = lane_calls(&stand).len();
    let (reply, _, micros) = socket(
        f,
        "pane.work",
        json!({"pane_id":panes[2],"count_only":true}),
    );
    assert!(micros < 250_000, "reply took {micros} us");
    assert!(
        lane_calls(&stand)[before..]
            .iter()
            .any(|call| call.contains(" status ")),
        "cold work started no Git"
    );
    assert_eq!(reply["result"]["sections"][0]["total"], 1, "{reply}");
    assert_eq!(reply["result"]["partial"], false, "{reply}");
}

#[test]
fn named_commits_stalled_own_batch_yields_to_checkout_requests() {
    let _lock = test_lock();
    let stand = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let f = &stand.fixture;
    for (method, command, response_type) in [
        ("pane.changes", " status ", "pane_changes"),
        ("pane.work", " worktree list ", "pane_work"),
        ("pane.file.search", " ls-files ", "pane_file_search"),
    ] {
        let root = checkout(f, method);
        let pane = f.pane_at(&root);
        fs::write(stand.log.with_file_name("stall-message"), "").unwrap();
        let pid = stalled_confirmation(&stand, &root, &pane);
        assert!(alive(pid));
        let before = lane_calls(&stand).len();
        let args = match method {
            "pane.file.search" => json!({"pane_id":pane,"query":"base"}),
            _ => json!({"pane_id":pane,"count_only":true}),
        };
        let (reply, _, micros) = socket(f, method, args);
        // Include the socket and scheduler allowance used by the hold proofs.
        assert!(micros < 300_000, "{method} took {micros} us");
        assert!(
            lane_calls(&stand)[before..]
                .iter()
                .any(|call| call.contains(command)),
            "{method} started no Git"
        );
        assert_eq!(reply["result"]["type"], response_type, "{method}: {reply}");
        fs::remove_file(stand.log.with_file_name("stall-message")).unwrap();
        f.request("pane.close", json!({"pane_id":pane}));
    }
}

#[test]
fn named_commits_follow_the_repository_into_a_linked_worktree() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let linked = f.home.join("linked");
    git(
        &root,
        &["worktree", "add", "-qb", "topic", linked.to_str().unwrap()],
    );
    let pane = f.pane_at(&root);
    let hash = tip(&root);
    let id = show(f, &pane, &hash);
    f.request(
        "pane.send_text",
        json!({"pane_id":pane,"text":"cd ../linked"}),
    );
    f.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    print(f, &pane, &hash);
    let checkouts = super::super::checkouts::checkouts(f, &pane);
    assert_eq!(checkouts["checkouts"][0]["name"], "linked", "{checkouts}");
    thread::sleep(Duration::from_millis(5100));
    assert!(
        until_time(Duration::from_secs(2), || {
            let mark = seen(f, &pane, &hash)?;
            let checkout = group(&named(f, &pane), &id)?;
            (mark == id && checkout["name"] == "linked").then_some(())
        })
        .is_some(),
        "moving within the repository lost the mark or failed to move the group"
    );
    assert_eq!(card(f, &pane, &id)["result"]["id"], id);
    assert_eq!(commits(f, &pane)["landed"][0]["id"], id);
}

#[test]
fn named_commits_group_uses_current_checkout_facts() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let pane = f.pane_at(&root);
    let hash = tip(&root);
    let id = show(f, &pane, &hash);
    git(&root, &["switch", "-qc", "topic"]);
    next_commit(&root, "on-topic.txt");
    let current = super::super::checkouts::checkouts(f, &pane);
    let current = &current["checkouts"][0];
    assert_eq!(current["branch"], "topic");
    assert_eq!(current["work"], true);
    thread::sleep(Duration::from_millis(5100));
    read(f, &pane, true, 24);
    assert!(
        until_time(Duration::from_secs(2), || {
            let checkout = group(&named(f, &pane), &id)?;
            ["branch", "on_default", "ahead", "own", "work"]
                .iter()
                .all(|field| checkout[*field] == current[*field])
                .then_some(())
        })
        .is_some(),
        "named group kept naming-time facts: {}",
        named(f, &pane)
    );
}

#[test]
fn named_commits_log_rows_keep_every_confirmed_mark() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let hashes = many_commits(&root, 30);
    let word = &hashes
        .iter()
        .find(|hash| {
            hash[..7].bytes().any(|b| b.is_ascii_digit())
                && hash[..7].bytes().any(|b| b.is_ascii_lowercase())
        })
        .unwrap()[..7];
    let pane = f.pane_at(&root);
    show(f, &pane, word);
    for text in [
        format!("{}done", format!("commit landed {word}\n").repeat(5)),
        format!("{word} completed task\n").repeat(5),
    ] {
        print(f, &pane, &text);
        let read = read(f, &pane, true, 24);
        assert_eq!(
            marks(&read)
                .iter()
                .filter(|mark| mark_text(mark) == word)
                .count(),
            5,
            "{read}"
        );
    }
}

#[test]
#[cfg(debug_assertions)]
fn named_commits_slow_preview_is_rendered_once_across_retries() {
    let _lock = test_lock();
    let stand = stand_in(&[("HERDR_TEST_COMMIT_STALL_PREVIEW", "1")]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let pane = f.pane_at(&root);
    let id = show(f, &pane, &tip(&root));
    let list = files(f, &pane, &id);
    let params = json!({"pane_id":pane,"file_id":file(&list,"base.txt")["id"]});
    let stall = stand.log.with_file_name("stall-preview");
    fs::write(&stall, "").unwrap();
    let (first, _, _) = socket(f, "pane.file.open", params.clone());
    assert_eq!(code(&first), "file_busy");
    let (second, _, _) = socket(f, "pane.file.open", params.clone());
    assert_eq!(code(&second), "file_busy");
    fs::remove_file(stall).unwrap();
    assert!(
        until_time(Duration::from_secs(3), || {
            let (reply, _, _) = socket(f, "pane.file.open", params.clone());
            (reply["result"]["text"]["content"] == "original\n").then_some(())
        })
        .is_some(),
        "finished preview was discarded"
    );
    let count = fs::read_to_string(stand.log.with_file_name("preview-renders")).unwrap();
    assert_eq!(count.lines().count(), 1, "rendered again during retry");
}

#[test]
fn named_commits_binary_patches_never_expose_blob_ids_as_commits() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let root = checkout(f, "own");
    let pane = f.pane_at(&root);
    for bytes in [[0, 1, 2], [0, 3, 4]] {
        fs::write(root.join("binary.bin"), bytes).unwrap();
        commit(&root);
        let id = show(f, &pane, &tip(&root));
        let list = files(f, &pane, &id);
        let patch = complete(
            f,
            "pane.change.open",
            json!({"pane_id":pane,"id":file(&list,"binary.bin")["id"]}),
        );
        assert_eq!(patch["result"]["binary"], true, "{patch}");
        assert!(patch["result"].get("from_commit").is_none(), "{patch}");
        assert!(patch["result"].get("to_commit").is_none(), "{patch}");
    }
}
