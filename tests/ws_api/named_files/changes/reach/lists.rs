use super::*;

#[test]
fn scoped_index_alternating_readers_keep_each_panes_name_pass() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let log = base.join("names.log");
    let f = NamedFileServer::start_with(
        base,
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_SEARCH_PASS_LOG", log.to_str().unwrap()),
        ],
    );
    let root = f.home.join("project");
    repo(&root, "main");
    let external = external(&f, "other");
    let first = f.pane_at(&root);
    let second = f.pane_at(&root);
    let by = agent(&f, &second);
    started(&by, &second, &external);
    by.stop();
    let mut targets = vec![];
    for pane in [first, second] {
        name_files(&f, &pane, &["base.txt".into()]);
        let file = id(&f, &pane, "base.txt");
        let level = complete(&f, "pane.tree", json!({"pane_id":pane}));
        assert_eq!(level["result"]["total"], 1, "{level}");
        targets.push((pane, file));
    }
    for (pane, file) in targets.iter().chain(&targets) {
        for (method, params) in [
            ("pane.tree", json!({"pane_id":pane})),
            ("pane.file.search", json!({"pane_id":pane,"query":"base"})),
            ("pane.file.related", json!({"pane_id":pane,"file_id":file})),
            (
                "pane.name.find",
                json!({"pane_id":pane,"file_id":file,"name":"base_name"}),
            ),
        ] {
            let reply = complete(&f, method, params);
            assert_eq!(reply["result"]["partial"], false, "{method} {reply}");
            assert!(reply["result"].get("reason").is_none(), "{method} {reply}");
        }
    }
    let log = fs::read_to_string(log).unwrap();
    assert_eq!(
        log.lines().filter(|line| *line == "names 1").count(),
        2,
        "{log}"
    );
}

#[test]
fn scoped_git_links_are_checked_at_each_metadata_level() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "project");
    let pane = f.pane_at(&root);
    let elsewhere = external(&f, "other");
    let metadata = root.join(".git");
    let check = || work(&f, &pane, true);
    let before = check();
    assert_eq!(
        before["sections"][0]["checkout"]["name"], "project",
        "{before}"
    );
    for level in ["", "objects", "objects/info", "objects/pack", "refs"] {
        let link = metadata.join(level).join("link");
        symlink(elsewhere.join(".git/HEAD"), &link).unwrap();
        let blocked = check();
        fs::remove_file(&link).unwrap();
        assert_eq!(
            blocked["blocked"][0]["why"], "git_elsewhere",
            "{level} {blocked}"
        );
        symlink(metadata.join("HEAD"), &link).unwrap();
        let allowed = check();
        assert_eq!(
            allowed["sections"][0]["checkout"]["name"], "project",
            "{level} {allowed}"
        );
        fs::remove_file(&link).unwrap();
    }
    let home = f.home.join("local");
    repo(&home, "main");
    symlink(elsewhere.join(".git/HEAD"), home.join(".git/link")).unwrap();
    let local = work(&f, &f.pane_at(&home), true);
    assert_eq!(local["sections"][0]["checkout"]["name"], "local", "{local}");
}

#[test]
fn scoped_git_links_check_worktree_records_and_allow_ordinary_clones() {
    let _lock = test_lock();
    let f = server();
    let source = f.home.join("source");
    repo(&source, "main");
    let parent = f.home.parent().unwrap().canonicalize().unwrap();
    git(
        &parent,
        &["clone", "-q", source.to_str().unwrap(), "ordinary"],
    );
    let ordinary = work(&f, &f.pane_at(&parent.join("ordinary")), true);
    assert_eq!(
        ordinary["sections"][0]["checkout"]["name"], "ordinary",
        "{ordinary}"
    );
    let root = parent.join("project");
    git(
        &parent,
        &[
            "clone",
            "-q",
            "--reference",
            source.to_str().unwrap(),
            source.to_str().unwrap(),
            "project",
        ],
    );
    let side = parent.join("side");
    git(
        &root,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let pane = f.pane_at(&side);
    let before = work(&f, &pane, true);
    assert_eq!(
        before["sections"][0]["checkout"]["name"], "side",
        "{before}"
    );
    let admin = PathBuf::from(git(&side, &["rev-parse", "--absolute-git-dir"]).trim());
    symlink(root.join(".git/HEAD"), admin.join("own")).unwrap();
    assert_eq!(
        work(&f, &pane, true)["sections"][0]["checkout"]["name"],
        "side"
    );
    symlink(source.join(".git/HEAD"), admin.join("link")).unwrap();
    let after = work(&f, &pane, true);
    assert_eq!(after["blocked"][0]["why"], "git_elsewhere", "{after}");
}

#[test]
fn scoped_library_marks_and_lists_source_files_beside_a_copied_store() {
    let _lock = test_lock();
    let f = server();
    let root = f.home.join("project");
    repo(&root, "main");
    let source = [
        "library/accounts/login.rb",
        "library/calendars/month.js",
        "library/containers/list.php",
    ];
    let copied = "src/Library/Sharing/Share.swift";
    for name in source.into_iter().chain([copied]) {
        let file = root.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "initial\n").unwrap();
    }
    commit(&root);
    for name in source.into_iter().chain([copied]) {
        fs::write(root.join(name), "changed\n").unwrap();
    }
    let pane = f.pane_at(&root);
    name_files(&f, &pane, &source.map(str::to_owned));
    let result = work(&f, &pane, false);
    assert_eq!(result["total"], 3, "{result}");
    assert_eq!(result["hidden"], 1, "{result}");
    let tree = complete(&f, "pane.tree", json!({"pane_id":pane}));
    let entries = tree["result"]["entries"].as_array().unwrap();
    assert!(entries.iter().any(|row| row["name"] == "library"), "{tree}");
    assert!(!entries.iter().any(|row| row["name"] == "src"), "{tree}");
}

#[test]
fn scoped_library_tree_follows_the_case_on_disk_when_the_index_differs() {
    let _lock = test_lock();
    let f = server();
    let root = f.home.join("checkout");
    repo(&root, "main");
    for path in [
        "source/Library/accounts/login.rb",
        "copy/library/Sharing/entry.txt",
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "text").unwrap();
    }
    commit(&root);
    if !root.join("source/library").exists() {
        return;
    }
    for (from, to) in [
        ("source/Library", "source/library"),
        ("copy/library", "copy/Library"),
    ] {
        fs::rename(root.join(from), root.join("between")).unwrap();
        fs::rename(root.join("between"), root.join(to)).unwrap();
    }
    let pane = f.pane_at(&root);
    let result = complete(&f, "pane.tree", json!({"pane_id":pane}));
    let rows = result["result"]["entries"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["name"] == "source"), "{result}");
    assert!(!rows.iter().any(|row| row["name"] == "copy"), "{result}");
}

#[test]
fn metadata_links_use_the_same_marker_identity_as_project_admission() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "project");
    let other = external(&f, "other");
    let marker = root.join(".git");
    fs::rename(&marker, root.join(".GiT")).unwrap();
    if !marker.is_dir() {
        fs::rename(root.join(".GiT"), &marker).unwrap();
    }
    let pane = f.pane_at(&root);
    let link = marker.join("alias");
    symlink("HEAD", &link).unwrap();
    let allowed = work(&f, &pane, true);
    assert_eq!(
        allowed["sections"][0]["checkout"]["name"], "project",
        "{allowed}"
    );
    fs::remove_file(&link).unwrap();
    symlink(other.join(".git/HEAD"), &link).unwrap();
    let blocked = work(&f, &pane, true);
    assert_eq!(blocked["blocked"][0]["why"], "git_elsewhere", "{blocked}");
}

#[test]
fn scoped_git_links_recheck_an_indirect_target_after_warming_the_project() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "project");
    let other = external(&f, "other");
    let marker = root.join(".git");
    let inside = marker.join("refs/heads/alias");
    symlink(marker.join("HEAD"), &inside).unwrap();
    symlink(&inside, marker.join("alias")).unwrap();
    let pane = f.pane_at(&root);
    name_files(&f, &pane, &["base.txt".to_owned()]);
    let file = id(&f, &pane, "base.txt");
    fs::remove_file(&inside).unwrap();
    symlink(other.join(".git/HEAD"), &inside).unwrap();
    assert_eq!(marks(&f, &pane), json!([]));
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
    assert_eq!(work(&f, &pane, true)["blocked"][0]["why"], "git_elsewhere");
}

#[test]
fn scoped_git_links_recheck_the_worktrees_own_refs_after_warming() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "project");
    let other = external(&f, "other");
    let side = main.with_file_name("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let refs = main.join(".git/worktrees/side/refs");
    fs::create_dir_all(&refs).unwrap();
    let pane = f.pane_at(&side);
    name_files(&f, &pane, &["base.txt".to_owned()]);
    symlink(other.join(".git/HEAD"), refs.join("alias")).unwrap();
    assert_eq!(marks(&f, &pane), json!([]));
    assert_eq!(work(&f, &pane, true)["blocked"][0]["why"], "git_elsewhere");
}
