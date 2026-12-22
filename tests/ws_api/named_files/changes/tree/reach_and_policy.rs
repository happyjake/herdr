use super::*;

fn work_count(fixture: &NamedFileServer, pane: &str, sections: usize) -> Value {
    until(|| {
        let reply = fixture.request("pane.work", json!({"pane_id":pane,"count_only":true}));
        let result = &reply["result"];
        (result["partial"] == false
            && result["sections"].as_array().map(Vec::len) == Some(sections))
        .then(|| result.clone())
    })
}

fn linked(root: &Path, path: &Path) {
    git(
        root,
        &["worktree", "add", "-qb", "linked", path.to_str().unwrap()],
    );
}

fn result_code(reply: &Value) -> Option<&str> {
    reply["error"]["code"].as_str()
}

#[test]
fn tree_slice_checkouts_prefers_a_changed_named_worktree_to_its_main() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let main = checkout(&fixture, "main");
    write(&main, "hit.md", "main");
    commit(&main);
    let side = fixture.home.join("side");
    linked(&main, &side);
    write(&side, "hit.md", "linked");
    write(&side, "base.txt", "changed");
    let pane = fixture.pane_at(&own);
    print(&fixture, &pane, "~/side/base.txt");
    mark(
        &read(&fixture, &pane, false, 24),
        "files",
        "~/side/base.txt",
    );
    let list = checkouts(&fixture, &pane);
    assert_eq!(entry(&list, "side")["work"], true);
    print(&fixture, &pane, "hit.md");
    let id = mark(&read(&fixture, &pane, false, 24), "files", "hit.md");
    assert_eq!(
        file_open(&fixture, &pane, &id)["result"]["text"]["content"],
        "linked"
    );
}

#[test]
fn tree_slice_checkouts_prefers_the_last_changed_file_named_in_one_read() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    for (name, contents) in [("aaa", "aaa\n"), ("zzz", "zzz\n")] {
        let root = checkout(&fixture, name);
        write(&root, "hit.md", contents);
        commit(&root);
        write(&root, "base.txt", "changed\n");
    }

    let opened = [("aaa", "zzz"), ("zzz", "aaa")].map(|(first, last)| {
        let pane = fixture.pane();
        let first = format!("~/{first}/base.txt");
        let last = format!("~/{last}/base.txt");
        print(&fixture, &pane, &format!("{first}\n{last}"));
        let names = read(&fixture, &pane, false, 24);
        mark(&names, "files", &first);
        mark(&names, "files", &last);
        let list = checkouts(&fixture, &pane);
        assert_eq!(entry(&list, "aaa")["work"], true, "{list}");
        assert_eq!(entry(&list, "zzz")["work"], true, "{list}");

        print(&fixture, &pane, "hit.md");
        let id = mark(&read(&fixture, &pane, false, 24), "files", "hit.md");
        file_open(&fixture, &pane, &id)["result"]["text"]["content"].clone()
    });
    assert_eq!(opened, [json!("zzz\n"), json!("aaa\n")]);
}

#[test]
fn tree_slice_work_forgets_a_closed_childs_relative_root_and_preview_header() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let child_root = checkout(&fixture, "child");
    write(&child_root, "only-child.txt", "child");
    commit(&child_root);
    let pane = fixture.pane_at(&own);
    let reporter = agent(&fixture, &pane);
    let child = started(&reporter, &pane, &child_root);
    reporter.stop();
    let checkout = entry(&checkouts(&fixture, &pane), "child")["id"].clone();
    let params = json!({"pane_id":pane,"checkout_id":checkout});
    let tree = level(&fixture, params.clone());
    let id = tree["entries"][0]["id"].clone();
    assert_eq!(
        file_open(&fixture, &pane, &id)["result"]["checkout"]["id"],
        checkout
    );

    close(&fixture, &child);
    work_count(&fixture, &pane, 1);
    let opened = file_open(&fixture, &pane, &id);
    print(&fixture, &pane, "only-child.txt");
    let named = read(&fixture, &pane, false, 24);
    let next = ask(&fixture, params);
    assert_eq!(
        (
            opened["result"].get("checkout"),
            &named["files"],
            result_code(&next)
        ),
        (None, &json!([]), Some("checkout_unknown"))
    );
}

#[test]
fn tree_slice_tree_learns_the_own_root_from_a_subdirectory() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "checkout");
    fs::create_dir(own.join("src")).unwrap();
    let pane = fixture.pane_at(&own.join("src"));
    root_level(&fixture, &pane);
    print(&fixture, &pane, "base.txt");
    mark(&read(&fixture, &pane, false, 24), "files", "base.txt");
}

#[test]
fn tree_slice_work_count_learns_the_own_linked_checkout_root() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let main = checkout(&fixture, "main");
    let side = fixture.home.join("side");
    linked(&main, &side);
    write(&side, "base.txt", "linked");
    fs::create_dir(side.join("src")).unwrap();
    let pane = fixture.pane_at(&side.join("src"));
    work_count(&fixture, &pane, 1);
    print(&fixture, &pane, "base.txt");
    let id = mark(&read(&fixture, &pane, false, 24), "files", "base.txt");
    assert_eq!(
        file_open(&fixture, &pane, &id)["result"]["text"]["content"],
        "linked"
    );
}

#[test]
fn tree_slice_refused_main_checkout_never_grants_tree_or_relative_paths() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")],
    );
    let own = checkout(&fixture, "own");
    let external = fixture.home.parent().unwrap().join("outside");
    let storage = fixture.home.join("storage");
    fs::create_dir(&external).unwrap();
    git(
        &external,
        &[
            "init",
            "-qb",
            "main",
            "--separate-git-dir",
            storage.to_str().unwrap(),
        ],
    );
    git(&external, &["config", "user.name", "Test"]);
    git(&external, &["config", "user.email", "test@example.invalid"]);
    write(&external, "src/doc.md", "outside");
    commit(&external);
    let side = fixture.home.join("side");
    linked(&external, &side);
    let pane = fixture.pane_at(&own);
    let reporter = agent(&fixture, &pane);
    started(&reporter, &pane, &side);
    reporter.stop();
    let checkouts = checkouts(&fixture, &pane);
    assert_eq!(
        checkouts["checkouts"].as_array().map(Vec::len),
        Some(1),
        "{checkouts}"
    );
    print(&fixture, &pane, "src/doc.md\n~/side/src/");
    let marks = read(&fixture, &pane, true, 24);
    let id = mark(&marks, "folders", "~/side/src/");
    let reply = complete(
        &fixture,
        "pane.tree",
        json!({"pane_id":pane,"folder_id":id}),
    );
    assert_eq!(
        (&marks["files"], result_code(&reply)),
        (&json!([]), Some("checkout_unknown")),
        "{reply}"
    );
}

#[test]
fn tree_slice_flat_ids_are_unknown_to_all_checkout_file_methods() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "checkout");
    let target = write(&own, "src/lib.rs", "pub fn target_symbol() {}\n");
    write(&own, "src/lib_test.rs", "test");
    commit(&own);
    let flat = write(&fixture.home, "notes/plain.txt", "plain");
    let pane = fixture.pane_at(&own);
    let id = name_folder(&fixture, &pane, "~/notes/");
    let listing = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    let file = &listing["files"][0]["id"];
    let version = file_open(&fixture, &pane, file)["result"]["file"]["version"].clone();
    fs::remove_file(&flat).unwrap();
    symlink(&target, &flat).unwrap();
    assert_eq!(
        result_code(&file_open(&fixture, &pane, file)),
        Some("file_refused")
    );
    let replies: Vec<_> = [
        ("pane.file.history", json!({"pane_id":pane,"file_id":file})),
        ("pane.file.related", json!({"pane_id":pane,"file_id":file})),
        (
            "pane.name.find",
            json!({"pane_id":pane,"file_id":file,"name":"target_symbol"}),
        ),
        (
            "pane.line.change",
            json!({"pane_id":pane,"file_id":file,"version":version,"line":1}),
        ),
    ]
    .into_iter()
    .map(|(method, params)| complete(&fixture, method, params))
    .collect();
    assert!(
        replies
            .iter()
            .all(|reply| result_code(reply) == Some("file_unknown")
                && !reply.to_string().contains("g_")),
        "{replies:?}"
    );
}

#[test]
fn tree_slice_named_folder_keeps_its_alias_for_the_list_and_child_opens() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    write(&fixture.home, "real/notes.txt", "private");
    write(&fixture.home, "real/keep.md", "public");
    symlink(fixture.home.join("real"), fixture.home.join("alias_dir")).unwrap();
    let pane = fixture.pane();
    let id = name_folder(&fixture, &pane, "~/alias_dir");
    let before = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    let private = &before["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "notes.txt")
        .unwrap()["id"];
    fixture.reload("extra_secrets = ['**/alias_dir/*.txt']");
    print(&fixture, &pane, "~/alias_dir/notes.txt");
    let marks = read(&fixture, &pane, true, 24);
    assert_eq!(marks["files"], json!([]));
    let opened = file_open(&fixture, &pane, private);
    let after = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    assert_eq!(
        (
            result_code(&opened),
            &after["folder"]["path"],
            &after["hidden"],
            rows(&after, "files")
        ),
        (
            Some("file_refused"),
            &json!("~/alias_dir"),
            &json!(1),
            vec!["keep.md".to_owned()]
        ),
        "{opened} {after}"
    );
}

#[test]
fn tree_slice_named_folder_secret_glob_gives_the_same_answer_with_or_without_slash() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    write(&fixture.home, "real/notes.txt", "private");
    symlink(fixture.home.join("real"), fixture.home.join("alias_dir")).unwrap();
    fixture.reload("extra_secrets = ['**/alias_dir/**']");
    let pane = fixture.pane();
    print(&fixture, &pane, "~/alias_dir\n~/alias_dir/");
    assert_eq!(read(&fixture, &pane, true, 24)["folders"], json!([]));
}

#[cfg(debug_assertions)]
#[test]
fn tree_slice_truncated_index_does_not_disprove_a_tracked_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_SEARCH_PATH_LIMIT", "2")],
    );
    let root = checkout(&fixture, "checkout");
    write(&root, "z-folder/leaf.txt", "tracked");
    commit(&root);
    let pane = fixture.pane_at(&root);
    let initial = root_level(&fixture, &pane);
    assert!(initial.get("truncated").is_none(), "{initial}");
    assert_eq!(initial["entries"][0]["name"], "z-folder");
    let params = json!({"pane_id":pane,"folder_id":initial["entries"][0]["id"]});
    assert_eq!(
        rows(&level(&fixture, params.clone()), "entries"),
        ["leaf.txt"]
    );

    git(&root, &["rm", "--cached", "z-folder/leaf.txt"]);
    let missing = until(|| {
        let reply = ask(&fixture, params.clone());
        (reply["result"]["partial"] != true).then_some(reply)
    });
    assert_eq!(result_code(&missing), Some("folder_unknown"));

    write(&root, "a.txt", "sorts before the folder");
    git(&root, &["add", "--", "a.txt", "z-folder/leaf.txt"]);
    let truncated = level(&fixture, params);
    assert_eq!(truncated["kind"], "tree", "{truncated}");
    assert_eq!(truncated["truncated"], true);
    assert_eq!(truncated["entries"], json!([]));
}

#[test]
fn tree_slice_relisted_file_id_uses_the_current_folder_alias() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "checkout");
    write(&root, "src/leaf.txt", "tracked");
    commit(&root);
    let first = fixture.home.join("first-link");
    let second = fixture.home.join("second-link");
    symlink(root.join("src"), &first).unwrap();
    symlink(root.join("src"), &second).unwrap();
    let pane = fixture.pane_at(&root);
    let folder = name_folder(&fixture, &pane, "~/first-link/");
    let list = |folder: &Value| level(&fixture, json!({"pane_id":pane,"folder_id":folder}));
    let file = list(&folder)["entries"][0]["id"].clone();
    let assert_opens = |id: &Value| {
        let reply = file_open(&fixture, &pane, id);
        assert_eq!(reply["result"]["text"]["content"], "tracked", "{reply}");
    };
    assert_opens(&file);

    fs::remove_file(first).unwrap();
    assert_eq!(
        result_code(&file_open(&fixture, &pane, &file)),
        Some("file_refused")
    );
    let next = name_folder(&fixture, &pane, "~/second-link/");
    assert_eq!(list(&next)["entries"][0]["id"], file);
    assert_opens(&file);

    let direct = root_level(&fixture, &pane)["entries"][0]["id"].clone();
    assert_eq!(list(&direct)["entries"][0]["id"], file);
    assert_eq!(list(&next)["entries"][0]["id"], file);
    fs::remove_file(second).unwrap();
    assert_opens(&file);
}

#[test]
fn tree_slice_tree_gives_source_folders_with_file_only_secret_names() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "checkout");
    write(&own, "src/tokens/colors.ts", "export const colors = [];\n");
    commit(&own);
    let pane = fixture.pane_at(&own);
    let root = root_level(&fixture, &pane);
    let src = level(
        &fixture,
        json!({"pane_id":pane,"folder_id":root["entries"][0]["id"]}),
    );
    assert_eq!(rows(&src, "entries"), ["tokens"]);
    let tokens = level(
        &fixture,
        json!({"pane_id":pane,"folder_id":src["entries"][0]["id"]}),
    );
    assert_eq!(
        file_open(&fixture, &pane, &tokens["entries"][0]["id"])["result"]["text"]["content"],
        "export const colors = [];\n"
    );
}

#[test]
fn tree_slice_local_read_marks_survive_four_fallback_roots_and_many_misses() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let pane = fixture.pane_at(&own);
    let reporter = agent(&fixture, &pane);
    for n in 0..4 {
        let root = checkout(&fixture, &format!("child-{n}"));
        started(&reporter, &pane, &root);
    }
    reporter.stop();
    checkouts(&fixture, &pane);
    let mut window = String::from("base.txt\n");
    for n in 0..215 {
        window.push_str(&format!("absent-{n:03}.txt\n"));
    }
    print(&fixture, &pane, &window);
    let marks = read(&fixture, &pane, false, 250);
    assert!(marks["text"].as_str().unwrap().contains("base.txt"));
    mark(&marks, "files", "base.txt");
}

#[test]
fn tree_slice_a_window_without_candidates_still_records_a_clear_before_renaming() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let other = checkout(&fixture, "other");
    let pane = fixture.pane_at(&own);
    let path = "~/other/base.txt";
    print(&fixture, &pane, path);
    mark(&read(&fixture, &pane, false, 24), "files", path);
    work_count(&fixture, &pane, 1);
    print(&fixture, &pane, "cleared");
    assert_eq!(read(&fixture, &pane, false, 24)["files"], json!([]));
    write(&other, "base.txt", "changed");
    print(&fixture, &pane, path);
    mark(&read(&fixture, &pane, false, 24), "files", path);
    work_count(&fixture, &pane, 2);
}

#[test]
fn tree_slice_named_checkout_root_omits_its_folder_id() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let pane = fixture.pane_at(&own);
    let id = name_folder(&fixture, &pane, "~/own/");
    let root = level(&fixture, json!({"pane_id":pane,"folder_id":id}));
    assert_eq!(root["folder"], json!({"path":""}));
}

#[path = "reach_and_policy/scope_memory.rs"]
mod scope_memory;
