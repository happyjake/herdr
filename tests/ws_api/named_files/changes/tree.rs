use super::checkouts::{checkouts, code, complete, entry, lane_calls, settled_calls, stand_in};
use super::named_commits::print;
use super::work::{agent, close, started};
use super::*;
use std::os::unix::fs::symlink;
use std::time::UNIX_EPOCH;

#[path = "tree/measure.rs"]
mod measure;

fn checkout(fixture: &NamedFileServer, name: &str) -> PathBuf {
    let root = fixture.home.join(name);
    repo(&root, "main");
    root
}

fn write(root: &Path, relative: &str, contents: &str) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

fn ask(fixture: &NamedFileServer, params: Value) -> Value {
    let start = Instant::now();
    let reply = fixture.request("pane.tree", params);
    let elapsed = start.elapsed();
    eprintln!("tree reply {elapsed:?}");
    // The socket round trip can also include scheduling delay beyond the server hold.
    assert!(elapsed < Duration::from_millis(750), "{elapsed:?}");
    if reply.get("error").is_none() {
        assert_eq!(reply["result"]["type"], "pane_tree", "{reply}");
        let result = &reply["result"];
        if result["partial"] == true {
            assert_eq!(result["retry_ms"], 500, "{reply}");
        } else {
            assert!(result.get("retry_ms").is_none(), "{reply}");
        }
        if result["partial"] == true || result.get("reason").is_some() {
            for key in [
                "kind",
                "folder",
                "entries",
                "files",
                "total",
                "more",
                "hidden",
                "truncated",
            ] {
                assert!(result.get(key).is_none(), "{reply}");
            }
        }
    }
    reply
}

fn level(fixture: &NamedFileServer, params: Value) -> Value {
    until(|| {
        let reply = ask(fixture, params.clone());
        assert!(reply.get("error").is_none(), "{reply}");
        let result = &reply["result"];
        (result["partial"] == false).then(|| result.clone())
    })
}

fn root_level(fixture: &NamedFileServer, pane: &str) -> Value {
    level(fixture, json!({"pane_id":pane}))
}

fn rows(level: &Value, key: &str) -> Vec<String> {
    level[key]
        .as_array()
        .unwrap_or_else(|| panic!("missing {key}: {level}"))
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_owned())
        .collect()
}

fn read(fixture: &NamedFileServer, pane: &str, folders: bool, lines: usize) -> Value {
    let reply = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","named_files":true,"named_folders":folders,"lines":lines}),
    );
    assert_eq!(reply["result"]["type"], "pane_read", "{reply}");
    reply["result"]["read"].clone()
}

fn mark(read: &Value, key: &str, text: &str) -> Value {
    let marks = read[key]
        .as_array()
        .unwrap_or_else(|| panic!("missing {key}: {read}"));
    marks
        .iter()
        .find(|mark| {
            let printed: String = mark["parts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part["text"].as_str().unwrap())
                .collect();
            printed == text
        })
        .unwrap_or_else(|| panic!("missing mark {text}: {marks:?}"))["id"]
        .clone()
}

fn name_folder(fixture: &NamedFileServer, pane: &str, text: &str) -> Value {
    print(fixture, pane, text);
    mark(&read(fixture, pane, true, 24), "folders", text)
}

fn file_open(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":id}));
        (reply["error"]["code"] != "file_busy").then_some(reply)
    })
}

#[test]
fn tree_slice_caps_a_level_and_orders_folders_before_files() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    for n in 0..499 {
        write(&root, &format!("file-{n:03}.txt"), "tracked");
    }
    write(&root, "z-folder/leaf.txt", "tracked");
    commit(&root);
    let pane = fixture.pane_at(&root);
    let result = root_level(&fixture, &pane);
    assert_eq!(result["kind"], "tree");
    assert_eq!(result["folder"], json!({"path":""}));
    assert_eq!(result["total"], 501);
    assert_eq!(result["more"], 1);
    assert_eq!(result["hidden"], 0);
    assert_eq!(result["entries"][0]["kind"], "folder");
    let mut expected = vec!["z-folder".to_owned(), "base.txt".to_owned()];
    expected.extend((0..498).map(|n| format!("file-{n:03}.txt")));
    assert_eq!(rows(&result, "entries"), expected);
}

#[test]
fn tree_slice_reuses_changed_ids_and_counts_changed_descendants() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    write(&root, "src/main.rs", "original\n");
    commit(&root);
    write(&root, "src/main.rs", "original\nmore\n");
    let pane = fixture.pane_at(&root);
    let changed = listed(&fixture, &pane);
    let result = root_level(&fixture, &pane);
    let folder = &result["entries"][0];
    assert_eq!(folder["changed"], 1);
    let sub = level(&fixture, json!({"pane_id":pane,"folder_id":folder["id"]}));
    let row = &sub["entries"][0];
    assert_eq!(row["name"], "main.rs");
    let expected = file(&changed, "src/main.rs");
    assert_eq!(row["id"], expected["id"]);
    assert_eq!(
        row["change"],
        json!({"kind":expected["kind"],"added":1,"removed":0})
    );
}

#[test]
fn tree_slice_excludes_paths_that_git_does_not_track() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    write(&root, ".gitignore", "ignored/\n");
    commit(&root);
    write(&root, "ignored/ignored.txt", "ignored");
    write(&root, "untracked.txt", "untracked");
    write(&fixture.home, "outside/outside.txt", "outside");
    let pane = fixture.pane_at(&root);
    assert_eq!(
        rows(&root_level(&fixture, &pane), "entries"),
        [".gitignore", "base.txt"]
    );
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"folder_id":"d_unissued"})
        )),
        "folder_unknown"
    );
    assert_eq!(
        code(&ask(&fixture, json!({"pane_id":pane,"path":"../outside"}))),
        "invalid_request"
    );
    let id = name_folder(&fixture, &pane, "./ignored/");
    let result = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    assert_eq!(result["kind"], "tree");
    assert_eq!(result["total"], 0);
    assert_eq!(result["entries"], json!([]));
}

#[test]
fn tree_slice_refuses_a_folder_replaced_by_a_link_and_never_follows_a_tracked_link() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    let outside = write(&fixture.home, "outside/leaf.txt", "outside\n");
    write(&root, "folder/leaf.txt", "inside\n");
    symlink(&outside, root.join("link.txt")).unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    let initial = root_level(&fixture, &pane);
    assert_eq!(
        rows(&initial, "entries"),
        ["folder", "base.txt", "link.txt"]
    );
    assert_eq!(initial["entries"][2]["kind"], "file");
    let reply = file_open(&fixture, &pane, &initial["entries"][2]["id"]);
    assert!(reply.get("error").is_some(), "{reply}");
    fs::remove_dir_all(root.join("folder")).unwrap();
    symlink(outside.parent().unwrap(), root.join("folder")).unwrap();
    assert_eq!(
        rows(&root_level(&fixture, &pane), "entries"),
        ["base.txt", "link.txt"]
    );
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"folder_id":initial["entries"][0]["id"]})
        )),
        "folder_unknown"
    );
}

#[test]
fn tree_slice_counts_secret_rows_without_naming_them() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    write(&root, ".env", "secret\n");
    write(&root, "private/.env", "secret\n");
    commit(&root);
    let pane = fixture.pane_at(&root);
    let result = root_level(&fixture, &pane);
    assert_eq!(result["hidden"], 2);
    assert_eq!(result["total"], 1);
    assert_eq!(rows(&result, "entries"), ["base.txt"]);
    assert!(!result.to_string().contains(".env"));
}

#[test]
fn tree_slice_replies_during_a_stalled_index_and_shares_it_with_search() {
    let _lock = test_lock();
    let probe = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &probe.fixture;
    let root = checkout(fixture, "checkout");
    write(&root, "nested/leaf.txt", "inside");
    commit(&root);
    let pane = fixture.pane_at(&root);
    let stall = write(&root, ".git/stall-index", "");
    let first = ask(fixture, json!({"pane_id":pane}));
    assert_eq!(first["result"]["partial"], true, "{first}");
    until(|| {
        lane_calls(&probe)
            .iter()
            .any(|s| s.contains(" ls-files "))
            .then_some(())
    });
    let second = ask(fixture, json!({"pane_id":pane}));
    assert_eq!(second["result"]["partial"], true);
    fs::remove_file(stall).unwrap();
    let result = root_level(fixture, &pane);
    let folder = &result["entries"][0]["id"];
    let offset = lane_calls(&probe).len();
    let sub = level(fixture, json!({"pane_id":pane,"folder_id":folder}));
    let search = complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":"leaf"}),
    );
    assert_eq!(sub["entries"][0]["id"], search["result"]["files"][0]["id"]);
    root_level(fixture, &pane);
    assert!(
        settled_calls(&probe, offset).is_empty(),
        "{}",
        probe.calls()
    );
    assert_eq!(
        lane_calls(&probe)
            .iter()
            .filter(|s| s.contains(" ls-files "))
            .count(),
        1
    );
    assert!(!lane_calls(&probe).iter().any(|s| s.contains(" status ")));
    let fail = write(&root, ".git/fail-index", "");
    write(&root, "another.txt", "indexed");
    git(&root, &["add", "--", "another.txt"]);
    let failed = root_level(fixture, &pane);
    assert_eq!(failed["reason"], "git_failed");
    assert!(failed.get("retry_ms").is_none(), "{failed}");
    fs::remove_file(fail).unwrap();
}

#[test]
fn tree_slice_checks_pane_ownership_and_live_reach_before_using_a_kept_level() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let other = checkout(&fixture, "other");
    write(&other, "folder/leaf.txt", "inside");
    commit(&other);
    let pane = fixture.pane_at(&own);
    let reporter = agent(&fixture, &pane);
    let child = started(&reporter, &pane, &other);
    let checkout = entry(&checkouts(&fixture, &pane), "other")["id"].clone();
    let result = level(&fixture, json!({"pane_id":pane,"checkout_id":checkout}));
    let folder = &result["entries"][0]["id"];
    level(&fixture, json!({"pane_id":pane,"folder_id":folder}));
    assert_eq!(
        code(&ask(&fixture, json!({"pane_id":child,"folder_id":folder}))),
        "folder_unknown"
    );
    assert_eq!(code(&file_open(&fixture, &pane, folder)), "file_unknown");
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"folder_id":result["entries"][1]["id"]})
        )),
        "folder_unknown"
    );
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"checkout_id":checkout,"folder_id":folder})
        )),
        "invalid_params"
    );
    close(&fixture, &child);
    for params in [
        json!({"pane_id":pane,"checkout_id":checkout}),
        json!({"pane_id":pane,"folder_id":folder}),
    ] {
        assert_eq!(code(&ask(&fixture, params)), "checkout_unknown");
    }
}

#[test]
fn tree_slice_opens_a_named_checkout_folder_and_adds_reach() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let other = checkout(&fixture, "other");
    write(&other, "folder/leaf.txt", "tracked\n");
    commit(&other);
    let pane = fixture.pane_at(&own);
    assert_eq!(
        checkouts(&fixture, &pane)["checkouts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let text = "~/other/folder/";
    let id = name_folder(&fixture, &pane, text);
    assert!(read(&fixture, &pane, false, 24).get("folders").is_none());
    let result = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    assert_eq!(result["kind"], "tree");
    assert_eq!(result["folder"], json!({"id":id,"path":"folder"}));
    assert_eq!(rows(&result, "entries"), ["leaf.txt"]);
    let checkout = entry(&checkouts(&fixture, &pane), "other")["id"].clone();
    assert_eq!(result["checkout"]["id"], checkout);
    assert_eq!(
        level(&fixture, json!({"pane_id":pane,"checkout_id":checkout}))["folder"]["path"],
        ""
    );
    assert_eq!(
        fixture.request("pane.files", json!({"pane_id":pane}))["result"]["files"],
        json!([])
    );
}

#[test]
fn tree_slice_named_checkout_folder_and_child_use_checkout_relative_paths() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let linked_parent = base.join("linked-parent");
    let fixture = NamedFileServer::start_with(base, "", &[]);
    let root = checkout(&fixture, "checkout");
    write(&root, "deep/a/child/leaf.txt", "tracked\n");
    commit(&root);
    symlink(&fixture.home, &linked_parent).unwrap();

    let pane = fixture.pane();
    let printed = linked_parent.join("checkout/deep/a");
    let printed = printed.to_str().unwrap();
    let id = name_folder(&fixture, &pane, &format!("{printed}/"));
    let parent = complete(
        &fixture,
        "pane.tree",
        json!({"pane_id":pane,"folder_id":id}),
    );
    assert_eq!(parent["result"]["kind"], "tree", "{parent}");
    assert_eq!(rows(&parent["result"], "entries"), ["child"]);
    let child_entry = &parent["result"]["entries"][0];
    assert_eq!(child_entry["kind"], "folder", "{child_entry}");
    let child = complete(
        &fixture,
        "pane.tree",
        json!({"pane_id":pane,"folder_id":child_entry["id"]}),
    );
    assert_eq!(child["result"]["kind"], "tree", "{child}");
    assert_eq!(rows(&child["result"], "entries"), ["leaf.txt"]);
    assert_eq!(
        [
            &parent["result"]["folder"]["path"],
            &child["result"]["folder"]["path"],
        ],
        [&json!("deep/a"), &json!("deep/a/child")]
    );
    for reply in [&parent, &child] {
        assert!(!reply.to_string().contains(printed), "{reply}");
    }
}

#[test]
fn tree_slice_lists_the_newest_flat_files_without_entering_links_or_repositories() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let flat = fixture.home.join("notes");
    for n in 0..300 {
        let path = write(&flat, &format!("nested/log-{n:03}.txt"), "document\n");
        fs::File::open(path)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1000 + n)),
            )
            .unwrap();
    }
    write(&flat, ".env", "secret");
    write(&flat, ".ssh/private.txt", "secret");
    repo(&flat.join("repo"), "main");
    let outside = write(&fixture.home, "elsewhere/outside.txt", "outside");
    symlink(&outside, flat.join("link.txt")).unwrap();
    symlink(outside.parent().unwrap(), flat.join("escape")).unwrap();
    let pane = fixture.pane();
    let id = name_folder(&fixture, &pane, "~/notes/");
    let result = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    assert_eq!(result["kind"], "flat");
    assert_eq!(result["folder"], json!({"id":id,"path":"~/notes"}));
    assert_eq!(result["total"], 300);
    assert_eq!(result["more"], 100);
    let expected: Vec<_> = (100..300)
        .rev()
        .map(|n| format!("log-{n:03}.txt"))
        .collect();
    assert_eq!(rows(&result, "files"), expected);
    let first = &result["files"][0];
    assert_eq!(first["folder"], "nested");
    assert_eq!(first["modified_ms"], 1_299_000);
    assert_eq!(first["size"], 9);
    assert_eq!(
        file_open(&fixture, &pane, &first["id"])["result"]["text"]["content"],
        "document\n"
    );
    assert_eq!(
        fixture.request("pane.files", json!({"pane_id":pane}))["result"]["files"],
        json!([])
    );
    let second = fixture.pane();
    assert_eq!(
        code(&file_open(&fixture, &second, &first["id"])),
        "file_unknown"
    );
    fs::remove_file(flat.join("nested/log-299.txt")).unwrap();
    symlink(&outside, flat.join("nested/log-299.txt")).unwrap();
    let reply = file_open(&fixture, &pane, &first["id"]);
    assert!(reply.get("error").is_some(), "{reply}");
}

#[test]
fn tree_slice_never_marks_home_slash_or_an_allowed_root() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let base = fixture.home.parent().unwrap();
    let allowed = base.join("allowed");
    fs::create_dir_all(allowed.join("sub")).unwrap();
    fs::create_dir_all(fixture.home.join("sub")).unwrap();
    fixture.reload(&format!("extra_roots = [{}]", json!(allowed)));
    let pane = fixture.pane();
    print(
        &fixture,
        &pane,
        &format!(
            "~\n~/\n/\n~/sub/..\n~/sub/../\n{}/\n{}/sub/../\n~/sub/",
            allowed.display(),
            allowed.display()
        ),
    );
    let result = read(&fixture, &pane, true, 24);
    assert_eq!(
        result["folders"].as_array().map(Vec::len),
        Some(1),
        "{result}"
    );
    mark(&result, "folders", "~/sub/");
}

#[test]
fn tree_slice_tries_relative_paths_in_started_checkout_order_after_the_pane() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let older = checkout(&fixture, "older");
    let newer = checkout(&fixture, "newer");
    for (root, text) in [(&older, "older\n"), (&newer, "newer\n")] {
        write(root, "relative.txt", text);
        write(root, "local.txt", text);
        commit(root);
    }
    write(&own, "local.txt", "own\n");
    let pane = fixture.pane_at(&own);
    let reporter = agent(&fixture, &pane);
    started(&reporter, &pane, &older);
    started(&reporter, &pane, &newer);
    reporter.stop();
    checkouts(&fixture, &pane);
    print(&fixture, &pane, "relative.txt\nlocal.txt");
    let result = read(&fixture, &pane, true, 24);
    for (path, expected) in [("relative.txt", "newer\n"), ("local.txt", "own\n")] {
        let id = mark(&result, "files", path);
        let opened = file_open(&fixture, &pane, &id);
        assert_eq!(opened["result"]["text"]["content"], expected, "{opened}");
    }
}

#[test]
fn tree_slice_read_counts_disk_probes_without_git_for_file_marks() {
    let _lock = test_lock();
    let probe = stand_in(&[
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
        ("HERDR_TEST_NAMED_READ_COUNTS", "1"),
    ]);
    let fixture = &probe.fixture;
    let root = checkout(fixture, "checkout");
    let other = checkout(fixture, "other");
    let pane = fixture.pane_at(&root);
    let reporter = agent(fixture, &pane);
    started(&reporter, &pane, &other);
    reporter.stop();
    checkouts(fixture, &pane);
    let mut window = Vec::new();
    for n in 0..40 {
        let path = format!("folder-{n:02}");
        fs::create_dir(root.join(&path)).unwrap();
        window.push(format!("./{path}/"));
        let path = format!("relative-{n:02}.txt");
        write(&other, &path, "fallback");
        window.push(path);
    }
    print(fixture, &pane, &window.join("\n"));
    let stall = write(&root, ".git/stall-index", "");
    let stalled = ask(fixture, json!({"pane_id":pane}));
    assert_eq!(stalled["result"]["partial"], true, "{stalled}");
    until(|| {
        lane_calls(&probe)
            .iter()
            .any(|row| row.contains(" ls-files "))
            .then_some(())
    });
    let offset = lane_calls(&probe).len();
    let start = Instant::now();
    let result = read(fixture, &pane, true, 110);
    assert!(start.elapsed() < Duration::from_millis(300));
    assert_eq!(result["folders"].as_array().map(Vec::len), Some(40));
    assert_eq!(result["files"].as_array().map(Vec::len), Some(40));
    let count: usize = fs::read_to_string(fixture.home.join("named-read-counts"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(count, 120, "40 local folders plus 40 two-root files");
    assert_tracker_config_calls(&settled_calls(&probe, offset));

    let offset = lane_calls(&probe).len();
    read(fixture, &pane, true, 110);
    assert!(
        settled_calls(&probe, offset).is_empty(),
        "{}",
        probe.calls()
    );
    fs::remove_file(stall).unwrap();
}

fn assert_tracker_config_calls(calls: &[String]) {
    assert_eq!(calls.len(), 2, "{calls:#?}");
    assert!(calls[0].ends_with(" config --local --no-includes --null --get-all herdr.issueTracker"));
    assert!(calls[1].ends_with(" config --local --no-includes --null --get-all remote.origin.url"));
}

#[test]
fn tree_slice_file_open_names_the_checkout_from_memory() {
    let _lock = test_lock();
    let probe = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &probe.fixture;
    let own = checkout(fixture, "own");
    let other = checkout(fixture, "other");
    git(
        &other,
        &[
            "config",
            "--local",
            "remote.origin.url",
            "git@github.com:Fixture/Other.git",
        ],
    );
    write(&other, "src/nested/leaf.txt", "nested\n");
    write(&fixture.home, "outside.txt", "outside\n");
    let pane = fixture.pane_at(&own);
    print(
        fixture,
        &pane,
        "~/other/src/nested/leaf.txt\n~/other/base.txt\n~/outside.txt",
    );
    let names = read(fixture, &pane, false, 24);
    let inside = mark(&names, "files", "~/other/src/nested/leaf.txt");
    let at_root = mark(&names, "files", "~/other/base.txt");
    let outside = mark(&names, "files", "~/outside.txt");
    let held = checkouts(fixture, &pane);
    let checkout = entry(&held, "other");
    let offset = lane_calls(&probe).len();
    let reply = file_open(fixture, &pane, &inside);
    assert_eq!(
        reply["result"]["checkout"],
        json!({"id":checkout["id"],"name":"other","branch":"main","path":"src/nested/leaf.txt"}),
        "{reply}"
    );
    assert_eq!(
        reply["result"]["issue_base"],
        "https://github.com/Fixture/Other/issues/"
    );
    assert_tracker_config_calls(&settled_calls(&probe, offset));

    let offset = lane_calls(&probe).len();
    assert_eq!(file_open(fixture, &pane, &inside), reply);
    let reply = file_open(fixture, &pane, &outside);
    assert_eq!(reply["result"]["text"]["content"], "outside\n");
    assert!(reply["result"].get("checkout").is_none(), "{reply}");
    assert!(
        settled_calls(&probe, offset).is_empty(),
        "{}",
        probe.calls()
    );
    assert_eq!(
        file_open(fixture, &pane, &at_root)["result"]["checkout"]["path"],
        "base.txt"
    );
}

#[path = "tree/reach_and_policy.rs"]
mod reach_and_policy;

#[path = "tree/flat_ids.rs"]
mod flat_ids;

#[test]
fn tree_slice_opened_folder_competes_with_named_files_for_sixteen_repositories() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let folder_repo = checkout(&fixture, "folder-repo");
    write(&folder_repo, "src/leaf.txt", "tracked\n");
    commit(&folder_repo);
    let pane = fixture.pane_at(&own);

    let folder = name_folder(&fixture, &pane, "~/folder-repo/src/");
    let tree = level(&fixture, json!({"pane_id":pane,"folder_id":folder}));
    let folder_checkout = tree["checkout"]["id"].clone();
    let oldest = checkout(&fixture, "first-named");
    super::checkouts::name_file(&fixture, &pane, &oldest.join("base.txt"));
    let paths: Vec<_> = (0..14)
        .map(|n| {
            let root = checkout(&fixture, &format!("named-{n:02}"));
            root.join("base.txt").display().to_string()
        })
        .collect();
    super::checkouts::name_files(&fixture, &pane, &paths);

    let files_first = checkouts(&fixture, &pane);
    let file_checkout = entry(&files_first, "first-named")["id"].clone();
    assert_eq!(files_first["checkouts"].as_array().unwrap().len(), 16);
    assert!(files_first.get("cut").is_none(), "{files_first}");
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"checkout_id":folder_checkout})
        )),
        "checkout_unknown"
    );

    let reopened = level(&fixture, json!({"pane_id":pane,"folder_id":folder}));
    assert_eq!(reopened["checkout"]["id"], folder_checkout);
    let folders_first = checkouts(&fixture, &pane);
    assert_eq!(entry(&folders_first, "folder-repo")["id"], folder_checkout);
    assert_eq!(folders_first["cut"], 1);
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"checkout_id":file_checkout})
        )),
        "checkout_unknown"
    );

    super::checkouts::name_file(&fixture, &pane, &oldest.join("base.txt"));
    let printed_again = checkouts(&fixture, &pane);
    assert_eq!(entry(&printed_again, "first-named")["id"], file_checkout);
    assert_eq!(entry(&printed_again, "folder-repo")["id"], folder_checkout);
    assert_eq!(printed_again["cut"], 1);

    print(
        &fixture,
        &pane,
        "~/folder-repo/src/\n~/first-named/base.txt",
    );
    let together = read(&fixture, &pane, true, 24);
    assert_eq!(mark(&together, "folders", "~/folder-repo/src/"), folder);
    mark(&together, "files", "~/first-named/base.txt");
    super::checkouts::name_files(&fixture, &pane, &paths);
    let last_printed = checkouts(&fixture, &pane);
    assert_eq!(entry(&last_printed, "first-named")["id"], file_checkout);
    assert_eq!(
        code(&ask(
            &fixture,
            json!({"pane_id":pane,"checkout_id":folder_checkout})
        )),
        "checkout_unknown"
    );
}

#[test]
fn tree_slice_and_work_search_reuse_each_others_tracked_paths() {
    let _lock = test_lock();
    for search_first in [true, false] {
        let stand_in = stand_in(&[]);
        let fixture = &stand_in.fixture;
        let root = checkout(fixture, "checkout");
        write(&root, "needle.txt", "tracked\n");
        commit(&root);
        let pane = fixture.pane_at(&root);
        let search = || {
            let reply = complete(
                fixture,
                "pane.work.search",
                json!({"pane_id":pane,"query":"needle"}),
            );
            let result = &reply["result"];
            assert_eq!(result["type"], "pane_work_search", "{reply}");
            assert_eq!(result["groups"][0]["files"][0]["path"], "needle.txt");
            let id = result["groups"][0]["files"][0]["id"].clone();
            let opened = file_open(fixture, &pane, &id);
            assert_eq!(
                opened["result"]["checkout"]["id"], result["groups"][0]["checkout"]["id"],
                "{opened}"
            );
            id
        };
        let tree = || {
            let level = root_level(fixture, &pane);
            assert_eq!(level["checkout"]["name"], "checkout");
            assert_eq!(rows(&level, "entries"), ["base.txt", "needle.txt"]);
            level["entries"][1]["id"].clone()
        };
        let (a, b) = if search_first {
            (search(), tree())
        } else {
            (tree(), search())
        };
        assert_eq!(a, b);
        let calls = lane_calls(&stand_in);
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.contains(" ls-files "))
                .count(),
            1,
            "{calls:#?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains(" status ")),
            "{calls:#?}"
        );
    }
}

#[path = "tree/all_files.rs"]
mod all_files;

#[path = "tree/live_folder.rs"]
mod live_folder;

#[path = "tree/readers.rs"]
mod readers;
