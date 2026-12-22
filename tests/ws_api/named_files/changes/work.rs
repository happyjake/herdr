use super::checkouts::{
    base, checkouts, code, complete, lane_calls, lane_quiet, most_at_once, name_file, raw,
    stand_in as logged_git,
};
use super::*;
use crate::support::InPaneReporter;

#[path = "work/held.rs"]
mod held;

#[path = "work/facts.rs"]
mod facts;
#[path = "work/judgment.rs"]
mod judgment;
#[path = "work/refresh.rs"]
mod refresh;

#[path = "work/deleted.rs"]
mod deleted;
#[path = "work/discovery.rs"]
mod discovery;
#[path = "work/evidence.rs"]
mod evidence;
#[path = "work/names.rs"]
mod names;
#[path = "work/submodules.rs"]
mod submodules;
#[cfg(debug_assertions)]
#[path = "work/turns.rs"]
mod turns;
#[path = "work/work_search.rs"]
mod work_search;

fn stand_in(extra: &[(&str, &str)]) -> StandIn {
    let mut env = vec![("CHANGE_TEST_SKIP_NICE_LOG", "1")];
    env.extend_from_slice(extra);
    logged_git(&env)
}

pub(super) fn agent(fixture: &NamedFileServer, pane: &str) -> InPaneReporter {
    let server = fixture.server.as_ref().unwrap();
    let dir = server.base.join(pane.replace(':', "-"));
    let agent = InPaneReporter::write(&dir, "pi", &server.socket_path);
    let command = format!("/bin/sh '{}'", agent.command().replace('\'', "'\\''"));
    let sent = fixture.request("pane.send_text", json!({"pane_id":pane,"text":command}));
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    fixture.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    agent.wait_until_started(Duration::from_secs(20));
    until(|| {
        let reply = fixture.request("pane.get", json!({"pane_id":pane}));
        (reply["result"]["pane"]["agent"] == "pi").then_some(())
    });
    agent
}

pub(super) fn started(by: &InPaneReporter, parent: &str, cwd: &Path) -> String {
    let reply: Value =
        serde_json::from_str(&by.ok(&["workspace", "create", "--cwd", cwd.to_str().unwrap()]))
            .unwrap();
    let pane = &reply["result"]["root_pane"];
    assert_eq!(pane["started_by"], json!({"pane_id":parent}), "{reply}");
    pane["pane_id"].as_str().unwrap().to_owned()
}

pub(super) fn close(fixture: &NamedFileServer, pane: &str) {
    let reply = fixture.request("pane.close", json!({"pane_id":pane}));
    assert!(reply.get("error").is_none(), "{reply}");
}

fn checkout(fixture: &NamedFileServer, name: &str) -> PathBuf {
    let root = fixture.home.join(name);
    repo(&root, "main");
    fs::write(root.join("base.txt"), "changed\n").unwrap();
    root
}

fn linked(root: &Path, name: &str) -> PathBuf {
    let folder = root.parent().unwrap().join(name);
    git(
        root,
        &["worktree", "add", "-qb", name, folder.to_str().unwrap()],
    );
    folder
}

fn work(fixture: &NamedFileServer, pane: &str, count_only: bool) -> Value {
    let reply = fixture.request("pane.work", json!({"pane_id":pane,"count_only":count_only}));
    assert_eq!(reply["result"]["type"], "pane_work", "{reply}");
    checked(&reply["result"]).clone()
}

/// A client refuses a reply with more uncounted sections than `pending`.
fn checked(result: &Value) -> &Value {
    let uncounted = uncounted(result).len() as u64;
    assert!(
        result["sections"].is_null() || Some(uncounted) <= result["pending"].as_u64(),
        "{uncounted} sections wait for a count: {result}"
    );
    result
}

/// The sections that show no more than their header.
fn uncounted(result: &Value) -> Vec<&str> {
    sections(result)
        .iter()
        .filter(|section| section.get("total").is_none() && section.get("reason").is_none())
        .map(|section| section["checkout"]["name"].as_str().unwrap())
        .collect()
}

fn status_reads(stand_in: &StandIn, name: &str) -> usize {
    calls_to(stand_in, 0, name)
        .iter()
        .filter(|call| call.contains(" status "))
        .count()
}

fn sections(result: &Value) -> &[Value] {
    result["sections"].as_array().map_or(&[], Vec::as_slice)
}

fn section<'a>(result: &'a Value, name: &str) -> &'a Value {
    sections(result)
        .iter()
        .find(|section| section["checkout"]["name"] == name)
        .unwrap_or_else(|| panic!("missing {name}: {result}"))
}

fn names(result: &Value) -> Vec<&str> {
    sections(result)
        .iter()
        .map(|section| section["checkout"]["name"].as_str().unwrap())
        .collect()
}

fn work_until(
    fixture: &NamedFileServer,
    pane: &str,
    count_only: bool,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let result = work(fixture, pane, count_only);
        if ready(&result) {
            return result;
        }
        assert!(Instant::now() < end, "NOT complete after 20 s: {result}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn counted(fixture: &NamedFileServer, pane: &str, n: usize) -> Value {
    work_until(fixture, pane, true, |reply| {
        sections(reply).len() == n && reply["pending"] == 0
    })
}

fn listed_work(fixture: &NamedFileServer, pane: &str, n: usize) -> Value {
    work_until(fixture, pane, false, |reply| {
        sections(reply).len() == n
            && reply["pending"] == 0
            && sections(reply)
                .iter()
                .all(|section| section["files"].is_array())
    })
}

fn eight(fixture: &NamedFileServer) -> String {
    let own = checkout(fixture, "own");
    let parent = fixture.pane_at(&own);
    let by = agent(fixture, &parent);
    for index in 1..8 {
        let root = checkout(fixture, &format!("checkout-{index}"));
        started(&by, &parent, &root);
    }
    by.stop();
    parent
}

// 1. A stalled checkout cannot hold up the reply or the other seven jobs.
#[test]
fn a_stalled_work_checkout_leaves_seven_counted_within_three_asks() {
    let _lock = test_lock();
    let result = stall_with_seven_counted("stall-status-checkout-1", 8);
    let section = section(&result, "checkout-1");
    assert_eq!(section["why"], json!(["started"]));
    assert_eq!(section["checkout"]["branch"], "main");
    assert_eq!(section["checkout"]["default_branch"], "main");
    for key in [
        "total",
        "hidden",
        "ahead",
        "changed_ms",
        "age_ms",
        "files",
        "reason",
    ] {
        assert!(section.get(key).is_none(), "{section}");
    }
}

#[test]
fn a_stalled_work_checkout_with_unknown_facts_is_pending_without_a_section() {
    let _lock = test_lock();
    let result = stall_with_seven_counted("stall-worktrees-checkout-1", 7);
    assert!(!names(&result).contains(&"checkout-1"), "{result}");
}

fn stall_with_seven_counted(flag: &str, size: usize) -> Value {
    let stand_in = stand_in(&[]);
    let pane = eight(&stand_in.fixture);
    fs::write(base(&stand_in).join(flag), "").unwrap();
    let start = Instant::now();
    let mut result = work(&stand_in.fixture, &pane, true);
    let first = start.elapsed();
    assert!(first <= Duration::from_millis(300), "first reply {first:?}");
    for _ in 1..3 {
        if sections(&result).len() == size && result["total"] == 7 && result["pending"] == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(800));
        result = work(&stand_in.fixture, &pane, true);
    }
    let header = if size == 8 {
        "header known"
    } else {
        "header pending"
    };
    if result["total"] == 7 && result["pending"] == 1 && sections(&result).len() == size {
        eprintln!(
            "test result timing ({header}): first reply {first:?}, seven counted by {:?}",
            start.elapsed()
        );
    } else {
        eprintln!(
            "test result timing ({header}): first reply {first:?}, NOT complete after {:?}",
            start.elapsed()
        );
    }
    assert_eq!(sections(&result).len(), size, "{result}");
    assert_eq!(result["pending"], 1, "{result}");
    assert_eq!(result["total"], 7, "{result}");
    assert_eq!(result["partial"], true, "{result}");
    assert_eq!(result["retry_ms"], 500, "{result}");
    result
}

// 2. Data commands overlap on distinct checkouts.
#[test]
fn work_jobs_run_for_two_checkouts_at_the_same_time() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let pane = eight(&stand_in.fixture);
    fs::write(base(&stand_in).join("delay-status"), "0.15").unwrap();
    let report = counted(&stand_in.fixture, &pane, 8);
    assert_eq!(report["total"], 8, "{report}");
    assert_eq!(most_at_once(&stand_in, "status"), 2, "{}", stand_in.calls());
}

// 3. Two occupied work slots leave room for an ordinary changes request.
#[test]
fn work_fill_reserves_lane_space_for_changes() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let pane = eight(&stand_in.fixture);
    fs::write(base(&stand_in).join("stall-status"), "").unwrap();
    work(&stand_in.fixture, &pane, true);
    until(|| (most_at_once(&stand_in, "status") >= 2).then_some(()));
    let reply = stand_in
        .fixture
        .request("pane.changes", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["type"], "pane_changes", "{reply}");
}

#[test]
fn work_yields_a_slot_when_reserved_places_are_already_in_use() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let pane = eight(fixture);
    let foreground: Vec<_> = (0..3)
        .map(|index| fixture.pane_at(&checkout(fixture, &format!("foreground-{index}"))))
        .collect();
    fs::write(base(&stand_in).join("stall-status"), "").unwrap();
    work(fixture, &pane, true);
    until(|| (most_at_once(&stand_in, "status") == 2).then_some(()));
    for id in &foreground[..2] {
        let answer = fixture.request("pane.changes", json!({"pane_id":id,"count_only":true}));
        assert_eq!(answer["result"]["type"], "pane_changes", "{answer}");
    }
    until(|| (most_at_once(&stand_in, "status") == 4).then_some(()));
    let answer = fixture.request(
        "pane.changes",
        json!({"pane_id":foreground[2],"count_only":true}),
    );
    assert_eq!(answer["result"]["type"], "pane_changes", "{answer}");
}

// 4. Both live and closed links can lead to the asker; only live panes sit somewhere.
#[test]
fn work_family_includes_grandchildren_through_a_closed_starter() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.pane_at(&checkout(&fixture, "own"));
    let by_root = agent(&fixture, &root);
    let mid = started(&by_root, &root, &checkout(&fixture, "middle"));
    let by_mid = agent(&fixture, &mid);
    let leaf = started(&by_mid, &mid, &checkout(&fixture, "leaf"));
    let result = counted(&fixture, &root, 3);
    assert_eq!(section(&result, "leaf")["panes"][0]["id"], leaf);
    assert_eq!(section(&result, "middle")["panes"][0]["id"], mid);
    close(&fixture, &mid);
    let result = work(&fixture, &root, true);
    assert_eq!(names(&result), ["own", "leaf"]);
    assert_eq!(section(&result, "leaf")["panes"][0]["id"], leaf);
    close(&fixture, &leaf);
    assert_eq!(names(&work(&fixture, &root, true)), ["own"]);
}

// 5. Reach through a repository alone gives no reason to list its worktrees.
#[test]
fn work_leaves_out_a_dirty_sibling_with_no_family_or_named_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    let neighbor = linked(&root, "neighbor");
    fs::write(neighbor.join("base.txt"), "somebody else's work\n").unwrap();
    fixture.pane_at(&neighbor);
    let pane = fixture.pane_at(&root);
    assert_eq!(names(&counted(&fixture, &pane, 1)), ["own"]);
    assert!(checkouts(&fixture, &pane)["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["name"] == "neighbor"));
}

// 6. A named file qualifies exactly while it is an allowed changed row.
#[test]
fn work_named_section_appears_with_a_change_and_disappears_when_it_lands() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_SECTION_REFRESH_MS", "250")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let other = checkout(fixture, "named");
    name_file(fixture, &pane, &other.join("base.txt"));
    let result = counted(fixture, &pane, 2);
    assert_eq!(section(&result, "named")["why"], json!(["named"]));
    assert_eq!(section(&result, "named")["total"], 1);
    commit(&other);
    let result = work_until(fixture, &pane, true, |result| {
        result["pending"] == 0 && names(result) == ["own"]
    });
    assert_eq!(result["total"], 1, "{result}");
}

// 7. Counting skips line-count commands.
#[test]
fn work_count_only_runs_no_line_counts_or_file_rows() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let pane = eight(&stand_in.fixture);
    let result = counted(&stand_in.fixture, &pane, 8);
    assert_eq!(result["total"], 8, "{result}");
    lane_quiet(&stand_in);
    let calls = lane_calls(&stand_in);
    assert!(
        calls.iter().any(|call| call.contains(" --raw ")),
        "{calls:#?}"
    );
    assert!(
        !calls.iter().any(|call| call.contains(" --numstat ")),
        "{calls:#?}"
    );
    assert!(sections(&result)
        .iter()
        .all(|entry| entry.get("files").is_none() && entry.get("cut").is_none()));
}

fn changed_ids(fixture: &NamedFileServer, pane: &str, checkout: &Value, file: &Value) {
    let params = json!({"pane_id":pane,"checkout_id":checkout,"count_only":true});
    let changes = complete(fixture, "pane.changes", params);
    assert_eq!(&changes["result"]["checkout"]["id"], checkout, "{changes}");
    let search = complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":pane,"checkout_id":checkout,"query":"base"}),
    );
    assert_eq!(search["result"]["type"], "pane_file_search", "{search}");
    let open = open(fixture, pane, file);
    assert_eq!(&open["result"]["id"], file, "{open}");
    assert!(open["result"]["patch"].is_string(), "{open}");
}

fn refused_ids(fixture: &NamedFileServer, pane: &str, checkout: &Value, file: &Value) {
    for method in ["pane.changes", "pane.file.search"] {
        let params = if method == "pane.changes" {
            json!({"pane_id":pane,"checkout_id":checkout})
        } else {
            json!({"pane_id":pane,"checkout_id":checkout,"query":"base"})
        };
        assert_eq!(code(&fixture.request(method, params)), "checkout_unknown");
    }
    let params = json!({"pane_id":pane,"id":file});
    assert_eq!(
        code(&fixture.request("pane.change.open", params)),
        "change_unknown"
    );
}

fn marked_work(fixture: &NamedFileServer, pane: &str) -> Vec<Value> {
    let mut ids: Vec<_> = checkouts(fixture, pane)["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["work"] == true)
        .map(|row| row["id"].clone())
        .collect();
    ids.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    ids
}

// 8. Grants are pane-local. Section membership and repository reach are distinct.
#[test]
fn work_ids_and_marks_follow_reach_after_a_started_pane_closes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let pane = fixture.pane_at(&own);
    let stranger = fixture.pane_at(&own);
    let by = agent(&fixture, &pane);
    let separate = checkout(&fixture, "separate");
    let second_pane = started(&by, &pane, &separate);
    let sibling = linked(&own, "sibling");
    fs::write(sibling.join("base.txt"), "sibling changed\n").unwrap();
    let sibling_pane = started(&by, &pane, &sibling);
    let list = listed_work(&fixture, &pane, 3);
    let mut ids = Vec::new();
    for row in sections(&list) {
        let checkout = &row["checkout"]["id"];
        let file = &row["files"][0]["id"];
        changed_ids(&fixture, &pane, checkout, file);
        refused_ids(&fixture, &stranger, checkout, file);
        ids.push(checkout.clone());
    }
    ids.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    assert_eq!(marked_work(&fixture, &pane), ids);
    close(&fixture, &second_pane);
    let second = section(&list, "separate");
    refused_ids(
        &fixture,
        &pane,
        &second["checkout"]["id"],
        &second["files"][0]["id"],
    );
    assert_eq!(names(&work(&fixture, &pane, true)), ["own", "sibling"]);
    close(&fixture, &sibling_pane);
    let sibling = section(&list, "sibling");
    changed_ids(
        &fixture,
        &pane,
        &sibling["checkout"]["id"],
        &sibling["files"][0]["id"],
    );
    assert_eq!(names(&work(&fixture, &pane, true)), ["own"]);
    assert_eq!(
        marked_work(&fixture, &pane),
        [section(&list, "own")["checkout"]["id"].clone()]
    );
}

// 9. The wire artifacts describe the method, and neither trace logs row data.
#[test]
fn work_capability_schema_and_docs_describe_the_call_and_trace_keeps_names_private() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "private-repository-token");
    let pane = fixture.pane_at(&root);
    let by = agent(&fixture, &pane);
    let child = linked(&root, "private-branch-token");
    fs::write(child.join("private-file-token.txt"), "test\n").unwrap();
    let child = started(&by, &pane, &child);
    fixture.request(
        "pane.rename",
        json!({"pane_id":child,"label":"private-label-token"}),
    );
    let caps = fixture.request("ping", json!({}));
    let caps = &caps["result"]["capabilities"]["named_files"];
    assert_eq!(caps["work"], true);
    assert_eq!(caps["work"], caps["checkouts"]);
    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    let paths = [log.with_file_name("named-files.log"), log];
    let before = paths
        .each_ref()
        .map(|path| fs::read(path).unwrap_or_default());
    let result = listed_work(&fixture, &pane, 2);
    assert_eq!(
        section(&result, "private-branch-token")["panes"][0]["label"],
        "private-label-token"
    );
    for (path, before) in paths.iter().zip(before) {
        let after = fs::read(path).unwrap_or_default();
        let added =
            String::from_utf8_lossy(after.strip_prefix(before.as_slice()).unwrap_or(&after));
        for token in [
            "private-repository-token",
            "private-branch-token",
            "private-file-token",
            "private-label-token",
        ] {
            assert!(!added.contains(token), "{token}");
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema = fs::read_to_string(root.join("docs/next/api/herdr-api.schema.json")).unwrap();
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let request = schema["schemas"]["request"]["oneOf"].as_array().unwrap();
    let method = request
        .iter()
        .find(|row| row["properties"]["method"]["const"] == "pane.work")
        .unwrap();
    let target = method["properties"]["params"]["$ref"].as_str().unwrap();
    let params = schema.pointer(target.strip_prefix('#').unwrap()).unwrap();
    assert_eq!(params["required"], json!(["pane_id"]));
    assert_eq!(params["properties"]["count_only"]["default"], false);
    let success = &schema["schemas"]["success_response"];
    assert_eq!(
        success["$defs"]["NamedFilesCapability"]["properties"]["work"]["type"],
        "boolean"
    );
    assert!(success.to_string().contains("\"pane_work\""));
    let doc =
        fs::read_to_string(root.join("docs/next/website/src/content/docs/socket-api.mdx")).unwrap();
    for term in [
        "capabilities.named_files.work",
        "pane.work",
        "changed_ms",
        "no_checkout",
        "git_failed",
    ] {
        assert!(doc.contains(term), "{term}");
    }
    fixture.reload("enabled = false");
    assert_eq!(
        code(&fixture.request("pane.work", json!({"pane_id":pane}))),
        "named_files_off"
    );
}

// 10. A starter can have work even when its own folder is outside a repository.
#[test]
fn work_outside_git_lists_a_started_checkout_without_reason() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let by = agent(&fixture, &pane);
    started(&by, &pane, &checkout(&fixture, "started"));
    let result = counted(&fixture, &pane, 1);
    assert_eq!(names(&result), ["started"]);
    assert_eq!(sections(&result)[0]["why"], json!(["started"]));
    assert!(result.get("reason").is_none(), "{result}");
}

fn calls_to(stand_in: &StandIn, since: usize, name: &str) -> Vec<String> {
    let suffix = format!("/{name}");
    lane_calls(stand_in)
        .into_iter()
        .skip(since)
        .filter(|call| call.split_whitespace().any(|arg| arg.ends_with(&suffix)))
        .collect()
}

// 11. A reached checkout with no changed Named file has its own listing cadence.
#[test]
fn work_non_section_is_listed_again_only_after_a_new_name_or_its_period() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_WORK_NAMED_REFRESH_MS", "2500"),
    ]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let candidate = checkout(fixture, "candidate");
    fs::write(candidate.join("untouched.txt"), "committed\n").unwrap();
    commit(&candidate);
    name_file(fixture, &pane, &candidate.join("base.txt"));
    counted(fixture, &pane, 1);
    lane_quiet(&stand_in);
    let before = lane_calls(&stand_in).len();
    for _ in 0..2 {
        counted(fixture, &pane, 1);
    }
    lane_quiet(&stand_in);
    assert!(calls_to(&stand_in, before, "candidate").is_empty());
    name_file(fixture, &pane, &candidate.join("untouched.txt"));
    work_until(fixture, &pane, true, |_| {
        !calls_to(&stand_in, before, "candidate").is_empty()
    });
    lane_quiet(&stand_in);
    let before = lane_calls(&stand_in).len();
    thread::sleep(Duration::from_millis(2600));
    work_until(fixture, &pane, true, |_| {
        !calls_to(&stand_in, before, "candidate").is_empty()
    });
}

// 12. The own section has the full existing list limit.
#[test]
fn work_returns_all_three_hundred_rows_of_the_own_checkout() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    for index in 0..299 {
        fs::write(root.join(format!("new-{index:03}.txt")), "new\n").unwrap();
    }
    let pane = fixture.pane_at(&root);
    let list = listed_work(&fixture, &pane, 1);
    let own = section(&list, "own");
    assert_eq!(own["total"], 300);
    assert_eq!(own["files"].as_array().unwrap().len(), 300);
    assert!(own.get("cut").is_none());
    assert_eq!(own["files"], listed(&fixture, &pane)["files"]);
}

// 13. Only own is refreshed when the other seven counts are younger than 15 s.
#[test]
fn work_warm_count_runs_git_for_own_checkout_only() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let pane = eight(&stand_in.fixture);
    assert!(
        lane_calls(&stand_in).is_empty(),
        "work started before any request"
    );
    assert_eq!(counted(&stand_in.fixture, &pane, 8)["total"], 8);
    lane_quiet(&stand_in);
    thread::sleep(Duration::from_millis(2100));
    let offset = lane_calls(&stand_in).len();
    assert_eq!(work(&stand_in.fixture, &pane, true)["total"], 8);
    until(|| (lane_calls(&stand_in).len() > offset).then_some(()));
    lane_quiet(&stand_in);
    let calls = lane_calls(&stand_in);
    let own = calls_to(&stand_in, offset, "own");
    assert!(!own.is_empty(), "{calls:#?}");
    assert_eq!(&calls[offset..], own.as_slice());
    eprintln!(
        "warm work count: {} git processes for own; 0 for seven others",
        own.len()
    );
}

#[test]
fn work_leaves_a_refused_family_checkout_out_of_both_sections_and_counts() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let by = agent(fixture, &pane);
    started(&by, &pane, &checkout(fixture, "restricted"));
    fixture.reload("extra_secrets = ['restricted']");
    let result = counted(fixture, &pane, 1);
    assert_eq!(names(&result), ["own"]);
    assert_eq!(result["total"], 1);
    assert_eq!(result["more"], 0);
    assert!(calls_to(&stand_in, 0, "restricted").is_empty());
    assert!(!checkouts(fixture, &pane)["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["name"] == "restricted"));
}

#[test]
fn work_reads_the_list_with_an_index_lock_present_and_preserves_the_index() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let index = root.join(".git/index");
    let lock = root.join(".git/index.lock");
    fs::write(&lock, "fixture lock").unwrap();
    let before = fs::read(&index).unwrap();
    assert_eq!(listed_work(fixture, &pane, 1)["total"], 1);
    lane_quiet(&stand_in);
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "fixture lock");
    assert!(lane_calls(&stand_in)
        .iter()
        .all(|line| line.split('\t').nth(1) == Some("0")));
}

#[test]
fn work_before_the_own_checkout_is_known_has_the_exact_reply() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let root = checkout(&stand_in.fixture, "own");
    let pane = stand_in.fixture.pane_at(&root);
    fs::write(root.join(".git/stall"), "").unwrap();
    assert_eq!(
        raw(&stand_in.fixture, "pane.work", json!({"pane_id":pane})),
        r#"{"id":"named-file-test","result":{"type":"pane_work","partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}}"#
    );
}

#[test]
fn work_healthy_retry_settles_without_restarting_a_fresh_count() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "healthy"));
    let first = work(fixture, &pane, true);
    if first["partial"] == true {
        assert_eq!(first["retry_ms"], 500);
    }
    lane_quiet(&stand_in);
    let before = lane_calls(&stand_in).len();
    thread::sleep(Duration::from_millis(500));
    let second = work(fixture, &pane, true);
    assert_eq!(second["partial"], false, "{second}");
    assert!(second.get("retry_ms").is_none(), "{second}");
    assert_eq!(second["total"], 1, "{second}");
    lane_quiet(&stand_in);
    assert!(calls_to(&stand_in, before, "healthy").is_empty());
}

fn work_after_cold_failure(stand_in: &StandIn, pane: &str) -> Value {
    let fixture = &stand_in.fixture;
    let mut reply = work(fixture, pane, true);
    for _ in 1..3 {
        if reply["partial"] == false {
            break;
        }
        thread::sleep(Duration::from_millis(500));
        reply = work(fixture, pane, true);
    }
    assert_eq!(
        reply["partial"], false,
        "NOT complete within three asks: {reply}"
    );
    assert_eq!(reply["pending"], 0, "{reply}");
    assert!(reply.get("retry_ms").is_none(), "{reply}");
    lane_quiet(stand_in);
    let before = lane_calls(stand_in).len();
    let repeated = work(fixture, pane, true);
    assert_eq!(repeated["reason"], reply["reason"], "{repeated}");
    assert_eq!(repeated["partial"], false, "{repeated}");
    lane_quiet(stand_in);
    assert!(calls_to(stand_in, before, "broken").is_empty());
    reply
}

#[test]
fn work_started_checkout_failure_before_facts_settles_without_a_section() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let by = agent(fixture, &pane);
    let broken = checkout(fixture, "broken");
    started(&by, &pane, &broken);
    fs::write(broken.join(".git/HEAD"), format!("{}\n", "7".repeat(40))).unwrap();
    let result = work_after_cold_failure(&stand_in, &pane);
    assert_eq!(names(&result), ["own"]);
    assert_eq!(result["total"], 1);
    assert!(result.get("reason").is_none());
}

#[test]
fn work_own_failure_before_facts_settles_with_top_level_reason_and_other_work() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let broken = checkout(fixture, "broken");
    let pane = fixture.pane_at(&broken);
    let by = agent(fixture, &pane);
    started(&by, &pane, &checkout(fixture, "started"));
    fs::write(broken.join(".git/HEAD"), format!("{}\n", "7".repeat(40))).unwrap();
    let result = work_after_cold_failure(&stand_in, &pane);
    assert_eq!(result["reason"], "git_failed");
    assert_eq!(names(&result), ["started"]);
    assert_eq!(result["total"], 1);
}

#[test]
fn work_outside_git_with_no_qualifying_checkout_has_no_checkout_reason() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let reply = work_until(&fixture, &pane, true, |reply| {
        reply["reason"] == "no_checkout"
    });
    assert_eq!(reply["sections"], json!([]));
    assert_eq!(reply["total"], 0);
    assert_eq!(reply["hidden"], 0);
    assert_eq!(reply["pending"], 0);
    assert_eq!(reply["more"], 0);
    assert_eq!(reply["partial"], false);
    assert!(reply.get("retry_ms").is_none());
}

#[test]
fn work_git_failure_is_settled_and_keeps_other_sections_counted() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let by = agent(fixture, &pane);
    started(&by, &pane, &checkout(fixture, "broken"));
    started(&by, &pane, &checkout(fixture, "ok"));
    fs::write(base(&stand_in).join("fail-status-broken"), "").unwrap();
    let result = counted(fixture, &pane, 3);
    assert_eq!(result["total"], 2);
    assert_eq!(result["pending"], 0);
    let broken = section(&result, "broken");
    assert_eq!(broken["reason"], "git_failed");
    for key in ["total", "hidden", "age_ms", "ahead", "changed_ms", "files"] {
        assert!(broken.get(key).is_none(), "{broken}");
    }
    assert_eq!(section(&result, "ok")["total"], 1);
}

#[test]
fn work_merges_all_reasons_and_lists_the_three_newest_family_panes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    let pane = fixture.pane_at(&root);
    let by = agent(&fixture, &pane);
    let mut panes = Vec::new();
    for index in 0..4 {
        let child = started(&by, &pane, &root);
        let label = format!("child-{index}");
        fixture.request("pane.rename", json!({"pane_id":child,"label":label}));
        panes.push(json!({"id":child,"label":label}));
    }
    by.stop();
    name_file(&fixture, &pane, &root.join("base.txt"));
    let result = counted(&fixture, &pane, 1);
    let row = section(&result, "own");
    assert_eq!(row["why"], json!(["own", "started", "named"]));
    assert_eq!(
        row["panes"],
        json!(panes.into_iter().rev().take(3).collect::<Vec<_>>())
    );
    assert_eq!(row["total"], 1);
}

#[test]
fn work_orders_own_then_file_mtime_and_head_movement_then_unchanged_and_pending() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let by = agent(fixture, &pane);
    let ahead = checkout(fixture, "ahead");
    git(&ahead, &["checkout", "-qb", "topic"]);
    git(&ahead, &["add", "-A"]);
    let commit_time = 1_700_000_000_u64;
    let date = format!("@{commit_time} +0000");
    assert!(git_command(&ahead)
        .args(["commit", "-qm", "commit on topic"])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .status()
        .unwrap()
        .success());
    started(&by, &pane, &ahead);
    let edited = checkout(fixture, "edited");
    let edit_time = commit_time + 60;
    fs::File::open(edited.join("base.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(edit_time)))
        .unwrap();
    started(&by, &pane, &edited);
    let mut clean = Vec::new();
    for name in ["clean-a", "clean-b"] {
        let folder = fixture.home.join(name);
        repo(&folder, "main");
        started(&by, &pane, &folder);
        clean.push(name);
    }
    started(&by, &pane, &checkout(fixture, "slow"));
    fs::write(base(&stand_in).join("stall-status-slow"), "").unwrap();
    let result = work_until(fixture, &pane, true, |result| {
        sections(result).len() == 6 && result["pending"] == 1 && result["total"] == 3
    });
    clean.sort_by_key(|name| section(&result, name)["checkout"]["id"].as_str().unwrap());
    assert_eq!(
        names(&result),
        ["own", "edited", "ahead", clean[0], clean[1], "slow"]
    );
    assert_eq!(section(&result, "ahead")["ahead"], 1);
    assert_eq!(section(&result, "ahead")["changed_ms"], commit_time * 1000);
    assert_eq!(section(&result, "edited")["changed_ms"], edit_time * 1000);
    assert!(section(&result, "clean-a").get("changed_ms").is_none());
}

fn untracked(root: &Path, n: usize) {
    for i in 0..n {
        fs::write(root.join(format!("file-{i:03}.txt")), "test\n").unwrap();
    }
}

#[test]
fn work_caps_sections_and_sums_only_the_sections_in_the_reply() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane_at(&checkout(&fixture, "own"));
    let by = agent(&fixture, &pane);
    for i in 0..12 {
        started(&by, &pane, &checkout(&fixture, &format!("started-{i}")));
    }
    let result = counted(&fixture, &pane, 12);
    assert_eq!(result["more"], 1);
    assert_eq!(result["total"], 12);
    assert_eq!(names(&result)[0], "own");
}

#[test]
fn work_gives_the_oldest_started_checkout_a_section_when_only_it_has_changes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(&fixture, &pane);
    started(&by, &pane, &checkout(&fixture, "early"));
    for index in 0..12 {
        started(&by, &pane, &linked(&own, &format!("clean-{index:02}")));
    }
    by.stop();
    let result = work_until(&fixture, &pane, true, |reply| {
        reply["pending"] == 0 && names(reply).contains(&"early")
    });
    assert_eq!(names(&result)[..2], ["own", "early"], "{result}");
    assert_eq!(sections(&result).len(), 12, "{result}");
    assert_eq!(result["more"], 2, "{result}");
    assert_eq!(result["total"], 1, "{result}");
    let list = listed_work(&fixture, &pane, 12);
    let early = section(&list, "early");
    changed_ids(
        &fixture,
        &pane,
        &early["checkout"]["id"],
        &early["files"][0]["id"],
    );
}

#[cfg(debug_assertions)]
#[test]
fn work_counts_a_checkout_beyond_the_section_limit_at_the_slower_period() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("CHANGE_TEST_LOG_ENDS", "1"),
        ("HERDR_TEST_WORK_SECTION_LIMIT", "2"),
        ("HERDR_TEST_WORK_SECTION_REFRESH_MS", "250"),
        ("HERDR_TEST_WORK_NAMED_REFRESH_MS", "6000"),
    ]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    let spare = fixture.home.join("spare");
    repo(&spare, "main");
    started(&by, &pane, &spare);
    started(&by, &pane, &checkout(fixture, "shown"));
    by.stop();
    let first = listed_work(fixture, &pane, 2);
    assert_eq!(names(&first), ["own", "shown"], "{first}");
    assert_eq!(first["more"], 1, "{first}");
    lane_quiet(&stand_in);
    let before = lane_calls(&stand_in).len();
    assert!(!calls_to(&stand_in, 0, "spare").is_empty());
    for _ in 0..3 {
        thread::sleep(Duration::from_millis(300));
        work(fixture, &pane, false);
    }
    assert!(!calls_to(&stand_in, before, "shown").is_empty());
    let extra = calls_to(&stand_in, before, "spare");
    assert!(extra.is_empty(), "{extra:#?}");

    fs::write(spare.join("base.txt"), "changed last\n").unwrap();
    let moved = work_until(fixture, &pane, true, |reply| {
        names(reply) == ["own", "spare"]
    });
    assert_eq!(moved["total"], 1, "{moved}");
    let counts = calls_to(&stand_in, 0, "spare");
    assert!(
        !counts.iter().any(|call| call.contains(" --numstat ")),
        "{counts:#?}"
    );
    let list = listed_work(fixture, &pane, 2);
    assert_eq!(section(&list, "spare")["files"][0]["path"], "base.txt");
}

#[cfg(debug_assertions)]
#[test]
fn work_dates_a_checkout_beyond_the_limit_that_only_the_checkout_list_counted() {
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
        started(&by, &pane, &checkout(&fixture, name));
    }
    by.stop();
    let catalog = checkouts(&fixture, &pane);
    let id = |name: &str| super::checkouts::entry(&catalog, name)["id"].to_string();
    // Without change times the smaller id would keep the only free place.
    let mut others = ["left", "right"];
    others.sort_by_key(|name| id(name));
    let [first, last] = others;
    fs::File::open(fixture.home.join(first).join("base.txt"))
        .unwrap()
        .set_times(
            fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .unwrap();
    let result = work_until(&fixture, &pane, true, |reply| {
        names(reply) == ["own", last] && reply["pending"] == 0
    });
    assert_eq!(result["more"], 1, "{result}");
}

#[test]
fn work_own_can_take_the_whole_file_budget_and_earlier_sections_cut_later_ones() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("HERDR_TEST_WORK_FILES_LIMIT", "5"),
        ("HERDR_TEST_WORK_SECTION_FILES_LIMIT", "3"),
    ]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let pane = fixture.pane_at(&own);
    let by = agent(fixture, &pane);
    let child = checkout(fixture, "child");
    started(&by, &pane, &child);
    untracked(&child, 5);
    let first = listed_work(fixture, &pane, 2);
    assert_eq!(
        section(&first, "child")["files"].as_array().unwrap().len(),
        3
    );
    assert_eq!(section(&first, "child")["cut"], 3);
    untracked(&own, 5);
    let second = work_until(fixture, &pane, false, |reply| {
        reply["total"] == 12 && sections(reply).iter().all(|row| row["files"].is_array())
    });
    assert_eq!(
        section(&second, "own")["files"].as_array().unwrap().len(),
        5
    );
    assert_eq!(section(&second, "own")["cut"], 1);
    assert_eq!(section(&second, "child")["files"], json!([]));
    assert_eq!(section(&second, "child")["cut"], 6);
}

#[test]
fn work_prints_changed_paths_relative_to_the_asking_pane() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let by = agent(&fixture, &pane);
    started(&by, &pane, &checkout(&fixture, "child"));
    let result = listed_work(&fixture, &pane, 1);
    assert_eq!(
        file(section(&result, "child"), "base.txt")["printed"],
        "child/base.txt"
    );
}

#[test]
#[ignore = "manual release-profile sample"]
fn measure_work_with_eight_large_checkouts() {
    let _lock = test_lock();
    let seed = unique_test_dir();
    repo(&seed, "main");
    untracked(&seed, 21_999);
    commit(&seed);
    for count_only in [true, false] {
        for stalled in [false, true] {
            let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
            let fixture = &stand_in.fixture;
            let clone = |index| {
                let root = fixture.home.join(format!("large-{index}"));
                git(
                    &fixture.home,
                    &[
                        "clone",
                        "-q",
                        seed.to_str().unwrap(),
                        root.to_str().unwrap(),
                    ],
                );
                fs::write(root.join("base.txt"), "changed\n").unwrap();
                root
            };
            let pane = fixture.pane_at(&clone(0));
            let by = agent(fixture, &pane);
            for index in 1..8 {
                started(&by, &pane, &clone(index));
            }
            by.stop();
            let flag = base(&stand_in).join("stall-status-large-1");
            if stalled {
                fs::write(&flag, "").unwrap();
            }
            for phase in if stalled {
                &["cold"][..]
            } else {
                &["cold", "warm"][..]
            } {
                if *phase == "warm" {
                    thread::sleep(Duration::from_millis(2100));
                }
                let at = Instant::now();
                let before = lane_calls(&stand_in).len();
                let mut first = None;
                let wanted = if stalled { 7 } else { 8 };
                let settled = loop {
                    let sent = Instant::now();
                    let result = work(fixture, &pane, count_only);
                    first.get_or_insert_with(|| sent.elapsed().as_millis());
                    let ready = sections(&result)
                        .iter()
                        .filter(|row| {
                            row["total"].is_u64() && (count_only || row["files"].is_array())
                        })
                        .count();
                    if ready == wanted && result["pending"] == usize::from(stalled) {
                        break format!("{} counted after {} ms", wanted, at.elapsed().as_millis());
                    }
                    if at.elapsed() >= Duration::from_secs(20) {
                        break format!("NOT complete after 20 s ({ready}/{wanted} counted)");
                    }
                    thread::sleep(Duration::from_millis(500));
                };
                if !stalled {
                    lane_quiet(&stand_in);
                }
                eprintln!(
                    "MEASURE {phase} count_only={count_only} stalled={stalled}: first {} ms, {settled}, {} Git processes",
                    first.unwrap(), lane_calls(&stand_in).len() - before,
                );
            }
        }
    }
    fs::remove_dir_all(seed).unwrap();
}
