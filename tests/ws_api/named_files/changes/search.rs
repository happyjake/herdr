use super::*;

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn search_reply(fixture: &NamedFileServer, pane: &str, query: &str) -> Value {
    fixture.request("pane.file.search", json!({"pane_id":pane,"query":query}))
}

fn search(fixture: &NamedFileServer, pane: &str, query: &str) -> Value {
    until(|| {
        let reply = search_reply(fixture, pane, query);
        assert_eq!(reply["result"]["type"], "pane_file_search", "{reply}");
        let result = &reply["result"];
        (result["partial"] == false).then(|| result.clone())
    })
}

fn paths(rows: &Value) -> Vec<&str> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap())
        .collect()
}

#[test]
fn file_search_links_a_named_match_without_changing_its_checkout_id() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let path = "src/needle-named.txt";
    let unnamed = "src/needle-unnamed.txt";
    let link = "src/needle-link.txt";
    write(&root, path, "original\n");
    write(&root, unnamed, "unchanged\n");
    std::os::unix::fs::symlink("needle-named.txt", root.join(link)).unwrap();
    commit(&root);
    write(&root, path, "edited\n");
    let pane = fixture.pane_at(&root);
    let changes = listed(&fixture, &pane);
    let before = search(&fixture, &pane, "needle");
    assert!(file(&before, path).get("named").is_none(), "{before}");

    super::checkouts::name_file(&fixture, &pane, &root.join(path));
    let named = fixture.request("pane.files", json!({"pane_id":pane}));
    let named = &named["result"]["files"][0];
    assert_eq!(named["name"], "needle-named.txt");

    let after = search(&fixture, &pane, "needle");
    let row = file(&after, path);
    assert_eq!(row["id"], file(&before, path)["id"], "{after}");
    assert_eq!(row["id"], file(&changes, path)["id"], "{after}");
    assert_eq!(row["changed"], true, "{after}");
    assert_ne!(row["id"], named["id"], "{after}");
    assert!(file(&after, unnamed).get("named").is_none(), "{after}");
    assert!(file(&after, link).get("named").is_none(), "{after}");
    assert_eq!(row["named"], named["id"], "{after}");
}

#[test]
fn file_search_ranks_terms_and_prefers_kept_changes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let ranked = [
        "exact/needle",
        "prefix/needlework.go",
        "word/x-needle.go",
        "part/xneedle.go",
        "needle-dir/plain.go",
        "order/n_e_e_d_l_e.go",
        "n_e/e_d/l_e/plain.go",
    ];
    let ties = [
        "a/tie.go",
        "b/tie.go",
        "longer/tie.go",
        "changed/longest/tie.go",
    ];
    for path in ranked.into_iter().chain(ties).chain(["camel/xNeedle.go"]) {
        write(&root, path, "file contents\n");
    }
    commit(&root);
    write(&root, ties[3], "edited file contents\n");
    write(&root, "untracked/tie.go", "untracked file contents\n");

    let pane = fixture.pane_at(&root);
    let ranked_result = search(&fixture, &pane, "NEEDLE");
    let mut expected = ranked.to_vec();
    expected.insert(2, "camel/xNeedle.go");
    assert_eq!(paths(&ranked_result["files"]), expected);
    assert_eq!(ranked_result["total"], 8);
    assert_eq!(
        paths(&search(&fixture, &pane, "nEeDle plain")["files"]),
        [ranked[4], ranked[6]]
    );
    assert_eq!(
        paths(&search(&fixture, &pane, "NEEDLE-DIR/PL")["files"]),
        [ranked[4]]
    );
    assert_eq!(
        paths(&search(&fixture, &pane, "word/go")["files"]),
        ["word/x-needle.go"]
    );
    let initial = search(&fixture, &pane, "tie");
    assert_eq!(paths(&initial["files"]), ties);
    assert!(initial["files"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row.get("changed").is_none()));

    let kept = listed(&fixture, &pane);
    let reordered = search(&fixture, &pane, "tie");
    assert_eq!(
        paths(&reordered["files"]),
        [ties[3], ties[0], ties[1], ties[2]]
    );
    assert_eq!(reordered["files"][0]["changed"], true);
    assert_eq!(reordered["files"][0]["id"], file(&kept, ties[3])["id"]);
    assert_eq!(reordered["files"][1]["id"], initial["files"][0]["id"]);
    assert_eq!(reordered["files"][1]["printed"], ties[0]);
    let opened = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":reordered["files"][1]["id"]}),
    );
    assert_eq!(
        opened["result"]["text"]["content"], "file contents\n",
        "{opened}"
    );
    assert_eq!(
        open(&fixture, &pane, &reordered["files"][1]["id"])["error"]["code"],
        "change_gone"
    );
    for query in ["", "   ", "test\nname", &"é".repeat(65)] {
        assert_eq!(
            search_reply(&fixture, &pane, query)["error"]["code"],
            "invalid_params",
            "{query:?}"
        );
    }
}

#[test]
fn file_search_reports_match_totals_and_index_truncation() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_SEARCH_PATH_LIMIT", "65")],
    );
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for n in 0..71 {
        write(&root, &format!("a-match-{n:03}.txt"), "tracked\n");
    }
    commit(&root);

    let pane = fixture.pane_at(&root);
    let result = search(&fixture, &pane, "match");
    assert_eq!(result["total"], 65, "{result}");
    assert_eq!(result["truncated"], true);
    let expected: Vec<_> = (0..50).map(|n| format!("a-match-{n:03}.txt")).collect();
    assert_eq!(paths(&result["files"]), expected);
    let missing = search(&fixture, &pane, "a-match-065.txt");
    assert_eq!(missing["total"], 0);
    assert_eq!(missing["truncated"], true);
    assert_eq!(missing["files"], json!([]));
}

fn related_reply(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    fixture.request("pane.file.related", json!({"pane_id":pane,"file_id":id}))
}

fn related(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = related_reply(fixture, pane, id);
        assert_eq!(reply["result"]["type"], "pane_file_related", "{reply}");
        let result = &reply["result"];
        (result["partial"] == false).then(|| result.clone())
    })
}

#[test]
fn file_search_and_related_omit_refused_paths_from_every_count() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    for path in [
        "src/needle.go",
        "src/needle.spec.go",
        "src/.env",
        "src/neighbour.go",
        ".ssh/needle_test.go",
    ] {
        write(&root, path, "tracked content\n");
    }
    commit(&root);
    let pane = fixture.pane_at(&root);
    fixture.reload("extra_secrets = ['needle.spec.go']");

    let matches = search(&fixture, &pane, "needle");
    assert_eq!(matches["total"], 1, "{matches}");
    assert_eq!(paths(&matches["files"]), ["src/needle.go"]);
    assert_eq!(search(&fixture, &pane, ".env")["total"], 0);
    let related = related(&fixture, &pane, &matches["files"][0]["id"]);
    assert_eq!(related["pair"], json!([]), "{related}");
    assert_eq!(paths(&related["together"]), ["src/neighbour.go"]);
    assert_eq!(related["together"][0]["count"], 1);
    assert_eq!(paths(&related["folder"]), ["src/neighbour.go"]);
    assert_eq!(related["folder_total"], 1);
    for hidden in ["needle_test", "needle.spec", ".env"] {
        assert!(!related.to_string().contains(hidden), "{related}");
    }
}

fn checkout_bytes(checkout: &Value) -> String {
    if checkout.is_null() {
        return "null".into();
    }
    format!(
        r#"{{"id":{},"name":{},"branch":{},"default_branch":{},"on_default":{}}}"#,
        checkout["id"],
        checkout["name"],
        checkout["branch"],
        checkout["default_branch"],
        checkout["on_default"]
    )
}

fn search_pending(checkout: &Value) -> String {
    format!(
        r#"{{"id":"named-file-test","result":{{"type":"pane_file_search","checkout":{},"files":[],"total":0,"partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}}}}"#,
        checkout_bytes(checkout)
    )
}

#[test]
fn file_search_newest_request_supersedes_a_waiting_search() {
    let _lock = test_lock();
    let stand_in = StandIn::with_env(&[("HERDR_TEST_SEARCH_HOLD_MS", "2000")]);
    let (root, pane) = stand_in.checkout("one");
    write(&root, "second.txt", "tracked\n");
    commit(&root);
    let fixture = &stand_in.fixture;
    let known = listed(fixture, &pane);
    let stall = root.join(".git/stall-index");
    fs::write(&stall, "").unwrap();
    let address = fixture.server.as_ref().unwrap().ws_addr;
    let mut old = WsClient::connect(address, TEST_TOKEN);
    let mut new = WsClient::connect(address, TEST_TOKEN);
    let after = stand_in.calls().lines().count();

    let before = Instant::now();
    old.send(&request(
        "pane.file.search",
        json!({"pane_id":pane,"query":"base"}),
    ));
    let child = stand_in.child_matching(after, |line| line.contains(" ls-files "));
    new.send(&request(
        "pane.file.search",
        json!({"pane_id":pane,"query":"second"}),
    ));
    assert_eq!(
        old.read_raw(Duration::from_secs(2)),
        search_pending(&known["checkout"])
    );
    assert!(before.elapsed() < Duration::from_millis(1500));
    assert!(alive(child), "the shared index scan was still stalled");
    fs::remove_file(stall).unwrap();
    let first = new.read_json(Duration::from_secs(2));
    let result = if first["result"]["partial"] == true {
        search(fixture, &pane, "second")
    } else {
        first["result"].clone()
    };
    assert_eq!(paths(&result["files"]), ["second.txt"]);
    assert_eq!(
        stand_in
            .calls()
            .lines()
            .skip(after)
            .filter(|line| { line.contains("--no-optional-locks") && line.contains(" ls-files ") })
            .count(),
        1
    );
}

fn lane_calls(stand_in: &StandIn) -> Vec<String> {
    stand_in
        .calls()
        .lines()
        .filter(|line| line.contains("--no-optional-locks"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn file_search_reuses_index_without_git_until_git_add() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    assert_eq!(
        paths(&search(fixture, &pane, "base")["files"]),
        ["base.txt"]
    );
    let before = lane_calls(&stand_in);
    assert_eq!(
        before
            .iter()
            .filter(|line| line.contains(" ls-files "))
            .count(),
        1
    );
    assert!(before
        .iter()
        .any(|line| line.contains("--git-common-dir --git-path objects")));

    write(&root, "new-base.txt", "not in the index yet\n");
    for query in ["b", "ba", "bas", "base", "new-base", "base.txt"] {
        let result = search(fixture, &pane, query);
        assert_eq!(
            result["total"],
            if query == "new-base" { 0 } else { 1 },
            "{result}"
        );
        assert!(result["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|file| file.get("changed").is_none()));
    }
    assert_eq!(lane_calls(&stand_in), before);

    git(&root, &["add", "--", "new-base.txt"]);
    assert_eq!(
        paths(&search(fixture, &pane, "new-base")["files"]),
        ["new-base.txt"]
    );
    let after = lane_calls(&stand_in);
    assert_eq!(
        after[before.len()..]
            .iter()
            .filter(|line| line.contains(" ls-files "))
            .count(),
        1
    );
    assert!(!after[before.len()..]
        .iter()
        .any(|line| line.contains(" --numstat ")));
}

#[test]
fn file_search_related_pairs_both_ways_and_caps_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let source = "src/model/Widget.rs";
    let test_names = [
        "src/model/Widget-test.rs",
        "src/model/Widget.spec.rs",
        "src/model/Widget.test.rs",
        "src/model/WidgetTest.rs",
        "src/model/Widget_test.rs",
        "src/model/test_Widget.rs",
        "other/WidgetTests.rs",
    ];
    let preferred = "src/model/another/widget.hpp";
    for path in [source, preferred, "other/Widget.c"]
        .into_iter()
        .chain(test_names)
    {
        write(&root, path, "tracked\n");
    }
    for n in 0..33 {
        write(&root, &format!("src/model/000-{n:02}.rs"), "neighbour\n");
    }
    commit(&root);

    let pane = fixture.pane_at(&root);
    let all = search(&fixture, &pane, "widget");
    let result = related(&fixture, &pane, &file(&all, source)["id"]);
    let expected: Vec<_> = test_names.into_iter().chain([preferred]).collect();
    assert_eq!(paths(&result["pair"]), expected);
    assert_eq!(result["folder_total"], 39);
    let folder: Vec<_> = (0..30)
        .map(|n| format!("src/model/000-{n:02}.rs"))
        .collect();
    assert_eq!(paths(&result["folder"]), folder);

    for path in test_names {
        let back = related(&fixture, &pane, &file(&all, path)["id"]);
        let pair = paths(&back["pair"]);
        let expected = if path.starts_with("other/") {
            ["other/Widget.c", source, preferred]
        } else {
            [source, preferred, "other/Widget.c"]
        };
        assert_eq!(pair[..3], expected, "{path}");
        assert_eq!(pair.len(), 8, "{path}");
        assert!(!pair.contains(&path), "{path}");
    }
}

fn history_oracle(root: &Path, name: &str) -> Vec<(String, usize)> {
    use std::collections::HashMap;
    let tracked = git(root, &["ls-files", "-z"]);
    let tracked: std::collections::HashSet<_> = tracked.split_terminator('\0').collect();
    let mut counts = HashMap::<String, usize>::new();
    for row in git(
        root,
        &[
            "rev-list",
            "--full-history",
            "--parents",
            "-n",
            "200",
            "HEAD",
            "--",
            name,
        ],
    )
    .lines()
    {
        let mut ids = row.split_ascii_whitespace();
        let oid = ids.next().unwrap();
        if ids.count() > 1 {
            continue;
        }
        let files = git(
            root,
            &[
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--name-only",
                "--no-renames",
                "-r",
                "-z",
                oid,
            ],
        );
        let files: Vec<_> = files.split_terminator('\0').collect();
        if files.len() <= 50 {
            for path in files {
                if path != name && tracked.contains(path) {
                    *counts.entry(path.into()).or_default() += 1;
                }
            }
        }
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_unstable_by(|(left, lc), (right, rc)| rc.cmp(lc).then_with(|| left.cmp(right)));
    counts.truncate(10);
    counts
}

#[test]
fn file_search_related_history_uses_git_peers_and_keeps_completed_history() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let fixture = &stand_in.fixture;
    let ancestor = git(&root, &["rev-parse", "HEAD"]);
    let ancestor_tree = git(&root, &["rev-parse", "HEAD^{tree}"]);
    let side = git(
        &root,
        &[
            "commit-tree",
            ancestor_tree.trim(),
            "-p",
            ancestor.trim(),
            "-m",
            "side history",
        ],
    );
    for n in 0..13 {
        write(&root, &format!("peer-{n:02}.txt"), "original peer\n");
    }
    for path in ["base.txt", "vanished.txt"] {
        write(&root, path, "first co-change\n");
    }
    commit(&root);
    for path in ["base.txt", "peer-00.txt", "vanished.txt"] {
        write(&root, path, "second co-change\n");
    }
    commit(&root);
    write(&root, "base.txt", "wide change\n");
    for n in 0..51 {
        write(&root, &format!("wide/{n:02}.txt"), "wide commit\n");
    }
    commit(&root);
    fs::remove_file(root.join("vanished.txt")).unwrap();
    commit(&root);
    let head = git(&root, &["rev-parse", "HEAD"]);
    write(&root, "base.txt", "merge-specific change\n");
    write(&root, "merge-only.txt", "only in merge\n");
    git(&root, &["add", "-A"]);
    let tree = git(&root, &["write-tree"]);
    let merged = git(
        &root,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            head.trim(),
            "-p",
            side.trim(),
            "-m",
            "two parents",
        ],
    );
    git(&root, &["update-ref", "HEAD", merged.trim()]);

    write(&root, "untracked.txt", "in the checkout only\n");
    let outside = fixture.home.join("outside.txt");
    fs::write(&outside, "outside the checkout\n").unwrap();
    let outside = outside.to_str().unwrap();
    let named = super::super::open::listed(fixture, &pane, &["base.txt", "untracked.txt", outside]);
    let discovered = search(fixture, &pane, "base");
    let id = &file(&discovered, "base.txt")["id"];

    let stall = root.join(".git/stall-history");
    fs::write(&stall, "").unwrap();
    let offset = stand_in.calls().lines().count();
    let first = related_reply(fixture, &pane, &json!(named["base.txt"]));
    assert_eq!(first["result"]["type"], "pane_file_related", "{first}");
    assert_eq!(first["result"]["partial"], true, "{first}");
    assert_eq!(first["result"]["retry_ms"], 500);
    assert!(first["result"]["pair"].is_array());
    assert!(first["result"]["folder"].is_array());
    assert!(first["result"].get("together").is_none(), "{first}");
    let child = stand_in.child_matching(offset, |line| line.contains(" log "));
    assert!(alive(child));
    fs::remove_file(stall).unwrap();

    let expected = history_oracle(&root, "base.txt");
    assert_eq!(expected.len(), 10);
    assert_eq!(expected[0], ("peer-00.txt".into(), 2));
    let result = related(fixture, &pane, id);
    assert_eq!(result["pair"], first["result"]["pair"]);
    assert_eq!(result["folder"], first["result"]["folder"]);
    let peers: Vec<_> = result["together"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["path"].as_str().unwrap().to_owned(),
                row["count"].as_u64().unwrap() as usize,
            )
        })
        .collect();
    assert_eq!(peers, expected);
    let before = lane_calls(&stand_in);
    assert_eq!(related(fixture, &pane, id)["together"], result["together"]);
    assert_eq!(lane_calls(&stand_in), before);
    for path in ["untracked.txt", outside] {
        let result = related(fixture, &pane, &json!(named[path]));
        assert_eq!(result["reason"], "no_checkout", "{result}");
        assert!(result["checkout"].is_null());
        for list in ["pair", "together", "folder"] {
            assert_eq!(result[list], json!([]), "{result}");
        }
        assert_eq!(result["folder_total"], 0);
    }

    let other = fixture.pane_at(&root);
    assert_eq!(
        related_reply(fixture, &other, id)["error"]["code"],
        "file_unknown"
    );
    write(&root, "base.txt", "later change\n");
    write(&root, "peer-00.txt", "later change\n");
    commit(&root);
    assert_eq!(related(fixture, &pane, id)["together"][0]["count"], 3);
    fixture.reload("extra_secrets = ['base.txt']");
    assert_eq!(
        related_reply(fixture, &pane, id)["error"]["code"],
        "file_refused"
    );
}

fn related_pending(checkout: &Value) -> String {
    format!(
        r#"{{"id":"named-file-test","result":{{"type":"pane_file_related","checkout":{},"partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}}}}"#,
        checkout_bytes(checkout)
    )
}

#[test]
fn file_search_and_related_use_exact_pending_wire_shapes() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let fixture = &stand_in.fixture;
    let (unknown_root, unknown) = stand_in.checkout("discovering");
    let named = super::super::open::listed(fixture, &unknown, &["base.txt"]);
    let (known_root, known) = stand_in.checkout("known");
    let report = listed(fixture, &known);
    let target = &file(&report, "base.txt")["id"];

    fs::write(unknown_root.join(".git/stall"), "").unwrap();
    fs::write(known_root.join(".git/stall-index"), "").unwrap();
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    for (pane, id, checkout) in [
        (&unknown, &json!(named["base.txt"]), &Value::Null),
        (&known, target, &report["checkout"]),
    ] {
        let search = raw_reply(
            &mut ws,
            "pane.file.search",
            json!({"pane_id":pane,"query":"base"}),
        );
        assert_eq!(search, search_pending(checkout));
        let related = raw_reply(
            &mut ws,
            "pane.file.related",
            json!({"pane_id":pane,"file_id":id}),
        );
        assert_eq!(related, related_pending(checkout));
    }
}

#[test]
fn file_search_wire_artifacts_and_trace_keep_paths_private() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let path = "private-fixture/unique-search-token.txt";
    write(&root, path, "tracked\n");
    commit(&root);
    let pane = fixture.pane_at(&root);

    let pong = fixture.request("ping", json!({}));
    let caps = &pong["result"]["capabilities"]["named_files"];
    assert_eq!(caps["file_search"], true);
    assert_eq!(caps["file_search"], caps["changes"]);
    let result = search(&fixture, &pane, "unique-search-token");
    assert_eq!(result["total"], 1);
    let id = &file(&result, path)["id"];
    assert!(related(&fixture, &pane, id)["checkout"].is_object());

    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    for file in [log.with_file_name("named-files.log"), log] {
        let log = fs::read_to_string(file).unwrap_or_default();
        for text in [path, "unique-search-token", "private-fixture"] {
            assert!(!log.contains(text), "file search text was logged: {text}");
        }
    }

    fixture.reload("enabled = false");
    assert_eq!(
        search_reply(&fixture, &pane, "base")["error"]["code"],
        "named_files_off"
    );
    assert_eq!(
        related_reply(&fixture, &pane, id)["error"]["code"],
        "named_files_off"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema: Value = serde_json::from_slice(
        &fs::read(root.join("docs/next/api/herdr-api.schema.json")).unwrap(),
    )
    .unwrap();
    let request = &schema["schemas"]["request"];
    for (method, selector, count) in [
        ("pane.file.search", "query", 3),
        ("pane.file.related", "file_id", 2),
    ] {
        let method = request["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["properties"]["method"]["const"] == method)
            .expect(method);
        let target = method["properties"]["params"]["$ref"].as_str().unwrap();
        let params = schema.pointer(target.strip_prefix('#').unwrap()).unwrap();
        let fields = params["properties"].as_object().unwrap();
        assert_eq!(fields.len(), count);
        assert_eq!(fields[selector]["type"], "string");
        assert_eq!(fields["pane_id"]["type"], "string");
    }
    let success = &schema["schemas"]["success_response"];
    assert_eq!(
        success["$defs"]["NamedFilesCapability"]["properties"]["file_search"]["type"],
        "boolean"
    );
    for kind in ["pane_file_search", "pane_file_related"] {
        assert!(
            success.to_string().contains(kind),
            "missing response type {kind}"
        );
    }
    let doc =
        fs::read_to_string(root.join("docs/next/website/src/content/docs/socket-api.mdx")).unwrap();
    for term in [
        "capabilities.named_files.file_search",
        "pane.file.search",
        "pane.file.related",
        "200,000",
        "folder_total",
        "word start",
        "no_checkout",
    ] {
        assert!(
            doc.contains(term),
            "socket API documentation is missing {term}"
        );
    }
}

#[path = "search_fixes.rs"]
mod fixes;
#[path = "measure.rs"]
mod measure;
