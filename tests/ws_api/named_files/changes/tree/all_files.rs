use super::*;

#[test]
fn all_files_joins_each_level_and_checks_file_ids_again() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    write(&root, ".gitignore", "cache/\n*.log\n");
    write(&root, "src/tracked.rs", "tracked");
    write(&root, ".env", "hidden");
    commit(&root);
    let ignored = write(&root, "cache/result.log", "ignored");
    write(&root, "src/new.rs", "new");
    write(&root, "src/.env", "hidden");
    write(&root, ".ssh/keys", "hidden");
    let loose = write(&root, "loose.txt", "loose");
    symlink(&loose, root.join("link")).unwrap();
    symlink(root.join("src"), root.join("alias")).unwrap();
    let pane = fixture.pane_at(&root);
    let result = level(&fixture, json!({"pane_id":pane,"all_files":true}));
    assert_eq!(
        rows(&result, "entries"),
        ["cache", "src", ".gitignore", "base.txt", "loose.txt"]
    );
    assert_eq!(result["hidden"], 2);
    assert_eq!(result["total"], 5);
    let entries = result["entries"].as_array().unwrap();
    for (i, row) in entries.iter().enumerate() {
        assert_eq!(
            row.get("untracked"),
            matches!(i, 0 | 4).then_some(&Value::Bool(true))
        );
    }
    let src = json!({"pane_id":pane,"folder_id":entries[1]["id"]});
    assert_eq!(
        rows(&level(&fixture, src.clone()), "entries"),
        ["tracked.rs"]
    );
    let mut all = src;
    all["all_files"] = true.into();
    let sub = level(&fixture, all);
    assert_eq!(rows(&sub, "entries"), ["new.rs", "tracked.rs"]);
    assert_eq!(sub["hidden"], 1);
    for switch in [false, true] {
        let cache = level(
            &fixture,
            json!({"pane_id":pane,"folder_id":entries[0]["id"],"all_files":switch}),
        );
        assert_eq!(rows(&cache, "entries"), ["result.log"]);
        let row = &cache["entries"][0];
        assert_eq!(row["untracked"], true);
        assert_eq!(
            file_open(&fixture, &pane, &row["id"])["result"]["text"]["content"],
            "ignored"
        );
    }
    let id = &entries[4]["id"];
    assert_eq!(
        file_open(&fixture, &pane, id)["result"]["text"]["content"],
        "loose"
    );
    fs::rename(&loose, fixture.home.join("moved.txt")).unwrap();
    assert!(file_open(&fixture, &pane, id).get("error").is_some());
    symlink(ignored, &loose).unwrap();
    assert!(file_open(&fixture, &pane, id).get("error").is_some());
    assert_eq!(
        rows(&root_level(&fixture, &pane), "entries"),
        ["src", ".gitignore", "base.txt"]
    );
}

#[test]
fn all_files_counts_hidden_names_beyond_the_cut() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    for n in 0..510 {
        write(&root, &format!("file-{n:03}"), "");
    }
    write(&root, "z.key", "hidden");
    write(&root, "z/file", "untracked");
    let pane = fixture.pane_at(&root);
    let result = level(&fixture, json!({"pane_id":pane,"all_files":true}));
    let names = rows(&result, "entries");
    assert_eq!(names.len(), 500);
    assert_eq!(names[0], "z");
    assert_eq!(names[499], "file-497");
    assert_eq!(result["total"], 512);
    assert_eq!(result["more"], 12);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["hidden"], 1);
}

#[test]
fn all_files_restores_the_normal_level_when_a_folder_becomes_tracked() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    write(&root, "src/one.rs", "new");
    write(&root, "src/two.rs", "other");
    let pane = fixture.pane_at(&root);
    let all = || level(&fixture, json!({"pane_id":pane,"all_files":true}));
    let before = all();
    assert_eq!(before["entries"][0]["untracked"], true);
    git(&root, &["add", "--", "src/one.rs"]);
    let direct = level(
        &fixture,
        json!({"pane_id":pane,"folder_id":before["entries"][0]["id"]}),
    );
    assert_eq!(rows(&direct, "entries"), ["one.rs"]);
    let after = all();
    let folder = &after["entries"][0];
    assert!(folder.get("untracked").is_none(), "{after}");
    let normal = level(&fixture, json!({"pane_id":pane,"folder_id":folder["id"]}));
    assert_eq!(rows(&normal, "entries"), ["one.rs"]);
}

#[test]
fn all_files_does_not_label_the_unread_tail_of_the_index_untracked() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_SEARCH_PATH_LIMIT", "2")],
    );
    let root = checkout(&fixture, "checkout");
    write(&root, "src-file", "tracked");
    write(&root, "src/leaf", "tracked");
    write(&root, "z.txt", "tracked");
    commit(&root);
    write(&root, "early/file", "loose");
    write(&root, "notes", "loose");
    let pane = fixture.pane_at(&root);
    let result = level(&fixture, json!({"pane_id":pane,"all_files":true}));
    assert_eq!(result["truncated"], true);
    assert_eq!(
        rows(&result, "entries"),
        ["early", "base.txt", "notes", "src-file"]
    );
    assert_eq!(result["entries"][0]["untracked"], true);
    assert_eq!(result["entries"][2]["untracked"], true);
}

#[test]
fn list_refresh_opens_index_leaves_that_are_directories_on_disk() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    let source = checkout(&fixture, "source");
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            "module",
        ],
    );
    let replaced = write(&root, "replaced", "file");
    let gone = write(&root, "gone", "old");
    symlink("module", root.join("pointer")).unwrap();
    commit(&root);
    fs::remove_file(replaced).unwrap();
    fs::remove_file(gone).unwrap();
    write(&root, "replaced/base.txt", "new");
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q", "-b", "main"]);
    write(&nested, "base.txt", "draft");
    let pane = fixture.pane_at(&root);
    let result = level(&fixture, json!({"pane_id":pane,"all_files":true}));
    let find = |name: &str| {
        result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("{result}"))
    };
    for name in ["pointer", "gone"] {
        let row = find(name);
        assert_eq!(row["kind"], "file", "{result}");
        assert!(row.get("untracked").is_none(), "{row}");
        assert!(file_open(&fixture, &pane, &row["id"])
            .get("error")
            .is_some());
    }
    assert_eq!(find("nested")["untracked"], true);
    assert!(find("module").get("untracked").is_none());
    for name in ["nested", "module", "replaced"] {
        let row = find(name);
        assert_eq!(row["kind"], "folder", "{row}");
        for switch in [false, true] {
            let child = level(
                &fixture,
                json!({"pane_id":pane,"folder_id":row["id"],"all_files":switch}),
            );
            assert_eq!(rows(&child, "entries"), ["base.txt"], "{name}: {child}");
        }
    }
}

#[test]
fn list_refresh_matches_disk_spellings_only_for_absent_index_names() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    git(&root, &["config", "core.precomposeunicode", "true"]);
    for name in ["README.md", "café.md", "Docs/leaf"] {
        write(&root, name, "content");
    }
    commit(&root);
    let mut expected = vec!["Docs", "README.md", "base.txt", "café.md", "copy"];
    let mut loose = vec!["copy"];
    for (tracked, disk) in [
        ("README.md", "readme.md"),
        ("café.md", "cafe\u{301}.md"),
        ("Docs", "docs"),
    ] {
        fs::rename(root.join(tracked), root.join("stage")).unwrap();
        fs::rename(root.join("stage"), root.join(disk)).unwrap();
        if !root.join(tracked).exists() {
            if tracked == "Docs" {
                write(&root, "Docs/leaf", "tracked");
            } else {
                write(&root, tracked, "tracked");
            }
            expected.push(disk);
            loose.push(disk);
        }
    }
    fs::hard_link(root.join("base.txt"), root.join("copy")).unwrap();
    expected.sort_by_key(|name| (!matches!(*name, "Docs" | "docs"), *name));
    let pane = fixture.pane_at(&root);
    let result = level(&fixture, json!({"pane_id":pane,"all_files":true}));
    assert_eq!(rows(&result, "entries"), expected, "{result}");
    assert_eq!(result["total"], expected.len());
    assert_eq!(result["hidden"], 0);
    for row in result["entries"].as_array().unwrap() {
        assert_eq!(
            row["untracked"] == true,
            loose.contains(&row["name"].as_str().unwrap()),
            "{row}"
        );
    }
}
