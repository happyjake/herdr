use super::*;
use crate::named_files::changes::checkouts::{card, commits, name_files};

fn search(fixture: &NamedFileServer, pane: &str, query: &str) -> Value {
    let reply = fixture.request("pane.work.search", json!({"pane_id":pane,"query":query}));
    assert_eq!(reply["result"]["type"], "pane_work_search", "{reply}");
    reply["result"].clone()
}

fn groups(answer: &Value) -> &[Value] {
    answer["groups"].as_array().map_or(&[], Vec::as_slice)
}

fn group<'a>(answer: &'a Value, name: &str) -> &'a Value {
    groups(answer)
        .iter()
        .find(|group| group["checkout"]["name"] == name)
        .unwrap_or_else(|| panic!("missing {name}: {answer}"))
}

fn whole(fixture: &NamedFileServer, pane: &str, query: &str) -> Value {
    until(|| {
        let answer = search(fixture, pane, query);
        (answer["partial"] == false).then_some(answer)
    })
}

fn family(fixture: &NamedFileServer, matches: &[usize]) -> (String, Vec<String>, Vec<PathBuf>) {
    let roots: Vec<_> = matches
        .iter()
        .enumerate()
        .map(|(n, total)| {
            let root = checkout(fixture, &format!("repo-{n:02}"));
            for i in 0..*total {
                fs::write(root.join(format!("needle-{i:03}.txt")), "tracked\n").unwrap();
            }
            commit(&root);
            root
        })
        .collect();
    let pane = fixture.pane_at(&roots[0]);
    let by = agent(fixture, &pane);
    let children = roots[1..]
        .iter()
        .map(|root| started(&by, &pane, root))
        .collect();
    by.stop();
    (pane, children, roots)
}

fn index_starts(stand_in: &StandIn) -> Vec<String> {
    lane_calls(stand_in)
        .into_iter()
        .filter(|line| line.contains(" ls-files --cached --deduplicate "))
        .collect()
}

fn read_events(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn work_search_uses_published_headers_while_status_is_stalled() {
    let _lock = test_lock();
    let mut observations = Vec::new();
    for stalled in 0..2 {
        let stand_in = stand_in(&[]);
        let fixture = &stand_in.fixture;
        let (pane, _, _) = family(fixture, &[7, 7]);
        let stalled_name = format!("repo-{stalled:02}");
        let healthy_name = format!("repo-{:02}", 1 - stalled);
        let stall = base(&stand_in).join(format!("stall-status-{stalled_name}"));
        fs::write(&stall, "").unwrap();
        let known = work_until(fixture, &pane, true, |reply| {
            sections(reply).len() == 2
                && section(reply, &healthy_name)["total"].is_number()
                && section(reply, &stalled_name).get("total").is_none()
        });
        let child = stand_in.child_matching(0, |line| {
            line.contains(&format!("/{stalled_name} ")) && line.contains(" status ")
        });
        let answer = search(fixture, &pane, "needle");
        let answer = if groups(&answer)
            .iter()
            .any(|group| group["checkout"]["name"] == healthy_name && group["total"] == 7)
        {
            answer
        } else {
            thread::sleep(Duration::from_millis(500));
            search(fixture, &pane, "needle")
        };
        assert!(alive(child));
        observations.push((stalled_name, healthy_name, known, answer));
        fs::remove_file(stall).unwrap();
        let settled = whole(fixture, &pane, "needle");
        assert_eq!(groups(&settled).len(), 2, "{settled}");
        for group in groups(&settled) {
            assert_eq!(group["files"].as_array().unwrap().len(), 5, "{group}");
        }
    }
    let actual: Vec<_> = observations
        .iter()
        .map(|(_, healthy, _, answer)| {
            let rows = groups(answer)
                .iter()
                .find(|group| group["checkout"]["name"] == *healthy)
                .and_then(|group| group["files"].as_array())
                .map_or(0, Vec::len);
            (groups(answer).len(), rows)
        })
        .collect();
    assert_eq!(actual, [(2, 5), (2, 5)]);
    for (stalled, healthy, known, answer) in observations {
        for name in [&stalled, &healthy] {
            assert_eq!(
                group(&answer, name)["checkout"],
                section(&known, name)["checkout"]
            );
        }
    }
}

#[test]
fn work_search_links_named_files_only_in_their_own_worktree() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    let path = "needle-named.txt";
    let unnamed = "needle-unnamed.txt";
    for path in [path, unnamed] {
        fs::write(root.join(path), "tracked\n").unwrap();
    }
    commit(&root);
    let sibling = linked(&root, "sibling");
    let pane = fixture.pane_at(&root);
    let reporter = agent(&fixture, &pane);
    started(&reporter, &pane, &sibling);
    reporter.stop();
    counted(&fixture, &pane, 2);

    let before = whole(&fixture, &pane, "needle");
    let row = file(group(&before, "checkout"), path);
    assert!(row.get("named").is_none(), "{before}");

    name_files(&fixture, &pane, &[format!("./{path}")]);
    let named = fixture.request("pane.files", json!({"pane_id":pane}));
    let named = &named["result"]["files"][0];
    assert_eq!(named["name"], path);

    let after = whole(&fixture, &pane, "needle");
    let own = group(&after, "checkout");
    let sibling = group(&after, "sibling");
    let hit = file(own, path);
    assert_eq!(hit["id"], row["id"], "{after}");
    assert_ne!(hit["id"], named["id"], "{after}");
    assert!(file(own, unnamed).get("named").is_none(), "{after}");
    let sibling_hit = file(sibling, path);
    assert_ne!(sibling_hit["id"], hit["id"], "{after}");
    assert!(sibling_hit.get("named").is_none(), "{after}");

    let sibling_reply = complete(
        &fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":"needle","checkout_id":sibling["checkout"]["id"]}),
    );
    assert_eq!(file(&sibling_reply["result"], path), sibling_hit);
    assert_eq!(hit["named"], named["id"], "{after}");
}

#[test]
fn searches_drop_a_named_id_after_its_alias_moves_to_another_worktree() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    let sibling = linked(&root, "sibling");
    let path = "base.txt";
    let alias = fixture.home.join("alias.txt");
    std::os::unix::fs::symlink(root.join(path), &alias).unwrap();
    let pane = fixture.pane_at(&root);
    let reporter = agent(&fixture, &pane);
    started(&reporter, &pane, &sibling);
    reporter.stop();
    counted(&fixture, &pane, 2);
    name_files(&fixture, &pane, &["~/alias.txt".into()]);

    let named =
        || fixture.request("pane.files", json!({"pane_id":pane}))["result"]["files"][0].clone();
    let before = named();
    assert_eq!(before["path"], "~/checkout/base.txt", "{before}");
    let search_rows = || {
        let scoped = complete(
            &fixture,
            "pane.file.search",
            json!({"pane_id":pane,"query":"base"}),
        );
        let grouped = whole(&fixture, &pane, "base");
        [
            ("pane.file.search", file(&scoped["result"], path).clone()),
            (
                "pane.work.search",
                file(group(&grouped, "checkout"), path).clone(),
            ),
        ]
    };
    let previous = search_rows();
    for (method, row) in &previous {
        assert_eq!(row["named"], before["id"], "{method}: {row}");
    }

    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(sibling.join(path), &alias).unwrap();
    let after = named();
    assert_eq!(after["id"], before["id"], "{after}");
    assert_eq!(after["path"], "~/sibling/base.txt", "{after}");

    let current = search_rows();
    for ((method, row), (_, previous)) in current.iter().zip(previous) {
        assert_eq!(row["id"], previous["id"], "{method}: {row}");
    }
    let stale: Vec<_> = current
        .iter()
        .filter(|(_, row)| row.get("named").is_some())
        .collect();
    assert!(stale.is_empty(), "stale Named IDs: {stale:?}");
}

#[test]
fn each_work_checkout_has_its_own_matches_and_row_limit() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let (pane, children, _) = family(&fixture, &[55, 7, 2]);
    let work = counted(&fixture, &pane, 3);
    let answer = whole(&fixture, &pane, "needle");
    assert_eq!(groups(&answer).len(), 3, "{answer}");
    assert_eq!(groups(&answer)[0]["checkout"]["name"], "repo-00");
    for (section, group) in sections(&work).iter().zip(groups(&answer)) {
        assert_eq!(section["checkout"], group["checkout"]);
    }
    for (name, total, rows) in [("repo-00", 55, 5), ("repo-01", 7, 5), ("repo-02", 2, 2)] {
        let group = group(&answer, name);
        assert_eq!(group["total"], total, "{group}");
        assert_eq!(group["files"].as_array().unwrap().len(), rows, "{group}");
        let rest = complete(
            &fixture,
            "pane.file.search",
            json!({"pane_id":pane,"query":"needle","checkout_id":group["checkout"]["id"]}),
        );
        assert_eq!(rest["result"]["total"], total, "{rest}");
        assert_eq!(
            group["files"],
            json!(&rest["result"]["files"].as_array().unwrap()[..rows])
        );
    }
    for child in children {
        close(&fixture, &child);
    }
    let single = whole(&fixture, &pane, "needle");
    assert_eq!(groups(&single).len(), 1, "{single}");
    assert_eq!(groups(&single)[0]["files"].as_array().unwrap().len(), 50);
}

#[test]
fn a_stalled_work_search_group_leaves_other_groups_whole() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_SEARCH_JOB_MS", "1500")]);
    let fixture = &stand_in.fixture;
    let (pane, _, roots) = family(fixture, &[2, 3, 4]);
    counted(fixture, &pane, 3);
    let stall = roots[1].join(".git/stall-index");
    fs::write(&stall, "").unwrap();
    let before = stand_in.calls().lines().count();
    let start = Instant::now();
    let first = search(fixture, &pane, "needle");
    assert!(start.elapsed() <= Duration::from_millis(750), "{first}");
    assert_eq!(first["partial"], true);
    let answer = until(|| {
        let answer = search(fixture, &pane, "needle");
        (groups(&answer).len() == 3
            && group(&answer, "repo-00")["total"] == 2
            && group(&answer, "repo-02")["total"] == 4)
            .then_some(answer)
    });
    let waiting = group(&answer, "repo-01");
    assert_eq!(waiting.as_object().unwrap().len(), 1, "{waiting}");
    assert_eq!(answer["partial"], true, "{answer}");
    assert_eq!(answer["retry_ms"], 500);
    assert_eq!(answer["pending"], 0);
    let child = stand_in.child_matching(before, |line| {
        line.contains("/repo-01 ") && line.contains(" ls-files ")
    });
    until(|| (!alive(child)).then_some(()));
    let answer = search(fixture, &pane, "needle");
    assert_eq!(answer["retry_ms"], 500, "{answer}");
    assert_eq!(
        group(&answer, "repo-01").as_object().unwrap().len(),
        1,
        "{answer}"
    );
    fs::remove_file(stall).unwrap();
    let answer = whole(fixture, &pane, "needle");
    assert_eq!(group(&answer, "repo-01")["total"], 3, "{answer}");
    assert!(answer.get("retry_ms").is_none(), "{answer}");
    fs::write(roots[1].join("another.txt"), "tracked\n").unwrap();
    commit(&roots[1]);
    fs::write(roots[1].join(".git/fail-index"), "").unwrap();
    let answer = whole(fixture, &pane, "another");
    let failed = group(&answer, "repo-01");
    assert_eq!(failed["reason"], "git_failed", "{failed}");
    assert!(failed.get("total").is_none(), "{failed}");
    assert!(answer.get("retry_ms").is_none(), "{answer}");
}

#[test]
fn a_new_question_stops_the_older_work_search_jobs() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_SEARCH_HOLD_MS", "2000")]);
    let fixture = &stand_in.fixture;
    let ping = fixture.request("ping", json!({}));
    assert_eq!(
        ping["result"]["capabilities"]["named_files"]["work_search"],
        true
    );
    let (pane, _, roots) = family(fixture, &[1, 1, 1]);
    counted(fixture, &pane, 3);
    for root in &roots[1..] {
        fs::write(root.join(".git/stall-index"), "").unwrap();
    }
    let address = fixture.server.as_ref().unwrap().ws_addr;
    let mut old = WsClient::connect(address, TEST_TOKEN);
    let mut new = WsClient::connect(address, TEST_TOKEN);
    let after = stand_in.calls().lines().count();
    old.send(&request(
        "pane.work.search",
        json!({"pane_id":pane,"query":"needle"}),
    ));
    let stalled: Vec<_> = roots[1..]
        .iter()
        .map(|root| {
            let name = root.file_name().unwrap().to_str().unwrap();
            stand_in.child_matching(after, |line| {
                line.contains(&format!("/{name} ")) && line.contains(" ls-files ")
            })
        })
        .collect();
    assert!(stalled.iter().all(|pid| alive(*pid)));
    let start = Instant::now();
    new.send(&request(
        "pane.file.search",
        json!({"pane_id":pane,"query":"base"}),
    ));
    let answer: Value = serde_json::from_str(&old.read_raw(Duration::from_secs(2))).unwrap();
    assert!(start.elapsed() < Duration::from_millis(450), "{answer}");
    assert_eq!(answer["result"]["partial"], true, "{answer}");
    until(|| stalled.iter().all(|pid| !alive(*pid)).then_some(()));
    let reply: Value = serde_json::from_str(&new.read_raw(Duration::from_secs(2))).unwrap();
    assert_eq!(reply["result"]["total"], 1, "{reply}");
}

#[test]
fn a_work_search_retry_reuses_ready_groups_without_git_or_ranking() {
    let _lock = test_lock();
    let temp = unique_test_dir();
    fs::create_dir_all(&temp).unwrap();
    let rank_log = temp.join("rank.log");
    let stand_in = stand_in(&[
        (
            "HERDR_TEST_WORK_SEARCH_RANK_LOG",
            rank_log.to_str().unwrap(),
        ),
        ("CHANGE_TEST_LOG_ENDS", "1"),
    ]);
    let fixture = &stand_in.fixture;
    let (pane, _, roots) = family(fixture, &[1, 1]);
    counted(fixture, &pane, 2);
    lane_quiet(&stand_in);
    let offset = lane_calls(&stand_in).len();
    let stall = roots[1].join(".git/stall-index");
    fs::write(&stall, "").unwrap();
    let answer = until(|| {
        let answer = search(fixture, &pane, "needle");
        (groups(&answer).len() == 2 && group(&answer, "repo-00")["total"] == 1).then_some(answer)
    });
    assert_eq!(answer["retry_ms"], 500);
    assert_eq!(read_events(&rank_log).len(), 1);
    fs::remove_file(stall).unwrap();
    let expected = whole(fixture, &pane, "needle");
    assert_eq!(read_events(&rank_log).len(), 2);
    let calls = lane_calls(&stand_in);
    assert_eq!(index_starts(&stand_in).len(), 2);
    assert!(!calls[offset..].iter().any(|call| call.contains(" status ")));
    thread::sleep(Duration::from_millis(500));
    let answer = search(fixture, &pane, "needle");
    assert_eq!(answer["groups"], expected["groups"]);
    assert_eq!(lane_calls(&stand_in), calls);
    assert_eq!(read_events(&rank_log).len(), 2);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn work_search_excludes_secret_rows_and_drops_kept_groups_outside_reach() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (pane, _, _) = family(fixture, &[1]);
    let old = checkout(fixture, "displaced");
    fs::write(old.join("needle.env"), "local\n").unwrap();
    fs::write(old.join("needle-visible.txt"), "tracked\n").unwrap();
    commit(&old);
    fs::write(old.join("base.txt"), "changed again\n").unwrap();
    fixture.reload("extra_secrets = ['needle.env']");
    name_file(fixture, &pane, &old.join("base.txt"));
    counted(fixture, &pane, 2);
    let before = whole(fixture, &pane, "needle");
    let held = group(&before, "displaced");
    assert_eq!(held["total"], 1, "{held}");
    assert_eq!(held["files"][0]["path"], "needle-visible.txt", "{held}");
    assert!(!before.to_string().contains("needle.env"));
    let id = &held["checkout"]["id"];

    let newer: Vec<_> = (0..16)
        .map(|n| {
            let root = fixture.home.join(format!("new-{n:02}"));
            repo(&root, "main");
            root.join("base.txt").display().to_string()
        })
        .collect();
    name_files(fixture, &pane, &newer);
    let answer = search(fixture, &pane, "needle");
    assert_eq!(group(&answer, "repo-00")["total"], 1, "{answer}");
    assert!(
        !answer.to_string().contains(id.as_str().unwrap()),
        "{answer}"
    );
    assert_eq!(
        code(&fixture.request(
            "pane.file.search",
            json!({"pane_id":pane,"query":"needle","checkout_id":id})
        )),
        "checkout_unknown"
    );
}

#[test]
fn work_search_limits_work_to_twelve_path_lists() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (pane, _, _) = family(fixture, &[1; 13]);
    let work = counted(fixture, &pane, 12);
    assert_eq!(work["more"], 1, "{work}");
    let answer = whole(fixture, &pane, "needle");
    assert_eq!(answer["more"], 1, "{answer}");
    assert_eq!(groups(&answer).len(), 12, "{answer}");
    let calls = index_starts(&stand_in);
    assert_eq!(calls.len(), 12, "{calls:#?}");
    for group in groups(&answer) {
        let name = group["checkout"]["name"].as_str().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|line| line.contains(&format!("/{name} ")))
                .count(),
            1,
            "{name}: {calls:#?}"
        );
    }
    assert_eq!(search(fixture, &pane, "needle")["groups"], answer["groups"]);
    assert_eq!(index_starts(&stand_in), calls);
}

#[test]
fn only_checkouts_counts_past_sixteen_and_printing_again_moves_reach() {
    let _lock = test_lock();
    let temp = unique_test_dir();
    fs::create_dir_all(&temp).unwrap();
    let log = temp.join("reach.log");
    let stand_in = stand_in(&[("HERDR_TEST_NAMED_REACH_LOG", log.to_str().unwrap())]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let pane = fixture.pane_at(&own);
    let roots: Vec<_> = (0..17)
        .map(|n| checkout(fixture, &format!("named-{n:02}")))
        .collect();
    name_file(fixture, &pane, &roots[2].join("base.txt"));
    let granted = checkouts(fixture, &pane);
    let row = |list: &Value, name: &str| {
        list["checkouts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .cloned()
    };
    let id = row(&granted, "named-02").unwrap()["id"].clone();
    for root in &roots {
        name_file(fixture, &pane, &root.join("base.txt"));
    }
    let list = checkouts(fixture, &pane);
    assert_eq!(list["cut"], 2, "{list}");
    assert_eq!(list["checkouts"].as_array().unwrap().len(), 16);
    for n in 0..17 {
        assert_eq!(
            row(&list, &format!("named-{n:02}")).is_some(),
            n >= 2,
            "{list}"
        );
    }
    name_file(fixture, &pane, &roots[0].join("base.txt"));
    let list = checkouts(fixture, &pane);
    assert_eq!(list["cut"], 2, "{list}");
    assert!(row(&list, "named-00").is_some(), "{list}");
    assert!(row(&list, "named-02").is_none(), "{list}");

    let before = read_events(&log).len();
    let reply = fixture.request("pane.changes", json!({"pane_id":pane,"checkout_id":id}));
    assert_eq!(code(&reply), "checkout_unknown", "{reply}");
    assert_eq!(&read_events(&log)[before..], ["15"]);
    fs::remove_dir_all(temp).unwrap();
}

fn origin(root: &Path, url: &str) {
    git(root, &["config", "--local", "remote.origin.url", url]);
}

#[test]
fn a_commit_card_reads_only_its_own_issue_tracker() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let other = checkout(fixture, "other");
    let outside = checkout(fixture, "outside");
    origin(&own, "git@github.com:Main/Project.git");
    origin(
        &other,
        "https://private-user:private-token@github.com/Other/Project.git",
    );
    origin(&outside, "git@github.com:Outside/Project.git");
    git(
        &own,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "See other/project#42 and outside/project#5",
        ],
    );
    let pane = fixture.pane_at(&own);
    name_file(fixture, &pane, &other.join("base.txt"));
    let id = commits(fixture, &pane)["landed"][0]["id"].clone();
    let origin_calls = || {
        lane_calls(&stand_in)
            .into_iter()
            .filter(|call| call.contains(" --get-all remote.origin.url"))
            .collect::<Vec<_>>()
    };
    let answer = card(fixture, &pane, &id);
    assert_eq!(
        answer["result"]["issue_base"],
        "https://github.com/Main/Project/issues/"
    );
    let calls = origin_calls();
    assert_eq!(calls.len(), 1, "{calls:#?}");
    assert!(calls[0].contains("/own "), "{calls:#?}");
    let warm_calls = lane_calls(&stand_in);
    assert_eq!(card(fixture, &pane, &id), answer);
    assert_eq!(lane_calls(&stand_in), warm_calls);
    assert_eq!(origin_calls(), calls);
    for forbidden in ["private-user", "private-token"] {
        assert!(!answer.to_string().contains(forbidden));
        let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
        for path in [log.with_file_name("named-files.log"), log] {
            assert!(!fs::read_to_string(path)
                .unwrap_or_default()
                .contains(forbidden));
        }
    }
}

#[test]
fn work_search_reuses_name_ranks_with_the_current_change_list() {
    let _lock = test_lock();
    let temp = unique_test_dir();
    fs::create_dir_all(&temp).unwrap();
    let rank_log = temp.join("rank.log");
    let mut first_rows = Vec::new();
    for count in [7, 80] {
        let stand_in = stand_in(&[
            (
                "HERDR_TEST_WORK_SEARCH_RANK_LOG",
                rank_log.to_str().unwrap(),
            ),
            ("CHANGE_TEST_LOG_ENDS", "1"),
        ]);
        let fixture = &stand_in.fixture;
        let (pane, _, roots) = family(fixture, &[count, 1]);
        let target = format!("needle-{:03}.txt", count - 1);
        fs::write(roots[0].join(&target), "edited\n").unwrap();
        counted(fixture, &pane, 2);
        lane_quiet(&stand_in);
        let before = whole(fixture, &pane, "needle");
        assert_eq!(groups(&before)[0]["files"][0]["path"], "needle-000.txt");
        let checkout = &groups(&before)[0]["checkout"]["id"];
        let changes = complete(
            fixture,
            "pane.changes",
            json!({"pane_id":pane,"checkout_id":checkout}),
        );
        let id = file(&changes["result"], &target)["id"].clone();
        lane_quiet(&stand_in);
        let git_before = lane_calls(&stand_in);
        let ranks_before = read_events(&rank_log);
        let after = whole(fixture, &pane, "needle");
        assert_eq!(groups(&after)[0]["total"], count);
        assert_eq!(lane_calls(&stand_in), git_before);
        assert_eq!(read_events(&rank_log), ranks_before);
        first_rows.push((target, id, groups(&after)[0]["files"][0].clone()));
    }
    fs::remove_dir_all(temp).unwrap();
    for (target, id, row) in first_rows {
        assert_eq!(row["path"], target, "{row}");
        assert_eq!(row["id"], id);
        assert_eq!(row["changed"], true);
    }
}

#[test]
fn work_search_keeps_a_finished_index_when_the_query_changes() {
    let _lock = test_lock();
    let temp = unique_test_dir();
    fs::create_dir_all(&temp).unwrap();
    let rank_log = temp.join("rank.log");
    let barrier = temp.join("hold-ranking");
    let stand_in = stand_in(&[
        (
            "HERDR_TEST_WORK_SEARCH_RANK_LOG",
            rank_log.to_str().unwrap(),
        ),
        (
            "HERDR_TEST_WORK_SEARCH_RANK_BARRIER",
            barrier.to_str().unwrap(),
        ),
        ("HERDR_TEST_SEARCH_HOLD_MS", "2000"),
    ]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    fs::write(root.join("file.txt"), "tracked\n").unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    counted(fixture, &pane, 1);

    fs::write(&barrier, "").unwrap();
    let address = fixture.server.as_ref().unwrap().ws_addr;
    let mut old = WsClient::connect(address, TEST_TOKEN);
    let mut new = WsClient::connect(address, TEST_TOKEN);
    old.send(&request(
        "pane.work.search",
        json!({"pane_id":pane,"query":"f"}),
    ));
    until(|| (read_events(&rank_log).len() == 1).then_some(()));
    assert_eq!(index_starts(&stand_in).len(), 1);

    new.send(&request(
        "pane.work.search",
        json!({"pane_id":pane,"query":"fi"}),
    ));
    let old = old.read_json(Duration::from_secs(2));
    assert_eq!(old["result"]["partial"], true, "{old}");
    fs::remove_file(barrier).unwrap();
    let first = new.read_json(Duration::from_secs(3));
    let result = if first["result"]["partial"] == false {
        first["result"].clone()
    } else {
        whole(fixture, &pane, "fi")
    };
    assert_eq!(groups(&result)[0]["files"][0]["path"], "file.txt");
    assert_eq!(index_starts(&stand_in).len(), 1);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn checkouts_walks_named_reach_once_when_marking_work() {
    let _lock = test_lock();
    let temp = unique_test_dir();
    fs::create_dir_all(&temp).unwrap();
    let log = temp.join("reach.log");
    let stand_in = stand_in(&[("HERDR_TEST_NAMED_REACH_LOG", log.to_str().unwrap())]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let pane = fixture.pane_at(&own);
    let paths: Vec<_> = (0..45)
        .map(|n| {
            let root = checkout(fixture, &format!("named-{n:02}"));
            root.join("base.txt").display().to_string()
        })
        .collect();
    name_files(fixture, &pane, &paths);
    let warmed = checkouts(fixture, &pane);
    assert_eq!(warmed["cut"], 16);
    assert_eq!(warmed["checkouts"].as_array().unwrap().len(), 16);
    let before = read_events(&log).len();
    let answer = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    assert_eq!(answer["result"]["cut"], 16);
    assert_eq!(&read_events(&log)[before..], ["31"]);
    fs::remove_dir_all(temp).unwrap();
}

fn origin_reads(stand_in: &StandIn) -> usize {
    lane_calls(stand_in)
        .iter()
        .filter(|line| line.contains(" --get-all remote.origin.url"))
        .count()
}

#[test]
fn work_search_cards_accept_only_well_formed_github_origins() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    origin(&own, "https://elsewhere.example?@github.com/Fixture/Own");
    let paths: Vec<_> = [
        "https://elsewhere.example?token=@github.com/Fixture/Query",
        "https://elsewhere.example#@github.com/Fixture/Fragment",
        "elsewhere.example?@github.com:Fixture/Scp",
        "https://elsewhere.example\n@github.com/Fixture/Control",
    ]
    .into_iter()
    .enumerate()
    .map(|(n, url)| {
        let root = checkout(fixture, &format!("other-{n}"));
        origin(&root, url);
        let pane = fixture.pane_at(&root);
        let id = commits(fixture, &pane)["landed"][0]["id"].clone();
        let answer = card(fixture, &pane, &id);
        assert_eq!(answer["result"]["type"], "pane_commit");
        assert!(answer["result"].get("issue_base").is_none());
        root.join("base.txt").display().to_string()
    })
    .collect();
    git(
        &own,
        &["commit", "--allow-empty", "-qm", "See Fixture/Example#1"],
    );
    let pane = fixture.pane_at(&own);
    name_files(fixture, &pane, &paths);
    let id = commits(fixture, &pane)["landed"][0]["id"].clone();
    let reply = card(fixture, &pane, &id);
    assert_eq!(reply["result"]["type"], "pane_commit");
    assert!(reply["result"].get("issue_base").is_none());
    assert_eq!(origin_reads(&stand_in), 5);

    let longest_owner = "a".repeat(39);
    let longest_name = "b".repeat(100);
    let longest_url = format!("https://github.com/{longest_owner}/{longest_name}.git/");
    let longest_repo = format!("{longest_owner}/{longest_name}");
    for (url, names) in [
        (
            "https://reader:token@GitHub.COM:443/Fixture/Https.git",
            "Fixture/Https",
        ),
        ("ssh://reader@github.com:22/Fixture/Ssh.git", "Fixture/Ssh"),
        ("reader@github.com:Fixture/Scp.git", "Fixture/Scp"),
        (&longest_url, &longest_repo),
    ] {
        origin(&own, url);
        let reply = until(|| {
            let reply = card(fixture, &pane, &id);
            reply["result"].get("issue_base").is_some().then_some(reply)
        });
        assert_eq!(
            reply["result"]["issue_base"],
            format!("https://github.com/{names}/issues/")
        );
    }
    for url in [
        format!("https://github.com/a{longest_owner}/Repo"),
        format!("https://github.com/Owner/b{longest_name}"),
        "https://github.com:/Fixture/Repo".into(),
        "https://github.com/Fixture/Repo ".into(),
        "https://github.com/Fixture/Repo\n".into(),
        "two@users@github.com:Fixture/Repo".into(),
    ] {
        origin(&own, &url);
        let reply = card(fixture, &pane, &id);
        assert_eq!(reply["result"]["type"], "pane_commit");
        assert!(reply["result"].get("issue_base").is_none());
    }
}

fn server_rss_kib(fixture: &NamedFileServer) -> u64 {
    let pid = fixture
        .server
        .as_ref()
        .unwrap()
        .child
        .child
        .process_id()
        .unwrap();
    let output = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn bounded_card(fixture: &NamedFileServer, pane: &str, id: &Value) -> (Value, usize) {
    use std::io::{BufRead, BufReader, Read as _};
    use std::os::unix::net::UnixStream;

    let path = &fixture.server.as_ref().unwrap().socket_path;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut socket = UnixStream::connect(path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        writeln!(
            socket,
            "{}",
            request("pane.commit.card", json!({"pane_id":pane,"id":id}))
        )
        .unwrap();
        let mut bytes = Vec::new();
        let size = BufReader::new(socket)
            .take(4097)
            .read_until(b'\n', &mut bytes)
            .expect("read a bounded commit card");
        assert!(size <= 4096, "commit card exceeded 4096 bytes");
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        if reply["result"]["pending"] != true {
            return (reply, size);
        }
        assert!(Instant::now() < deadline, "commit card stayed pending");
        thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn work_search_cards_bound_oversized_origin_reads_and_replies() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    let pane = fixture.pane_at(&root);
    let id = commits(&fixture, &pane)["landed"][0]["id"].clone();
    let before = card(&fixture, &pane, &id);
    assert_eq!(before["result"]["type"], "pane_commit");
    let baseline = server_rss_kib(&fixture);

    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(root.join(".git/config"))
        .unwrap();
    write!(config, "\n[remote \"origin\"]\n\turl = https://github.com/").unwrap();
    let chunk = vec![b'a'; 64 * 1024];
    for segment in 0..2 {
        if segment == 1 {
            config.write_all(b"/").unwrap();
        }
        for _ in 0..512 {
            config.write_all(&chunk).unwrap();
        }
    }
    writeln!(config).unwrap();
    drop(config);
    let mut size = 0;
    for _ in 0..3 {
        let (reply, bytes) = bounded_card(&fixture, &pane, &id);
        assert_eq!(reply["result"]["type"], "pane_commit");
        assert!(reply["result"].get("issue_base").is_none());
        size = size.max(bytes);
    }
    let resident = server_rss_kib(&fixture);
    let growth = resident.saturating_sub(baseline);
    eprintln!("oversized origin: largest card {size} bytes, server resident growth {growth} KiB");
    assert!(
        growth < 32 * 1024,
        "server retained {growth} KiB after opening the card"
    );
}

#[test]
fn work_search_cards_keep_the_newest_sixty_four_origins() {
    use crate::named_files::changes::checkouts::move_pane;

    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let roots: Vec<_> = (0..65)
        .map(|n| {
            let root = checkout(fixture, &format!("origin-{n:02}"));
            origin(&root, &format!("https://github.com/Fixture/Repo{n:02}.git"));
            root
        })
        .collect();
    let pane = fixture.pane_at(&roots[0]);
    let ask = |n: usize| {
        move_pane(fixture, &pane, &roots[n]);
        let id = commits(fixture, &pane)["landed"][0]["id"].clone();
        let reply = card(fixture, &pane, &id);
        assert_eq!(
            reply["result"]["issue_base"],
            format!("https://github.com/Fixture/Repo{n:02}/issues/")
        );
    };
    for n in 0..65 {
        ask(n);
    }
    assert_eq!(origin_reads(&stand_in), 65);
    ask(1);
    ask(64);
    assert_eq!(origin_reads(&stand_in), 65);
    ask(0);
    assert_eq!(origin_reads(&stand_in), 66);
}

#[test]
fn work_search_reads_a_failed_group_again_after_two_seconds() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (pane, _, roots) = family(fixture, &[1, 1]);
    counted(fixture, &pane, 2);
    let fail = roots[1].join(".git/fail-index");
    fs::write(&fail, "").unwrap();
    let start = Instant::now();
    let failed = whole(fixture, &pane, "needle");
    assert_eq!(group(&failed, "repo-01")["reason"], "git_failed");
    fs::remove_file(fail).unwrap();
    let calls = index_starts(&stand_in);
    let again = search(fixture, &pane, "needle");
    if start.elapsed() < Duration::from_secs(2) {
        assert_eq!(again["groups"], failed["groups"]);
        assert_eq!(index_starts(&stand_in), calls);
    }

    thread::sleep(Duration::from_millis(2100));
    let answer = until(|| {
        let answer = search(fixture, &pane, "needle");
        (group(&answer, "repo-01")["total"] == 1).then_some(answer)
    });
    assert!(group(&answer, "repo-01").get("reason").is_none());
    assert_eq!(group(&answer, "repo-00"), group(&failed, "repo-00"));
}

#[test]
fn work_search_stops_reads_for_groups_it_drops_or_reads_anew() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (pane, children, roots) = family(fixture, &[1, 1, 1]);
    counted(fixture, &pane, 3);
    for root in &roots[1..] {
        fs::write(root.join(".git/stall-index"), "").unwrap();
    }
    let list_of = |name: &'static str| {
        move |line: &str| line.contains(&format!("/{name} ")) && line.contains(" ls-files ")
    };
    search(fixture, &pane, "needle");
    let changed = stand_in.child_matching(0, list_of("repo-01"));
    let closed = stand_in.child_matching(0, list_of("repo-02"));
    // One checkout gets a new index and the other leaves the pane's work.
    fs::write(roots[1].join("needle-new.txt"), "tracked\n").unwrap();
    commit(&roots[1]);
    close(fixture, &children[1]);
    let after = stand_in.calls().lines().count();
    assert!(alive(changed) && alive(closed));

    let answer = search(fixture, &pane, "needle");
    let start = Instant::now();
    // Without a reader's withdrawal each read lives out its five-second lease.
    while alive(changed) || alive(closed) {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "an obsolete path read kept its checkout: {answer}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(alive(stand_in.child_matching(after, list_of("repo-01"))));
    fs::remove_file(roots[1].join(".git/stall-index")).unwrap();
    let answer = whole(fixture, &pane, "needle");
    assert_eq!(groups(&answer).len(), 2, "{answer}");
    assert_eq!(group(&answer, "repo-01")["total"], 2, "{answer}");
}

#[test]
fn work_search_takes_a_place_from_a_work_read_when_the_lane_is_full() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let worker = eight(fixture);
    let foreground: Vec<_> = (0..2)
        .map(|n| fixture.pane_at(&checkout(fixture, &format!("foreground-{n}"))))
        .collect();
    let searcher = fixture.pane_at(&checkout(fixture, "searched"));
    let stall = base(&stand_in).join("stall-status");
    fs::write(&stall, "").unwrap();
    work(fixture, &worker, true);
    until(|| (most_at_once(&stand_in, "status") == 2).then_some(()));
    for pane in &foreground {
        fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
    }
    until(|| (most_at_once(&stand_in, "status") == 4).then_some(()));

    let answer = until(|| {
        let answer = search(fixture, &searcher, "base");
        (answer["partial"] == false).then_some(answer)
    });
    assert_eq!(group(&answer, "searched")["total"], 1, "{answer}");
    fs::remove_file(stall).unwrap();
}

#[test]
fn work_search_reads_past_refused_paths_to_an_allowed_match() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let (pane, _, roots) = family(&fixture, &[0, 1]);
    let refused = fixture.home.join(".ssh");
    fs::create_dir(&refused).unwrap();
    for folder in ["a", "later"] {
        fs::create_dir(roots[0].join(folder)).unwrap();
    }
    for n in 0..21 {
        let name = format!("needle-{n:02}.txt");
        fs::write(roots[0].join("a").join(&name), "tracked\n").unwrap();
        fs::write(refused.join(name), "fixture\n").unwrap();
    }
    let allowed = "later/needle-allowed.txt";
    fs::write(roots[0].join(allowed), "tracked\n").unwrap();
    commit(&roots[0]);
    fs::remove_dir_all(roots[0].join("a")).unwrap();
    std::os::unix::fs::symlink(refused, roots[0].join("a")).unwrap();

    let answer = whole(&fixture, &pane, "needle");
    let group = group(&answer, "repo-00");
    assert_eq!(group["total"], 22, "{group}");
    let files = group["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{group}");
    assert_eq!(files[0]["path"], allowed, "{group}");
}

#[test]
fn work_search_finds_files_in_a_moved_linked_worktree_before_work_is_read() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "original");
    commit(&own);
    let moved = fixture.home.join("moved");
    fs::rename(linked(&own, "topic"), &moved).unwrap();
    let pane = fixture.pane_at(&moved);
    let answer = whole(&fixture, &pane, "base");
    let group = group(&answer, "moved");
    assert_eq!(group["total"], 1, "{answer}");
    let header = &group["checkout"];
    assert_eq!(header["repo"], "original", "{answer}");
    assert_eq!(header["branch"], "topic", "{answer}");
    assert_eq!(header["default_branch"], "main", "{answer}");
    assert_eq!(header["on_default"], false, "{answer}");
    let known = counted(&fixture, &pane, 1);
    assert_eq!(&section(&known, "moved")["checkout"], header);
}

#[test]
fn work_search_reads_a_refused_group_again_after_two_seconds() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (pane, _, roots) = family(fixture, &[1, 1]);
    counted(fixture, &pane, 2);
    let (git_dir, away) = (roots[1].join(".git"), roots[1].join("git-dir"));
    fs::write(git_dir.join("stall-index"), "").unwrap();
    search(fixture, &pane, "needle");
    let read = stand_in.child_matching(0, |line| {
        line.contains("/repo-01 ") && line.contains(" ls-files ")
    });
    // The folder resolves to another repository just as its read ends.
    fs::rename(&git_dir, &away).unwrap();
    std::os::unix::fs::symlink(&away, &git_dir).unwrap();
    fs::remove_file(git_dir.join("stall-index")).unwrap();
    until(|| (!alive(read)).then_some(()));
    thread::sleep(Duration::from_millis(500));
    fs::remove_file(&git_dir).unwrap();
    fs::rename(&away, &git_dir).unwrap();
    let refused = search(fixture, &pane, "needle");
    assert_eq!(refused["partial"], false, "{refused}");
    assert_eq!(groups(&refused).len(), 1, "{refused}");

    thread::sleep(Duration::from_millis(2100));
    let answer = until(|| {
        let answer = search(fixture, &pane, "needle");
        (groups(&answer).len() == 2 && answer["partial"] == false).then_some(answer)
    });
    assert_eq!(group(&answer, "repo-01")["total"], 1, "{answer}");
}

#[test]
fn work_search_stops_a_commit_confirmation_that_holds_its_checkout() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (pane, _, roots) = family(fixture, &[1]);
    counted(fixture, &pane, 1);
    let stall = base(&stand_in).join("stall-message");
    fs::write(&stall, "").unwrap();
    let hash = git(&roots[0], &["rev-parse", "HEAD"]).trim().to_owned();
    crate::named_files::changes::named_commits::print(fixture, &pane, &hash);
    fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":20,"named_files":true,"named_commits":true}),
    );
    let confirmation =
        stand_in.child_matching(0, |line| line.contains(" cat-file --batch-command"));
    assert!(alive(confirmation));

    let start = Instant::now();
    let answer = whole(fixture, &pane, "needle");
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "the search waited for the confirmation to give up"
    );
    assert_eq!(group(&answer, "repo-00")["total"], 1, "{answer}");
    fs::remove_file(stall).unwrap();
}

#[test]
fn work_search_stops_one_work_read_however_often_it_asks() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let worker = eight(fixture);
    let foreground: Vec<_> = (0..2)
        .map(|n| fixture.pane_at(&checkout(fixture, &format!("foreground-{n}"))))
        .collect();
    let (searcher, _, roots) = family(fixture, &[1, 1]);
    for root in &roots {
        fs::write(root.join(".git/stall-index"), "").unwrap();
    }
    let stall = base(&stand_in).join("stall-status");
    fs::write(&stall, "").unwrap();
    work(fixture, &worker, true);
    until(|| (most_at_once(&stand_in, "status") == 2).then_some(()));
    let work_reads: Vec<i32> = stand_in
        .calls()
        .lines()
        .filter(|line| line.contains(" status "))
        .map(|line| line.split('\t').next().unwrap().parse().unwrap())
        .collect();
    let left = || work_reads.iter().filter(|read| alive(**read)).count();
    assert_eq!((work_reads.len(), left()), (2, 2));
    for pane in &foreground {
        fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
    }
    until(|| (most_at_once(&stand_in, "status") == 4).then_some(()));

    until(|| {
        search(fixture, &searcher, "needle");
        (!index_starts(&stand_in).is_empty()).then_some(())
    });
    assert_eq!(left(), 1);
    // The checkout that waits for the other gets a new index, so a retry
    // has to ask for its paths anew.
    let started = index_starts(&stand_in);
    let waiting = usize::from(started[0].contains("/repo-00 "));
    fs::write(roots[waiting].join("needle-new.txt"), "tracked\n").unwrap();
    commit(&roots[waiting]);
    for _ in 0..4 {
        search(fixture, &searcher, "needle");
        thread::sleep(Duration::from_millis(150));
        assert_eq!(left(), 1, "a retry stopped another work read");
    }
    for root in &roots {
        fs::remove_file(root.join(".git/stall-index")).unwrap();
    }
    let answer = whole(fixture, &searcher, "needle");
    let name = format!("repo-0{waiting}");
    assert_eq!(group(&answer, &name)["total"], 2, "{answer}");
    fs::remove_file(stall).unwrap();
}
