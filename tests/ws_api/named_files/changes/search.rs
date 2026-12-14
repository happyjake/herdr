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
