use super::*;

fn relative_contents(fixture: &NamedFileServer, pane: &str, path: &str) -> Value {
    print(fixture, pane, path);
    let id = mark(&read(fixture, pane, false, 24), "files", path);
    file_open(fixture, pane, &id)["result"]["text"]["content"].clone()
}

#[test]
fn tree_slice_changes_and_search_keep_the_nested_own_checkout_first() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let outer = checkout(&fixture, "outer");
    write(&outer, "base.txt", "outer\n");
    write(&outer, ".gitignore", "inner/\n");
    commit(&outer);
    let inner = outer.join("inner");
    repo(&inner, "main");
    write(&inner, "base.txt", "inner\n");
    commit(&inner);
    fs::create_dir(inner.join("src")).unwrap();

    let pane = fixture.pane_at(&inner.join("src"));
    let reporter = agent(&fixture, &pane);
    started(&reporter, &pane, &outer);
    reporter.stop();
    let checkout = entry(&checkouts(&fixture, &pane), "outer")["id"].clone();
    assert_eq!(relative_contents(&fixture, &pane, "base.txt"), "inner\n");

    let outside = complete(
        &fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":checkout}),
    );
    assert_eq!(outside["result"]["checkout"]["id"], checkout, "{outside}");
    assert_eq!(relative_contents(&fixture, &pane, "base.txt"), "inner\n");

    let outside = complete(
        &fixture,
        "pane.file.search",
        json!({"pane_id":pane,"checkout_id":checkout,"query":"base.txt"}),
    );
    assert_eq!(outside["result"]["checkout"]["id"], checkout, "{outside}");
    assert_eq!(relative_contents(&fixture, &pane, "base.txt"), "inner\n");
}

#[test]
fn tree_slice_named_folder_in_own_linked_checkout_keeps_its_root_first() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let main = checkout(&fixture, "main");
    write(&main, "base.txt", "main\n");
    write(&main, "src/code.md", "tracked\n");
    commit(&main);
    let side = fixture.home.join("side");
    linked(&main, &side);
    write(&side, "base.txt", "linked\n");

    let pane = fixture.pane_at(&side.join("src"));
    let folder = name_folder(&fixture, &pane, "~/side/src/");
    let result = level(&fixture, json!({"pane_id":pane,"folder_id":folder}));
    assert_eq!(result["checkout"]["name"], "side", "{result}");
    assert_eq!(relative_contents(&fixture, &pane, "base.txt"), "linked\n");
}

#[test]
fn tree_slice_refused_own_root_gives_no_relative_mark_or_preview_header() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = fixture.home.join("proj/red");
    repo(&own, "main");
    fs::create_dir(own.join("src")).unwrap();
    let pane = fixture.pane_at(&own.join("src"));
    print(&fixture, &pane, "~/proj/red/base.txt");
    let absolute = mark(
        &read(&fixture, &pane, false, 24),
        "files",
        "~/proj/red/base.txt",
    );

    fixture.reload("extra_secrets = ['**/proj/red']");
    assert_eq!(checkouts(&fixture, &pane)["checkouts"], json!([]));
    let tree = ask(&fixture, json!({"pane_id":pane}));
    assert_eq!(result_code(&tree), Some("checkout_unknown"));
    let changes = listed(&fixture, &pane);
    assert_eq!(changes["checkout"]["name"], "red");
    print(&fixture, &pane, "base.txt");
    let marks = read(&fixture, &pane, false, 24);
    let opened = file_open(&fixture, &pane, &absolute);
    assert_eq!(
        opened["result"]["text"]["content"], "original\n",
        "{opened}"
    );
    assert_eq!(
        (&marks["files"], opened["result"].get("checkout")),
        (&json!([]), None),
        "{opened}"
    );
}

#[test]
fn tree_slice_work_rejudges_cached_named_witnesses_after_a_policy_reload() {
    let _lock = test_lock();
    let probe = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &probe.fixture;
    let own = checkout(fixture, "own");
    let other = checkout(fixture, "other");
    write(&other, "only-other.md", "other\n");
    write(&other, "base.txt", "changed\n");

    let pane = fixture.pane_at(&own);
    print(fixture, &pane, "~/other/base.txt");
    mark(
        &read(fixture, &pane, false, 24),
        "files",
        "~/other/base.txt",
    );
    let work = work_count(fixture, &pane, 2);
    let checkout = work["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|section| section["checkout"]["name"] == "other")
        .unwrap()["checkout"]["id"]
        .clone();

    write(&fixture.home, "slow-named-walk", "");
    fixture.reload("extra_secrets = ['**/other/base.txt']");
    let reply = ask(fixture, json!({"pane_id":pane,"checkout_id":checkout}));
    assert_eq!(result_code(&reply), Some("checkout_unknown"));
    work_count(fixture, &pane, 1);
    print(fixture, &pane, "only-other.md");
    assert_eq!(read(fixture, &pane, false, 24)["files"], json!([]));
}

#[test]
fn tree_slice_work_keeps_a_surviving_cached_named_witness() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let other = checkout(&fixture, "other");
    write(&other, "keep.md", "original\n");
    write(&other, "only-other.md", "other\n");
    commit(&other);
    write(&other, "keep.md", "still changed\n");
    write(&other, "base.txt", "changed\n");

    let pane = fixture.pane_at(&own);
    print(&fixture, &pane, "~/other/keep.md");
    let keep = mark(
        &read(&fixture, &pane, false, 24),
        "files",
        "~/other/keep.md",
    );
    print(&fixture, &pane, "~/other/base.txt");
    mark(
        &read(&fixture, &pane, false, 24),
        "files",
        "~/other/base.txt",
    );
    work_count(&fixture, &pane, 2);

    std::thread::sleep(Duration::from_millis(650));
    fs::remove_file(other.join("base.txt")).unwrap();
    let reply = fixture.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    let sections = reply["result"]["sections"].as_array().unwrap();
    let opened = file_open(&fixture, &pane, &keep);
    print(&fixture, &pane, "only-other.md");
    let relative = read(&fixture, &pane, false, 24);
    assert_eq!(
        (
            sections.len(),
            opened["result"]["checkout"]["name"].as_str(),
            relative["files"].as_array().map(Vec::len),
        ),
        (2, Some("other"), Some(1)),
        "{reply} {opened} {relative}"
    );
}

#[test]
fn tree_slice_pending_named_discovery_keeps_established_folder_scope() {
    let _lock = test_lock();
    let probe = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &probe.fixture;
    let own = checkout(fixture, "own");
    let other = checkout(fixture, "other");
    write(&other, "src/only.md", "other\n");
    commit(&other);
    let pane = fixture.pane_at(&own);
    work_count(fixture, &pane, 1);

    let folder = name_folder(fixture, &pane, "~/other/src/");
    let result = level(fixture, json!({"pane_id":pane,"folder_id":folder}));
    let id = &result["entries"][0]["id"];
    assert_eq!(
        file_open(fixture, &pane, id)["result"]["checkout"]["name"],
        "other"
    );

    write(&fixture.home, "slow-named-walk", "");
    let partial = fixture.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    assert_eq!(partial["result"]["partial"], true, "{partial}");
    let opened = file_open(fixture, &pane, id);
    let relative = relative_contents(fixture, &pane, "src/only.md");
    assert_eq!(opened["result"]["checkout"]["name"], "other", "{opened}");
    assert_eq!(relative, "other\n");
}

#[test]
fn tree_slice_work_preserves_a_header_for_a_reachable_sibling_checkout() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let main = checkout(&fixture, "main");
    let side = fixture.home.join("side");
    linked(&main, &side);
    write(&side, "base.txt", "side\n");

    let pane = fixture.pane_at(&main);
    let checkout = entry(&checkouts(&fixture, &pane), "side")["id"].clone();
    let params = json!({"pane_id":pane,"checkout_id":checkout});
    let result = level(&fixture, params.clone());
    let id = &result["entries"][0]["id"];
    let before = file_open(&fixture, &pane, id);
    assert_eq!(before["result"]["checkout"]["id"], checkout);

    work_count(&fixture, &pane, 1);
    let after = file_open(&fixture, &pane, id);
    assert_eq!(after["result"]["text"]["content"], "side\n");
    assert_eq!(after["result"]["checkout"], before["result"]["checkout"]);
    level(&fixture, params);
}

#[test]
fn tree_slice_keeps_a_linked_witness_past_the_sixteenth_repository() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")],
    );
    let own = checkout(&fixture, "own");
    let main = checkout(&fixture, "main");
    write(&main, "keep.md", "original\n");
    commit(&main);
    let side = fixture.home.join("side");
    linked(&main, &side);
    write(&side, "keep.md", "linked change\n");
    write(&side, "only-side.md", "linked path\n");
    write(&main, "base.txt", "main change\n");

    let pane = fixture.pane_at(&own);
    let keep_path = "~/side/keep.md";
    print(&fixture, &pane, keep_path);
    let keep = mark(&read(&fixture, &pane, false, 24), "files", keep_path);
    let names: Vec<_> = (0..14)
        .map(|n| {
            checkout(&fixture, &format!("named-{n:02}"))
                .join("base.txt")
                .display()
                .to_string()
        })
        .collect();
    super::super::checkouts::name_files(&fixture, &pane, &names);
    print(&fixture, &pane, "~/main/base.txt");
    mark(
        &read(&fixture, &pane, false, 24),
        "files",
        "~/main/base.txt",
    );

    let reached = checkouts(&fixture, &pane);
    assert_eq!(
        reached["checkouts"].as_array().unwrap().len(),
        17,
        "{reached}"
    );
    work_count(&fixture, &pane, 3);
    fs::write(fixture.home.join("slow-named-walk"), "").unwrap();
    thread::sleep(Duration::from_millis(650));
    fs::remove_file(main.join("base.txt")).unwrap();

    let reply = fixture.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert!(
        reply["result"]["sections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|section| section["checkout"]["name"] == "side"),
        "{reply}"
    );
    let opened = file_open(&fixture, &pane, &keep);
    assert_eq!(opened["result"]["checkout"]["name"], "side", "{opened}");
    print(&fixture, &pane, "only-side.md");
    mark(&read(&fixture, &pane, false, 24), "files", "only-side.md");
}
