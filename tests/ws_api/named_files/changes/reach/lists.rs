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

#[test]
fn scoped_git_links_in_external_bare_storage_block_local_and_external_worktrees() {
    let _lock = test_lock();
    let f = server();
    let source = external(&f, "source");
    let parent = source.parent().unwrap();
    let storage = parent.join("store.git");
    git(
        &source,
        &["clone", "--bare", ".", storage.to_str().unwrap()],
    );
    let mut readers = Vec::new();
    for side in [parent.join("outside"), f.home.join("inside")] {
        git(&storage, &["worktree", "add", "-q", side.to_str().unwrap()]);
        fs::write(side.join("base.txt"), "edited\n").unwrap();
        let pane = f.pane_at(&side);
        let list = work(&f, &pane, false);
        let changed = &list["sections"][0]["files"][0]["id"];
        assert!(changed.is_string(), "{list}");
        assert!(open(&f, &pane, changed)["result"]["patch"].is_string());
        let commits = complete(&f, "pane.commits", json!({"pane_id":pane}));
        let commit = &commits["result"]["landed"][0]["id"];
        assert!(commit.is_string(), "{commits}");
        let card = json!({"pane_id":pane,"id":commit});
        let files = complete(&f, "pane.commit.files", card.clone());
        assert_eq!(files["result"]["files"][0]["path"], "base.txt", "{files}");
        readers.push((pane, card, changed.clone()));
    }
    let link = storage.join("objects/pack/link");
    symlink(source.join(".git/HEAD"), &link).unwrap();
    for (pane, card, changed) in readers {
        let list = work(&f, &pane, false);
        assert_eq!(list["blocked"][0]["why"], "git_elsewhere", "{list}");
        assert_eq!(list["sections"], json!([]), "{list}");
        let commits = complete(&f, "pane.commits", json!({"pane_id":pane}));
        assert_eq!(commits["result"]["reason"], "no_checkout", "{commits}");
        assert_eq!(commits["result"]["landed"], json!([]), "{commits}");
        let files = complete(&f, "pane.commit.files", card);
        assert_eq!(files["error"]["code"], "commit_unknown", "{files}");
        let change = open(&f, &pane, &changed);
        assert_eq!(change["error"]["code"], "change_unknown", "{change}");
    }
}

#[test]
fn pane_reach_external_reads_stay_busy_until_a_started_folder_is_judged() {
    let _lock = test_lock();
    let log = checkouts::stand_in(&[
        ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
    ]);
    let f = &log.fixture;
    let root = external(f, "project");
    let pane = f.pane();
    let by = agent(f, &pane);
    let child = started(&by, &pane, &root);
    by.stop();
    fs::write(f.home.join("local.txt"), "local").unwrap();
    fs::write(f.home.join("target.txt"), "inside").unwrap();
    symlink(f.home.join("target.txt"), root.join("target.txt")).unwrap();
    fs::write(root.join("source.txt"), "outside").unwrap();
    symlink(root.join("source.txt"), f.home.join("source.txt")).unwrap();
    name_files(
        f,
        &pane,
        &[
            root.join("base.txt").display().to_string(),
            f.home.join("local.txt").display().to_string(),
            root.join("target.txt").display().to_string(),
            f.home.join("source.txt").display().to_string(),
        ],
    );
    let local = id(f, &pane, "local.txt");
    let aliases = ["target.txt", "source.txt"].map(|name| id(f, &pane, name));
    for alias in &aliases {
        assert!(opened(f, &pane, alias)["result"].is_object());
    }
    let file = id(f, &pane, "base.txt");
    let first = opened(f, &pane, &file);
    let version = &first["result"]["file"]["version"];
    assert!(version.is_string(), "{first}");
    let checkout = work(f, &pane, false)["sections"][0]["checkout"]["id"].clone();
    let commits = complete(
        f,
        "pane.commits",
        json!({"pane_id":pane,"checkout_id":checkout}),
    );
    let commit = &commits["result"]["landed"][0]["id"];
    assert!(commit.is_string(), "{commits}");
    let files = complete(f, "pane.commit.files", json!({"pane_id":pane,"id":commit}));
    let blob = &files["result"]["files"][0]["id"];
    assert!(blob.is_string(), "{files}");
    let preview = json!({"pane_id":pane,"file_id":blob,"preview":2});
    let shown = complete(f, "pane.file.open", preview.clone());
    assert_eq!(shown["result"]["text"]["content"], "original\n", "{shown}");

    // Force a fresh layout check, then hold it across the file requests.
    let stall = root.join(".git/stall");
    fs::write(&stall, "").unwrap();
    git(&root, &["config", "test.layout", "changed"]);
    let before = Instant::now();
    let busy = opened(f, &pane, &file);
    let waited = before.elapsed();
    let here = opened(f, &pane, &local);
    let stat = f.request("pane.file.stat", json!({"pane_id":pane,"file_id":file}));
    let chunk = f.request(
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":file,"version":version,"offset":0}),
    );
    let links = f.request(
        "pane.file.links",
        json!({"pane_id":pane,"file_id":file,"version":version,"start_byte":0,"end_byte":9}),
    );
    let held = f.request("pane.file.open", preview);
    let via_links = aliases.map(|alias| opened(f, &pane, &alias));
    fs::remove_file(stall).unwrap();
    assert_eq!(here["result"]["text"]["content"], "local", "{here}");
    for response in [busy, stat, chunk, links, held]
        .into_iter()
        .chain(via_links)
    {
        assert_eq!(response["error"]["code"], "file_busy", "{response}");
    }
    assert!(waited >= Duration::from_secs(1), "{waited:?}");
    move_pane(f, &child, &f.home);
    let gone = opened(f, &pane, &file);
    assert_eq!(gone["error"]["code"], "file_refused", "{gone}");
}

#[test]
fn pane_reach_overlapping_requests_keep_warm_checkout_answers() {
    let _lock = test_lock();
    let f = server();
    let root = f.home.join("project");
    repo(&root, "main");
    for n in 0..30 {
        fs::write(root.join(format!("file-{n}.txt")), "text").unwrap();
    }
    commit(&root);
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = f.pane_at(&root);
    name_files(&f, &pane, &["base.txt".into()]);
    let file = id(&f, &pane, "base.txt");
    let params = json!({"pane_id":pane});
    let history = json!({"pane_id":pane,"file_id":file});
    let requests = [
        ("pane.work", &params, "sections"),
        ("pane.tree", &params, "entries"),
        ("pane.changes", &params, "files"),
        ("pane.commits", &params, "landed"),
        ("pane.checkouts", &params, "checkouts"),
        ("pane.file.history", &history, "commits"),
    ];
    for (method, params, key) in requests {
        let warm = complete(&f, method, params.clone());
        assert!(warm["result"][key][0].is_object(), "{method} {warm}");
    }
    let socket = &f.server.as_ref().unwrap().socket_path;
    for count in [2, 3, 6] {
        let start = &std::sync::Barrier::new(count);
        thread::scope(|scope| {
            for &(method, params, key) in &requests[..count] {
                scope.spawn(move || {
                    let message = request(method, params.clone());
                    start.wait();
                    let reply = unix_request(socket, &message);
                    assert!(
                        reply["result"][key][0].is_object(),
                        "{count} concurrent, {method} {reply}"
                    );
                });
            }
        });
    }
}

#[test]
fn scoped_git_links_recheck_external_admin_levels_for_a_local_worktree() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "project");
    let other = external(&f, "other");
    let side = f.home.canonicalize().unwrap().join("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let refs = main.join(".git/worktrees/side/refs");
    fs::create_dir_all(&refs).unwrap();
    let pane = f.pane_at(&side);
    name_files(&f, &pane, &[main.join("base.txt").display().to_string()]);
    let file = id(&f, &pane, "base.txt");
    assert!(opened(&f, &pane, &file)["result"].is_object());
    symlink(other.join(".git/HEAD"), refs.join("alias")).unwrap();
    let after = opened(&f, &pane, &file);
    assert_eq!(after["error"]["code"], "file_refused", "{after}");
    let blocked = work(&f, &pane, true);
    assert_eq!(blocked["blocked"][0]["why"], "git_elsewhere", "{blocked}");
}

fn simultaneous_marks(f: &NamedFileServer, roots: &[PathBuf]) {
    let socket = &f.server.as_ref().unwrap().socket_path;
    let panes: Vec<_> = roots
        .iter()
        .map(|root| {
            let pane = f.pane_at(root);
            f.print(&pane, "base.txt\nrows ready\n");
            pane
        })
        .collect();
    let start = &std::sync::Barrier::new(panes.len());
    thread::scope(|scope| {
        for pane in &panes {
            scope.spawn(move || {
                let read = request(
                    "pane.read",
                    json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
                );
                start.wait();
                let reply = unix_request(socket, &read);
                assert_eq!(
                    reply["result"]["read"]["files"][0]["parts"][0]["text"], "base.txt",
                    "{reply}"
                );
            });
        }
    });
}

#[test]
fn pane_reach_cold_folders_share_a_healthy_drive_without_losing_marks() {
    let _lock = test_lock();
    let f = server();
    let roots: Vec<_> = (0..6)
        .map(|n| external(&f, &format!("mount/project-{n}")))
        .collect();
    simultaneous_marks(&f, &roots);
}

#[test]
fn pane_reach_concurrent_worktrees_keep_their_own_marks() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "mount/project");
    let side = main.with_file_name("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    simultaneous_marks(&f, &[main, side]);
}

#[test]
fn pane_reach_warm_work_counts_survive_concurrent_pane_lookups() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "project");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let panes: Vec<_> = (0..6).map(|_| f.pane_at(&root)).collect();
    assert_eq!(work(&f, &panes[0], true)["total"], 1);
    let socket = &f.server.as_ref().unwrap().socket_path;
    let start = &std::sync::Barrier::new(panes.len());
    thread::scope(|scope| {
        for pane in &panes {
            scope.spawn(move || {
                let message = request("pane.work", json!({"pane_id":pane, "count_only":true}));
                start.wait();
                let reply = unix_request(socket, &message);
                assert_eq!(reply["result"]["sections"][0]["total"], 1, "{reply}");
                assert_eq!(reply["result"]["partial"], false, "{reply}");
            });
        }
    });
}
