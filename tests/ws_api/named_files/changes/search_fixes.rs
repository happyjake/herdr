use super::*;

/// A server whose only allowed root is its home folder, so the test can place
/// folders outside the allowed area inside its own temporary tree.
fn home_only_server(extra_env: &[(&str, &str)]) -> NamedFileServer {
    let mut env = vec![("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")];
    env.extend_from_slice(extra_env);
    NamedFileServer::start_with(unique_test_dir(), "", &env)
}

fn replace_with_link(root: &Path, folder: &str, target: &Path) {
    fs::remove_dir_all(root.join(folder)).unwrap();
    std::os::unix::fs::symlink(target, root.join(folder)).unwrap();
}

fn mentions(value: &Value, path: &str) -> bool {
    value.to_string().contains(&format!("\"{path}\""))
}

fn listed_paths(report: &Value) -> Vec<String> {
    paths(&report["files"])
        .into_iter()
        .map(str::to_owned)
        .collect()
}

const ESCAPED: [&str; 7] = [
    "escape_out/hosts",
    "escape_out/widget.test.ts",
    "escape_out/missing_probe",
    "escape_out/needle",
    "escape_secret/known_probe",
    "escape_secret/missing_probe",
    "escape_secret/widget_test.ts",
];

struct Escapes {
    fixture: NamedFileServer,
    root: PathBuf,
    pane: String,
    ids: std::collections::HashMap<&'static str, Value>,
}

/// Tracked folders that are replaced on disk by links to a place outside the
/// allowed area and to a folder the Secret list names, both inside the
/// test's own temporary tree, plus a tracked file that is itself a link
/// leading out.
fn escapes(extra_env: &[(&str, &str)]) -> Escapes {
    let fixture = home_only_server(extra_env);
    let base = fixture.home.parent().unwrap().to_path_buf();
    let outside = base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    for name in ["hosts", "widget.test.ts", "needle"] {
        fs::write(outside.join(name), "outside the area\n").unwrap();
    }
    let secret = fixture.home.join(".ssh");
    fs::create_dir_all(&secret).unwrap();
    for name in ["known_probe", "widget_test.ts"] {
        fs::write(secret.join(name), "inside a secret folder\n").unwrap();
    }
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for path in ["src/widget.ts", "src/sibling.ts", "src/gone.ts"]
        .into_iter()
        .chain(ESCAPED)
    {
        write(&root, path, "tracked\n");
    }
    std::os::unix::fs::symlink("sibling.ts", root.join("src/zz_link.ts")).unwrap();
    commit(&root);
    for n in 0..50 {
        write(&root, &format!("many/needle-{n:02}.go"), "tracked\n");
    }
    commit(&root);
    let pane = fixture.pane_at(&root);
    // Ids minted while the folders are still ordinary folders.
    let mut ids = std::collections::HashMap::new();
    for path in [
        "escape_out/hosts",
        "escape_out/missing_probe",
        "escape_secret/known_probe",
        "escape_secret/missing_probe",
        "src/gone.ts",
    ] {
        let found = search(&fixture, &pane, path);
        ids.insert(path, file(&found, path)["id"].clone());
    }
    replace_with_link(&root, "escape_out", &outside);
    replace_with_link(&root, "escape_secret", &secret);
    fs::remove_file(root.join("src/zz_link.ts")).unwrap();
    std::os::unix::fs::symlink(outside.join("hosts"), root.join("src/zz_link.ts")).unwrap();
    fs::remove_file(root.join("src/gone.ts")).unwrap();
    Escapes {
        fixture,
        root,
        pane,
        ids,
    }
}

#[test]
fn file_search_lists_no_path_reached_through_a_link_that_leads_elsewhere() {
    let _lock = test_lock();
    let Escapes {
        fixture,
        root,
        pane,
        ..
    } = escapes(&[]);
    assert!(root.join("escape_out/hosts").exists());
    assert!(root.join("escape_secret/known_probe").exists());

    let changes = listed(&fixture, &pane);
    let changed = listed_paths(&changes);
    for query in ["escape", "widget", "hosts", "probe", "needle", "zz_link"] {
        let found = search(&fixture, &pane, query);
        for path in ESCAPED {
            assert!(!mentions(&found, path), "{query}: {path} listed: {found}");
            assert!(!changed.iter().any(|row| row == path), "{path}: {changes}");
        }
        // A file that is itself a link is judged as pane.changes judges it.
        assert_eq!(
            mentions(&found, "src/zz_link.ts"),
            query == "zz_link" && changed.iter().any(|row| row == "src/zz_link.ts"),
            "{query}: {found} against {changes}"
        );
    }
    let escaped = search(&fixture, &pane, "escape");
    assert_eq!(escaped["files"], json!([]), "{escaped}");
    // The kept names still count paths that the disk now refuses.
    assert_eq!(escaped["total"], ESCAPED.len(), "{escaped}");

    let widget = search(&fixture, &pane, "src/widget.ts");
    let related = related(&fixture, &pane, &file(&widget, "src/widget.ts")["id"]);
    for list in ["pair", "together", "folder"] {
        for path in ESCAPED {
            assert!(!mentions(&related[list], path), "{list}: {related}");
        }
    }
    assert_eq!(related["pair"], json!([]), "{related}");
    assert!(paths(&related["together"]).contains(&"src/sibling.ts"));
    assert!(paths(&related["folder"]).contains(&"src/sibling.ts"));
    assert_eq!(
        paths(&related["folder"]).contains(&"src/zz_link.ts"),
        changed.iter().any(|row| row == "src/zz_link.ts"),
        "{related} against {changes}"
    );
}

#[test]
fn file_search_refused_first_match_leaves_room_for_fifty_allowed_ones() {
    let _lock = test_lock();
    let Escapes { fixture, pane, .. } = escapes(&[]);
    let found = search(&fixture, &pane, "needle");
    let listed = paths(&found["files"]);
    assert_eq!(listed.len(), 50, "{found}");
    assert!(listed.iter().all(|path| path.starts_with("many/needle-")));
    assert_eq!(found["total"], 51);
}

#[test]
fn file_search_related_refuses_an_open_file_behind_a_link_whether_or_not_it_exists() {
    let _lock = test_lock();
    let Escapes {
        fixture,
        root,
        pane,
        ids,
    } = escapes(&[]);
    for (path, exists) in [
        ("escape_out/hosts", true),
        ("escape_out/missing_probe", false),
        ("escape_secret/known_probe", true),
        ("escape_secret/missing_probe", false),
    ] {
        assert_eq!(root.join(path).exists(), exists, "{path}");
        let reply = related_reply(&fixture, &pane, &ids[path]);
        assert_eq!(reply["error"]["code"], "file_refused", "{path}: {reply}");
        assert_eq!(
            reply["error"]["message"], "the file is not available for hand-over",
            "{path}"
        );
    }

    // An ordinary tracked file deleted from disk, with no link on its path.
    let gone = related(&fixture, &pane, &ids["src/gone.ts"]);
    assert!(gone["checkout"].is_object(), "{gone}");
    assert!(paths(&gone["folder"]).contains(&"src/sibling.ts"), "{gone}");
    assert!(
        paths(&gone["together"]).contains(&"src/widget.ts"),
        "{gone}"
    );
    assert!(gone["pair"].is_array());
}

#[test]
fn file_search_disk_judgments_are_bounded_by_what_is_listed() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let log = base.join("judged.log");
    let fixture = NamedFileServer::start_with(
        base.clone(),
        "",
        &[("HERDR_TEST_SEARCH_PASS_LOG", log.to_str().unwrap())],
    );
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for n in 0..300 {
        write(&root, &format!("many/match-{n:03}.txt"), "tracked\n");
    }
    commit(&root);
    let pane = fixture.pane_at(&root);
    let warm = search(&fixture, &pane, "match");
    assert_eq!(warm["total"], 300);
    let before = fs::read_to_string(&log).unwrap_or_default();
    let found = search(&fixture, &pane, "match");
    assert_eq!(found["files"].as_array().unwrap().len(), 50);
    let after = fs::read_to_string(&log).unwrap();
    let disk: Vec<usize> = after[before.len()..]
        .lines()
        .filter_map(|line| line.strip_prefix("disk ")?.parse().ok())
        .collect();
    assert_eq!(disk.len(), 1, "{after}");
    assert!(disk[0] >= 50 && disk[0] <= 66, "{disk:?}");
}

fn log_lines(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn names_judged(lines: &[String]) -> usize {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix("names ")?.parse::<usize>().ok())
        .sum()
}

fn many_files(root: &Path, count: usize) {
    for n in 0..count {
        write(
            root,
            &format!("bulk/{:02}/file-{n:04}.txt", n % 16),
            "tracked\n",
        );
    }
    commit(root);
}

#[test]
fn file_search_same_content_policy_refresh_judges_nothing_again() {
    let _lock = test_lock();
    let judged = unique_test_dir().with_extension("judged.log");
    let stand_in = StandIn::with_env(&[
        ("HERDR_TEST_POLICY_REFRESH_MS", "100"),
        ("HERDR_TEST_SEARCH_PASS_LOG", judged.to_str().unwrap()),
    ]);
    let (_root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    assert_eq!(search(fixture, &pane, "base")["total"], 1);
    let calls = lane_calls(&stand_in);
    let lines = log_lines(&judged);
    assert!(names_judged(&lines) > 0, "{lines:?}");
    // Several routine refreshes publish policies that say the same.
    thread::sleep(Duration::from_millis(600));

    let reply = search_reply(fixture, &pane, "base");
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert_eq!(paths(&reply["result"]["files"]), ["base.txt"]);
    assert_eq!(lane_calls(&stand_in), calls);
    assert_eq!(names_judged(&log_lines(&judged)[lines.len()..]), 0);
    let _ = fs::remove_file(judged);
}

#[test]
fn file_search_name_pass_longer_than_the_hold_finishes_across_retries() {
    let _lock = test_lock();
    // 1,000 paths are judged in 8 chunks of 128, 150 ms each: 1.2 s, more
    // than four holds.
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_SEARCH_JUDGE_DELAY_MS", "150")],
    );
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    many_files(&root, 1000);
    let pane = fixture.pane_at(&root);
    let known = listed(&fixture, &pane);
    assert_eq!(search(&fixture, &pane, "file-0999")["total"], 1);
    // A policy that really changed is judged again by one shared pass.
    fixture.reload("extra_secrets = ['nothing-is-named-this']");

    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let params = json!({"pane_id":pane,"query":"file-0999"});
    let first = raw_reply(&mut ws, "pane.file.search", params.clone());
    assert_eq!(first, search_pending(&known["checkout"]));
    // Each retry waits one hold (250 ms) after the app's 500 ms: the pass
    // ends within two retries, three on a slow machine. Allow six.
    let mut replies = 1;
    let result = loop {
        thread::sleep(Duration::from_millis(500));
        let reply: Value =
            serde_json::from_str(&raw_reply(&mut ws, "pane.file.search", params.clone())).unwrap();
        replies += 1;
        if reply["result"]["partial"] == false {
            break reply["result"].clone();
        }
        assert!(replies < 6, "the pass did not finish: {reply}");
    };
    assert_eq!(paths(&result["files"]), ["bulk/07/file-0999.txt"]);
}

#[test]
fn file_search_index_job_frees_the_git_slot_when_ls_files_exits() {
    let _lock = test_lock();
    let stand_in = StandIn::with_env(&[("HERDR_TEST_SEARCH_JUDGE_DELAY_MS", "300")]);
    let (root, pane) = stand_in.checkout("one");
    many_files(&root, 1000);
    let fixture = &stand_in.fixture;
    fs::write(root.join(".git/mark-index-exit"), "").unwrap();
    let exited = root.join(".git/index-exited");
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    ws.send(&request(
        "pane.file.search",
        json!({"pane_id":pane,"query":"file-0001"}),
    ));
    until(|| exited.exists().then_some(()));
    let after = lane_calls(&stand_in).len();
    let asked = Instant::now();
    let count = fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
    assert_eq!(count["result"]["type"], "pane_changes", "{count}");
    let started = until(|| (lane_calls(&stand_in).len() > after).then(|| asked.elapsed()));
    // Judging 1,000 names takes 2.4 s here; the count's git does not wait.
    assert!(started < Duration::from_millis(1200), "{started:?}");
    let _ = ws.read_raw(Duration::from_secs(2));
}

#[test]
fn file_search_answer_after_a_policy_change_omits_the_newly_refused_path() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for path in ["src/needle.go", "src/secret-needle.go"] {
        write(&root, path, "tracked\n");
    }
    commit(&root);
    let pane = fixture.pane_at(&root);
    assert_eq!(search(&fixture, &pane, "needle")["total"], 2);
    fixture.reload("extra_secrets = ['secret-needle.go']");
    let changed = search(&fixture, &pane, "needle");
    assert_eq!(changed["total"], 1, "{changed}");
    assert_eq!(paths(&changed["files"]), ["src/needle.go"]);
}

/// The lane commands that started after `offset`, once the lane is quiet.
fn settled_calls(stand_in: &StandIn, offset: usize) -> Vec<String> {
    let mut seen = lane_calls(stand_in).len();
    loop {
        thread::sleep(Duration::from_millis(300));
        let now = lane_calls(stand_in);
        if now.len() == seen {
            return now[offset..].to_vec();
        }
        seen = now.len();
    }
}

fn data_commands(calls: &[String]) -> Vec<&str> {
    calls
        .iter()
        .filter(|line| !line.contains("--git-common-dir --git-path objects"))
        .map(|line| {
            let command = line.split('\t').nth(3).unwrap_or_default();
            [
                "ls-files",
                "status",
                "diff",
                "log",
                "config",
                "for-each-ref",
                "symbolic-ref",
            ]
            .into_iter()
            .find(|word| command.contains(&format!(" {word} ")))
            .unwrap_or("other")
        })
        .collect()
}

#[test]
fn file_search_checkout_follows_a_branch_rename_without_an_index_change() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    let warm = search(fixture, &pane, "base");
    assert_eq!(warm["checkout"]["branch"], "main");
    assert_eq!(warm["checkout"]["on_default"], true);
    let index = fs::read(root.join(".git/index")).unwrap();
    git(&root, &["branch", "-m", "renamed"]);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);

    let offset = lane_calls(&stand_in).len();
    let renamed = search(fixture, &pane, "base");
    assert_eq!(renamed["checkout"]["branch"], "renamed", "{renamed}");
    assert_eq!(renamed["checkout"]["on_default"], false);
    assert_eq!(renamed["checkout"]["default_branch"], Value::Null);
    assert_eq!(paths(&renamed["files"]), ["base.txt"]);
    let searched = settled_calls(&stand_in, offset);
    assert!(
        !data_commands(&searched).contains(&"ls-files"),
        "{searched:?}"
    );

    let offset = lane_calls(&stand_in).len();
    let count = until(|| {
        let reply = fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
        (reply["result"]["partial"] == false).then(|| reply["result"].clone())
    });
    assert_eq!(count["checkout"], renamed["checkout"]);
    let counted = settled_calls(&stand_in, offset);
    // One count job ends with its diff; a later poll may start a refresh.
    let one_count = counted
        .iter()
        .position(|line| line.contains(" diff "))
        .unwrap()
        + 1;
    assert!(
        searched.len() <= one_count,
        "search {searched:?} against count {:?}",
        &counted[..one_count]
    );
}

#[test]
fn file_search_git_add_costs_only_the_lane_check_and_ls_files() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    assert_eq!(search(fixture, &pane, "base")["total"], 1);
    write(&root, "added-later.txt", "untracked until added\n");
    git(&root, &["add", "--", "added-later.txt"]);

    let offset = lane_calls(&stand_in).len();
    let found = search(fixture, &pane, "added-later");
    assert_eq!(paths(&found["files"]), ["added-later.txt"]);
    assert_eq!(found["checkout"]["branch"], "main");
    let calls = settled_calls(&stand_in, offset);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(data_commands(&calls), ["ls-files"], "{calls:?}");
}

#[test]
fn file_search_stat_only_index_refresh_costs_only_the_lane_check_and_ls_files() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    write(&root, "clean.txt", "clean tracked file\n");
    git(&root, &["add", "--", "clean.txt"]);
    git(&root, &["commit", "-qm", "clean file"]);
    let fixture = &stand_in.fixture;
    assert_eq!(search(fixture, &pane, "clean")["total"], 1);
    let index = fs::read(root.join(".git/index")).unwrap();
    thread::sleep(Duration::from_millis(1100));
    write(&root, "clean.txt", "clean tracked file\n");
    git(&root, &["update-index", "-q", "--refresh"]);
    assert_ne!(fs::read(root.join(".git/index")).unwrap(), index);

    let offset = lane_calls(&stand_in).len();
    assert_eq!(search(fixture, &pane, "clean")["total"], 1);
    let calls = settled_calls(&stand_in, offset);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(data_commands(&calls), ["ls-files"], "{calls:?}");
}

fn related_history_fixture() -> (StandIn, PathBuf, String, Value) {
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    for path in ["src/open.rs", "src/peer.rs"] {
        write(&root, path, "first\n");
    }
    git(&root, &["add", "--", "src"]);
    git(&root, &["commit", "-qm", "two sources"]);
    let found = search(&stand_in.fixture, &pane, "open.rs");
    let id = file(&found, "src/open.rs")["id"].clone();
    (stand_in, root, pane, id)
}

#[test]
fn file_search_related_quick_history_completes_in_the_first_reply() {
    let _lock = test_lock();
    let (stand_in, _root, pane, id) = related_history_fixture();
    let offset = lane_calls(&stand_in).len();
    let reply = related_reply(&stand_in.fixture, &pane, &id);
    let result = &reply["result"];
    assert_eq!(result["partial"], false, "{reply}");
    assert!(result.get("retry_ms").is_none(), "{reply}");
    assert_eq!(paths(&result["together"]), ["src/peer.rs"]);
    assert_eq!(paths(&result["folder"]), ["src/peer.rs"]);
    let calls = settled_calls(&stand_in, offset);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(data_commands(&calls), ["log"], "{calls:?}");
}

#[test]
fn file_search_related_history_slower_than_the_hold_comes_on_a_retry() {
    let _lock = test_lock();
    let (stand_in, root, pane, id) = related_history_fixture();
    let stall = root.join(".git/stall-history");
    fs::write(&stall, "").unwrap();
    let first = related_reply(&stand_in.fixture, &pane, &id);
    assert_eq!(first["result"]["partial"], true, "{first}");
    assert_eq!(first["result"]["retry_ms"], 500);
    assert!(first["result"].get("together").is_none(), "{first}");
    assert_eq!(paths(&first["result"]["pair"]), Vec::<&str>::new());
    assert_eq!(paths(&first["result"]["folder"]), ["src/peer.rs"]);
    fs::remove_file(stall).unwrap();
    let result = related(&stand_in.fixture, &pane, &id);
    assert_eq!(paths(&result["together"]), ["src/peer.rs"]);
}

#[test]
fn file_search_related_failed_history_ends_the_wait_and_is_kept() {
    let _lock = test_lock();
    let (stand_in, root, pane, id) = related_history_fixture();
    fs::write(root.join(".git/fail-history"), "").unwrap();
    let offset = lane_calls(&stand_in).len();
    let first = related_reply(&stand_in.fixture, &pane, &id);
    let result = &first["result"];
    assert_eq!(result["partial"], false, "{first}");
    assert_eq!(result["together"], json!([]), "{first}");
    assert!(result.get("retry_ms").is_none(), "{first}");
    assert_eq!(paths(&result["folder"]), ["src/peer.rs"]);
    let failed = settled_calls(&stand_in, offset);
    assert_eq!(data_commands(&failed), ["log"], "{failed:?}");

    let offset = lane_calls(&stand_in).len();
    let again = related_reply(&stand_in.fixture, &pane, &id);
    assert_eq!(again["result"]["partial"], false, "{again}");
    assert_eq!(again["result"]["together"], json!([]));
    assert_eq!(settled_calls(&stand_in, offset), Vec::<String>::new());
}

/// The first complete reply, asking at most twice with the reply's retry
/// pause between, and how many replies it took.
fn complete_within_one_retry(ask: impl Fn() -> Value) -> (Value, usize) {
    let first = ask();
    if first["result"]["partial"] == false {
        return (first["result"].clone(), 1);
    }
    assert_eq!(first["result"]["retry_ms"], 500, "{first}");
    thread::sleep(Duration::from_millis(500));
    let second = ask();
    assert_eq!(
        second["result"]["partial"], false,
        "still partial after one retry: {first} then {second}"
    );
    (second["result"].clone(), 2)
}

fn count(fixture: &NamedFileServer, pane: &str) -> Value {
    until(|| {
        let reply = fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
        (reply["result"]["partial"] == false).then(|| reply["result"].clone())
    })
}

/// A checkout move that leaves the index as it is, after a search and a
/// count are kept: the kept count must not stand in for the facts it moved.
fn move_after_a_kept_count(stand_in: &StandIn, root: &Path, pane: &str, args: &[&str]) {
    let fixture = &stand_in.fixture;
    assert_eq!(search(fixture, pane, "base")["checkout"]["branch"], "main");
    assert_eq!(count(fixture, pane)["checkout"]["branch"], "main");
    let index = fs::read(root.join(".git/index")).unwrap();
    git(root, args);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
}

fn one_comparison(calls: &[String]) {
    let commands = data_commands(calls);
    assert_eq!(
        commands.iter().filter(|word| **word == "status").count(),
        1,
        "{calls:?}"
    );
    assert!(!commands.contains(&"ls-files"), "{calls:?}");
}

#[test]
fn file_search_checkout_follows_a_branch_rename_after_a_kept_count() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    move_after_a_kept_count(&stand_in, &root, &pane, &["branch", "-m", "renamed"]);

    let offset = lane_calls(&stand_in).len();
    let (renamed, replies) =
        complete_within_one_retry(|| search_reply(&stand_in.fixture, &pane, "base"));
    assert_eq!(renamed["checkout"]["branch"], "renamed", "{renamed}");
    assert_eq!(paths(&renamed["files"]), ["base.txt"]);
    let calls = settled_calls(&stand_in, offset);
    one_comparison(&calls);
    eprintln!("rename: {replies} replies, {} git processes", calls.len());
}

#[test]
fn file_search_related_checkout_follows_a_branch_rename_after_a_kept_count() {
    let _lock = test_lock();
    let (stand_in, root, pane, id) = related_history_fixture();
    let fixture = &stand_in.fixture;
    assert_eq!(related(fixture, &pane, &id)["checkout"]["branch"], "main");
    move_after_a_kept_count(&stand_in, &root, &pane, &["branch", "-m", "renamed"]);

    let offset = lane_calls(&stand_in).len();
    let (renamed, replies) = complete_within_one_retry(|| related_reply(fixture, &pane, &id));
    assert_eq!(renamed["checkout"]["branch"], "renamed", "{renamed}");
    assert_eq!(paths(&renamed["together"]), ["src/peer.rs"]);
    let calls = settled_calls(&stand_in, offset);
    assert_eq!(
        data_commands(&calls)
            .iter()
            .filter(|word| **word == "status")
            .count(),
        1,
        "{calls:?}"
    );
    eprintln!(
        "related rename: {replies} replies, {} git processes",
        calls.len()
    );
}

#[test]
fn file_search_checkout_follows_a_switch_to_a_new_branch_on_the_same_tree() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    move_after_a_kept_count(&stand_in, &root, &pane, &["switch", "-q", "-c", "other"]);

    let offset = lane_calls(&stand_in).len();
    let (switched, replies) =
        complete_within_one_retry(|| search_reply(&stand_in.fixture, &pane, "base"));
    assert_eq!(switched["checkout"]["branch"], "other", "{switched}");
    let calls = settled_calls(&stand_in, offset);
    one_comparison(&calls);
    eprintln!("switch: {replies} replies, {} git processes", calls.len());
}

#[test]
fn file_search_after_a_rename_shares_the_comparison_of_a_running_count() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    move_after_a_kept_count(&stand_in, &root, &pane, &["branch", "-m", "renamed"]);

    let stall = root.join(".git/stall");
    fs::write(&stall, "").unwrap();
    let offset = lane_calls(&stand_in).len();
    // The count answers from its kept report and starts the refresh, which
    // stalls; the search asked at the same moment joins it.
    fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
    let joined = search_reply(fixture, &pane, "base");
    assert_eq!(joined["result"]["partial"], true, "{joined}");
    fs::remove_file(stall).unwrap();
    assert_eq!(
        search(fixture, &pane, "base")["checkout"]["branch"],
        "renamed"
    );
    one_comparison(&settled_calls(&stand_in, offset));
}

#[test]
fn file_search_reads_a_failed_path_list_again_after_two_seconds() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    let fail = root.join(".git/fail-index");
    fs::write(&fail, "").unwrap();
    let start = Instant::now();
    let failed = search(fixture, &pane, "base");
    assert_eq!(failed["reason"], "git_failed", "{failed}");
    fs::remove_file(fail).unwrap();
    let calls = lane_calls(&stand_in);
    let again = search(fixture, &pane, "base");
    if start.elapsed() < Duration::from_secs(2) {
        assert_eq!(again["reason"], "git_failed", "{again}");
        assert_eq!(lane_calls(&stand_in), calls);
    }

    thread::sleep(Duration::from_millis(2100));
    let found = search(fixture, &pane, "base");
    assert_eq!(found["total"], 1, "{found}");
    assert!(found.get("reason").is_none(), "{found}");
}
