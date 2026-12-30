use super::checkouts::{complete, move_pane, name_files};
use super::work::{agent, started};
use super::*;
use std::os::unix::fs::symlink;

fn server() -> NamedFileServer {
    NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")],
    )
}

fn external(f: &NamedFileServer, name: &str) -> PathBuf {
    let path = f.home.parent().unwrap().canonicalize().unwrap().join(name);
    repo(&path, "main");
    path
}

fn work(f: &NamedFileServer, pane: &str, count: bool) -> Value {
    complete(f, "pane.work", json!({"pane_id":pane,"count_only":count}))["result"].clone()
}

fn id(f: &NamedFileServer, pane: &str, name: &str) -> Value {
    let files = f.request("pane.files", json!({"pane_id":pane}));
    files["result"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("{name} missing from {files}"))["id"]
        .clone()
}

fn marks(f: &NamedFileServer, pane: &str) -> Value {
    f.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
    )["result"]["read"]["files"]
        .clone()
}

fn opened(f: &NamedFileServer, pane: &str, file: &Value) -> Value {
    f.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":file,"preview":2}),
    )
}

#[test]
fn pane_reach_readers_follow_the_live_folder() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "project");
    let next = external(&f, "next");
    let mut tar = Vec::new();
    super::super::open::preview_kinds::fixtures::tar_entry(&mut tar, b"note.txt", b'0', b"hello");
    tar.extend([0; 1024]);
    fs::write(root.join("bundle.tar"), tar).unwrap();
    fs::write(
        root.join("sound.mp3"),
        include_bytes!("../fixtures/id3.mp3"),
    )
    .unwrap();
    fs::write(root.join("readme.txt"), "base.txt\n").unwrap();
    commit(&root);
    fs::write(root.join("base.txt"), "changed\n").unwrap();
    let pane = f.pane_at(&root);
    let names =
        ["readme.txt", "sound.mp3", "bundle.tar"].map(|name| root.join(name).display().to_string());
    name_files(&f, &pane, &names);
    let list = work(&f, &pane, false);
    assert_eq!(list["total"], 1, "{list}");
    let checkout = list["sections"][0]["checkout"]["id"].clone();
    assert!(checkout.is_string(), "{list}");
    let mut checkout_requests = Vec::new();
    for method in [
        "pane.changes",
        "pane.tree",
        "pane.commits",
        "pane.file.search",
    ] {
        let mut params = json!({"pane_id":pane,"checkout_id":checkout});
        if method == "pane.file.search" {
            params["query"] = json!("base.txt");
        }
        let response = complete(&f, method, params.clone());
        assert_eq!(
            response["result"]["checkout"]["id"], checkout,
            "{method} {response}"
        );
        if method != "pane.commits" {
            assert!(response.to_string().contains("base.txt"), "{response}");
        }
        checkout_requests.push((method, params));
    }
    let mut reads = Vec::new();
    for (name, methods) in [
        ("readme.txt", &["stat", "chunk", "bytes", "links"][..]),
        ("sound.mp3", &["info", "ticket"]),
        ("bundle.tar", &["entries"]),
    ] {
        let file = id(&f, &pane, name);
        let open = opened(&f, &pane, &file);
        let version = &open["result"]["file"]["version"];
        assert!(version.is_string(), "{open}");
        reads.push((
            "pane.file.open".to_owned(),
            json!({"pane_id":pane,"file_id":file}),
        ));
        for &method in methods {
            let mut params = json!({"pane_id":pane,"file_id":file,"version":version});
            match method {
                "stat" => {
                    params.as_object_mut().unwrap().remove("version");
                }
                "bytes" | "chunk" => params["offset"] = json!(0),
                "links" => {
                    params["start_byte"] = json!(0);
                    params["end_byte"] = open["result"]["text"]["end_byte"].clone();
                }
                _ => {}
            }
            let call = format!("pane.file.{method}");
            let response = complete(&f, &call, params.clone());
            assert!(response["result"].is_object(), "{method} {response}");
            if method == "ticket" {
                let renew =
                    json!({"pane_id":pane,"file_id":file,"ticket":response["result"]["ticket"]});
                let renewed = f.request(&call, renew.clone());
                assert!(renewed["result"]["ticket"].is_string(), "{renewed}");
                reads.push((call.clone(), renew));
            }
            if method == "entries" || method == "links" {
                let child = &response["result"][method][0]["id"];
                assert!(child.is_string(), "{response}");
                assert!(opened(&f, &pane, child)["result"].is_object());
                reads.push((
                    "pane.file.open".to_owned(),
                    json!({"pane_id":pane,"file_id":child}),
                ));
            }
            reads.push((call, params));
        }
    }
    move_pane(&f, &pane, &next);
    assert_eq!(work(&f, &pane, true)["total"], 0);
    assert_eq!(
        f.request("pane.files", json!({"pane_id":pane}))["result"]["files"],
        json!([])
    );
    for (method, params) in reads {
        let denied = complete(&f, &method, params);
        assert_eq!(denied["error"]["code"], "file_refused", "{method} {denied}");
    }
    for (method, params) in checkout_requests {
        let denied = complete(&f, method, params);
        assert_eq!(
            denied["error"]["code"], "checkout_unknown",
            "{method} {denied}"
        );
    }
}

#[test]
fn pane_reach_cache_follows_started_panes_and_linked_checkouts() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "main");
    let side = main.with_file_name("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let next = external(&f, "next");
    let starter = f.pane();
    let reporter = agent(&f, &starter);
    let child = started(&reporter, &starter, &side);
    reporter.stop();
    let target = main.join("base.txt");
    let names = [
        target.display().to_string(),
        side.join("base.txt").display().to_string(),
    ];
    name_files(&f, &starter, &names);
    assert_eq!(
        checkouts::checkouts(&f, &starter)["checkouts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let file = id(&f, &starter, "base.txt");
    assert!(opened(&f, &starter, &file)["result"].is_object());
    let other = f.pane();
    f.print(&other, &format!("{}\nrows ready\n", target.display()));
    assert_eq!(marks(&f, &other), json!([]));
    move_pane(&f, &child, &next);
    assert_eq!(marks(&f, &starter), json!([]));
    assert_eq!(opened(&f, &starter, &file)["error"]["code"], "file_refused");
    move_pane(&f, &child, &main);
    assert_eq!(marks(&f, &starter).as_array().unwrap().len(), 2);
    fs::write(
        main.join(".git/worktrees/side/gitdir"),
        format!("{}\n", next.join(".git").display()),
    )
    .unwrap();
    assert_eq!(marks(&f, &starter).as_array().unwrap().len(), 1);
    assert_blocked(&f, &side, "git_elsewhere");
}

fn assert_blocked(f: &NamedFileServer, root: &Path, why: &str) {
    let pane = f.pane_at(root);
    let path = root.canonicalize().unwrap();
    let home = f.home.canonicalize().unwrap();
    let display = path
        .strip_prefix(home)
        .map(|p| {
            if p.as_os_str().is_empty() {
                PathBuf::from("~")
            } else {
                Path::new("~").join(p)
            }
        })
        .unwrap_or(path.clone());
    for count in [false, true] {
        let result = work(f, &pane, count);
        assert!(result.get("folder").is_none(), "{result}");
        assert_eq!(
            result["blocked"],
            json!([{"own":true,"name":path.file_name().unwrap().to_str().unwrap(),"path":display,"why":why}]),
            "{result}"
        );
        assert_eq!(result["reason"], "no_checkout", "{result}");
    }
}

#[test]
fn pane_reach_checks_git_pointers_and_submodules() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "project");
    let elsewhere = external(&f, "unrelated");
    let module = main.join("module");
    git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            elsewhere.to_str().unwrap(),
            "module",
        ],
    );
    let sub = f.pane_at(&module);
    name_files(
        &f,
        &sub,
        &[
            "base.txt".into(),
            main.join("base.txt").display().to_string(),
        ],
    );
    assert_eq!(listed(&f, &sub)["checkout"]["name"], "module");
    git(
        &module,
        &["config", "core.worktree", elsewhere.to_str().unwrap()],
    );
    assert_blocked(&f, &module, "git_elsewhere");
    let gitfile = main.with_file_name("gitfile");
    fs::create_dir(&gitfile).unwrap();
    fs::write(
        gitfile.join(".git"),
        format!("gitdir: {}\n", elsewhere.join(".git").display()),
    )
    .unwrap();
    assert_blocked(&f, &gitfile, "git_elsewhere");
    for record in ["commondir", "objects/info/alternates"] {
        let path = main.join(".git").join(record);
        let data = if record == "commondir" {
            elsewhere.join(".git")
        } else {
            elsewhere.join(".git/objects")
        };
        fs::write(&path, format!("{}\n", data.display())).unwrap();
        assert_blocked(&f, &main, "git_elsewhere");
        fs::remove_file(path).unwrap();
    }
    git(
        &main,
        &["config", "core.worktree", elsewhere.to_str().unwrap()],
    );
    assert_blocked(&f, &main, "git_elsewhere");
}

#[test]
fn pane_reach_blocks_wide_private_and_unreadable_projects() {
    let _lock = test_lock();
    let f = server();
    repo(&f.home, "main");
    let alias = f.home.with_file_name("alias");
    symlink(&f.home, &alias).unwrap();
    assert_blocked(&f, &alias, "too_wide");
    let hidden = f
        .home
        .parent()
        .unwrap()
        .join("copy/Library/Application Support/Signal");
    repo(&hidden, "main");
    assert_blocked(&f, &hidden, "private");
    let unreadable = external(&f, "unreadable");
    let marker = unreadable.join(".git");
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o000)).unwrap();
    // Privileged test processes may still be able to traverse the directory.
    if marker.join("HEAD").metadata().is_ok() {
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let own = f.pane_at(&unreadable);
    let result = work(&f, &own, true);
    fs::set_permissions(marker, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result["blocked"][0]["why"], "unreadable", "{result}");
}

#[test]
fn pane_reach_blocked_family_is_bounded_and_own_first() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "current");
    let own = f.pane_at(&root);
    let reporter = agent(&f, &own);
    let same = started(&reporter, &own, &root);
    let mut children = Vec::new();
    for n in 0..9 {
        let project = external(&f, &format!("closed-{n}"));
        children.push(started(&reporter, &own, &project));
    }
    reporter.stop();
    f.reload("extra_secrets = ['current', 'closed-*']");
    for count in [true, false] {
        let result = work(&f, &own, count);
        let rows = result["blocked"]
            .as_array()
            .unwrap_or_else(|| panic!("{result}"));
        assert_eq!(rows.len(), 8, "{result}");
        assert_eq!(
            rows[0],
            json!({"name":"current","path":root,"why":"private","own":true,"panes":[{"id":same,"label":null}]})
        );
        for row in &rows[1..] {
            assert!(row.get("own").is_none());
            assert_eq!(row["why"], "private");
            assert!(children.iter().any(|id| row["panes"][0]["id"] == *id));
        }
    }
}

#[test]
fn pane_reach_rejudges_a_held_links_window_after_a_move() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let probe = base.join("probe");
    fs::create_dir_all(&probe).unwrap();
    fs::write(probe.join("hold"), "").unwrap();
    let f = NamedFileServer::start_with(
        base,
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_FILE_LINKS_PROBE", probe.to_str().unwrap()),
        ],
    );
    let root = external(&f, "project");
    let pane = f.pane_at(&root);
    fs::write(root.join("readme.txt"), "base.txt\n").unwrap();
    name_files(&f, &pane, &["readme.txt".to_owned()]);
    let file = id(&f, &pane, "readme.txt");
    let source = opened(&f, &pane, &file);
    let params = json!({"pane_id":pane,"file_id":file,"version":source["result"]["file"]["version"],"start_byte":0,"end_byte":9});
    let first = f.request("pane.file.links", params.clone());
    assert_eq!(first["result"]["retry_ms"], 500, "{first}");
    assert!(probe.join("started").exists());
    move_pane(&f, &pane, &f.home);
    fs::remove_file(probe.join("hold")).unwrap();
    let retry = until(|| {
        let response = f.request("pane.file.links", params.clone());
        response["result"]["retry_ms"].is_null().then_some(response)
    });
    assert_eq!(retry["error"]["code"], "file_refused", "{retry}");
}

#[test]
fn pane_reach_preserves_links_into_a_project_and_rejects_escaping_links() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "repo");
    let other = external(&f, "outside");
    let alias = f.home.join("alias");
    symlink(&root, &alias).unwrap();
    let pane = f.pane_at(&alias);
    let spellings = [
        "~/alias/base.txt".to_owned(),
        root.join("base.txt").display().to_string(),
    ];
    name_files(&f, &pane, &spellings);
    let file = id(&f, &pane, "base.txt");
    assert!(opened(&f, &pane, &file)["result"].is_object());
    fs::rename(root.join("base.txt"), root.join("saved")).unwrap();
    symlink(other.join("base.txt"), root.join("base.txt")).unwrap();
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
    let spectator = f.pane();
    f.print(
        &spectator,
        &format!("{}\nrows ready\n", spellings.join("\n")),
    );
    assert_eq!(marks(&f, &spectator), json!([]));
}

#[test]
fn pane_reach_checks_a_submodule_in_a_linked_checkout() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "main");
    let source = external(&f, "library");
    let side = main.with_file_name("linked");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    git(
        &side,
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
    let module = side.join("module");
    let pane = f.pane_at(&module);
    name_files(
        &f,
        &pane,
        &[
            "base.txt".into(),
            main.join("base.txt").display().to_string(),
            side.join("base.txt").display().to_string(),
        ],
    );
    assert_eq!(listed(&f, &pane)["checkout"]["name"], "module");
    git(
        &module,
        &["config", "core.worktree", source.to_str().unwrap()],
    );
    assert_blocked(&f, &module, "git_elsewhere");
}

#[test]
fn pane_reach_checks_the_external_sibling_of_a_listed_checkout() {
    let _lock = test_lock();
    let f = server();
    let main = f.home.join("main");
    repo(&main, "main");
    let side = f
        .home
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join("side");
    let pane = f.pane_at(&main);
    assert_eq!(work(&f, &pane, true)["total"], 0);
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    name_files(&f, &pane, &[side.join("base.txt").display().to_string()]);
    let file = id(&f, &pane, "base.txt");
    assert!(opened(&f, &pane, &file)["result"].is_object());
    let admin = main.join(".git/worktrees/side");
    let old = fs::read(admin.join("commondir")).unwrap();
    fs::write(admin.join("commondir"), ".\n").unwrap();
    assert_eq!(marks(&f, &pane), json!([]));
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
    fs::write(admin.join("commondir"), old).unwrap();
    assert_eq!(marks(&f, &pane).as_array().unwrap().len(), 1);
    let forward = fs::read(side.join(".git")).unwrap();
    fs::write(
        side.join(".git"),
        format!("gitdir: {}\n", main.join(".git").display()),
    )
    .unwrap();
    assert_eq!(marks(&f, &pane), json!([]));
    fs::write(side.join(".git"), forward).unwrap();
    assert_eq!(marks(&f, &pane).as_array().unwrap().len(), 1);
    let moved = side.with_file_name("moved");
    fs::rename(&side, &moved).unwrap();
    assert_blocked(&f, &moved, "git_elsewhere");
}

#[test]
fn pane_reach_follows_a_worktree_move_across_the_area_boundary() {
    let _lock = test_lock();
    let f = server();
    let main = f.home.join("project");
    repo(&main, "main");
    let side = f.home.join("sibling");
    git(
        &main,
        &["worktree", "add", "-qb", "branch", side.to_str().unwrap()],
    );
    let pane = f.pane_at(&main);
    let external = f
        .home
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join("away");
    f.print(
        &pane,
        &format!("{}\nrows ready\n", external.join("base.txt").display()),
    );
    assert_eq!(marks(&f, &pane), json!([]));
    git(
        &main,
        &[
            "worktree",
            "move",
            side.to_str().unwrap(),
            external.to_str().unwrap(),
        ],
    );
    let found = marks(&f, &pane);
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    git(
        &main,
        &[
            "worktree",
            "move",
            external.to_str().unwrap(),
            side.to_str().unwrap(),
        ],
    );
    repo(&external, "main");
    assert_eq!(marks(&f, &pane), json!([]));
    assert_eq!(
        opened(&f, &pane, &found[0]["id"])["error"]["code"],
        "file_refused"
    );
}

#[test]
fn pane_reach_bare_storage_never_grants_its_parent_or_its_contents() {
    let _lock = test_lock();
    let f = server();
    let source = f.home.join("source");
    repo(&source, "main");
    for admin in [".git", "store.git"] {
        let home = f
            .home
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join(format!("data-{admin}"));
        fs::create_dir(&home).unwrap();
        let bare = home.join(admin);
        git(&source, &["clone", "--bare", ".", bare.to_str().unwrap()]);
        let first = home.join("first");
        let second = home.join("second");
        git(
            &bare,
            &["worktree", "add", "-qb", "one", first.to_str().unwrap()],
        );
        git(
            &bare,
            &["worktree", "add", "-qb", "two", second.to_str().unwrap()],
        );
        fs::write(home.join("private-note.txt"), "unrelated").unwrap();
        fs::write(bare.join("record.txt"), "internal").unwrap();
        fs::write(first.join("base.txt"), "edited\n").unwrap();
        let pane = f.pane_at(&first);
        let paths = [
            home.join("private-note.txt"),
            bare.join("record.txt"),
            first.join("base.txt"),
            second.join("base.txt"),
        ];
        f.print(
            &pane,
            &format!(
                "{}\nrows ready\n",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        );
        let found = marks(&f, &pane);
        assert_eq!(found.as_array().unwrap().len(), 2, "{found}");
        assert!(!found.to_string().contains("private-note"), "{found}");
        assert!(!found.to_string().contains("record.txt"), "{found}");
        assert_eq!(listed(&f, &pane)["total"], 1);
        assert_eq!(work(&f, &pane, true)["total"], 1);
        assert_eq!(
            checkouts::checkouts(&f, &pane)["checkouts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}

#[test]
fn pane_reach_starter_loses_search_and_commit_ids_when_a_descendant_closes() {
    let _lock = test_lock();
    let f = server();
    let project = external(&f, "project");
    fs::write(project.join("base.txt"), "edited\n").unwrap();
    let pane = f.pane();
    let by = agent(&f, &pane);
    let middle = started(&by, &pane, &f.home);
    by.stop();
    let by = agent(&f, &middle);
    let holder = started(&by, &middle, &project);
    by.stop();
    let answer = work(&f, &pane, false);
    let section = &answer["sections"][0];
    assert_eq!(section["panes"][0]["id"], holder, "{answer}");
    let changed = &section["files"][0]["id"];
    let checkout = &section["checkout"]["id"];
    let params = json!({"pane_id":pane,"checkout_id":checkout});
    let commits = complete(&f, "pane.commits", params.clone());
    let commit = &commits["result"]["landed"][0]["id"];
    assert!(commit.is_string(), "{commits}");
    let card = json!({"pane_id":pane,"id":commit});
    assert_eq!(
        complete(&f, "pane.commit.card", card.clone())["result"]["landed"],
        true
    );
    let find = json!({"pane_id":pane,"query":"base"});
    let search = complete(&f, "pane.work.search", find.clone());
    let found = &search["result"]["groups"][0]["files"][0]["id"];
    assert!(found.is_string(), "{search}");
    assert!(opened(&f, &pane, found)["result"].is_object());
    assert!(open(&f, &pane, changed)["result"]["patch"].is_string());
    assert_eq!(
        complete(&f, "pane.tree", params.clone())["result"]["total"],
        1
    );
    work::close(&f, &holder);
    assert_eq!(work(&f, &pane, true)["reason"], "no_checkout");
    let gone = complete(&f, "pane.work.search", find);
    assert_eq!(gone["result"]["groups"], json!([]), "{gone}");
    assert_eq!(opened(&f, &pane, found)["error"]["code"], "file_refused");
    assert_eq!(open(&f, &pane, changed)["error"]["code"], "change_unknown");
    assert_eq!(
        complete(&f, "pane.tree", params)["error"]["code"],
        "checkout_unknown"
    );
    assert_eq!(
        complete(&f, "pane.commit.card", card)["error"]["code"],
        "commit_unknown"
    );
}

#[test]
fn pane_reach_flat_parent_does_not_keep_nested_checkout_ids() {
    let _lock = test_lock();
    let f = server();
    let project = external(&f, "project");
    let parent = project.parent().unwrap().join("notes");
    fs::create_dir(&parent).unwrap();
    let nested = parent.join("repo");
    fs::rename(&project, &nested).unwrap();
    fs::write(parent.join("plain.txt"), "notes").unwrap();
    fs::write(nested.join("base.txt"), "edited").unwrap();
    let pane = f.pane_at(&nested);
    name_files(&f, &pane, &[nested.join("base.txt").display().to_string()]);
    let file = id(&f, &pane, "base.txt");
    let before = work(&f, &pane, false);
    let checkout = &before["sections"][0]["checkout"]["id"];
    let changed = &before["sections"][0]["files"][0]["id"];
    assert!(opened(&f, &pane, changed)["result"].is_object(), "{before}");
    move_pane(&f, &pane, &parent);
    let tree = complete(&f, "pane.tree", json!({"pane_id":pane}));
    assert_eq!(tree["result"]["kind"], "flat", "{tree}");
    assert_eq!(tree["result"]["total"], 1, "{tree}");
    let plain = &tree["result"]["files"][0]["id"];
    assert_eq!(
        opened(&f, &pane, plain)["result"]["text"]["content"],
        "notes"
    );
    for old in [&file, changed] {
        assert_eq!(opened(&f, &pane, old)["error"]["code"], "file_refused");
    }
    assert_eq!(
        complete(
            &f,
            "pane.tree",
            json!({"pane_id":pane,"checkout_id":checkout})
        )["error"]["code"],
        "checkout_unknown"
    );
    assert_eq!(checkouts::checkouts(&f, &pane)["checkouts"], json!([]));
    assert_eq!(
        f.request("pane.files", json!({"pane_id":pane}))["result"]["files"],
        json!([])
    );
    let after = work(&f, &pane, true);
    assert_eq!(after["reason"], "no_checkout", "{after}");
    assert_eq!(after["folder"]["path"], json!(parent));
    assert!(after.get("blocked").is_none());
    assert_eq!(after["named"], false, "{after}");
    // A live descendant grants independent checkout access inside a flat
    // folder. Closing or blocking only that checkout leaves the folder.
    let by = agent(&f, &pane);
    let child = started(&by, &pane, &nested);
    by.stop();
    assert!(opened(&f, &pane, &file)["result"].is_object());
    assert_eq!(work(&f, &pane, true)["total"], 1);
    f.reload("extra_secrets = ['repo']");
    let mixed = work(&f, &pane, true);
    assert_eq!(mixed["blocked"][0]["panes"][0]["id"], child, "{mixed}");
    assert_eq!(mixed["folder"]["path"], json!(parent), "{mixed}");
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
    work::close(&f, &child);
    f.reload("extra_roots = []");
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
}

#[test]
fn pane_reach_flat_marks_stop_at_repository_boundaries_in_both_directions() {
    let _lock = test_lock();
    let f = server();
    let top = f.home.parent().unwrap().canonicalize().unwrap().join("top");
    let plain = top.join("notes");
    let sub = plain.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("guide.md"), "hello").unwrap();
    let pane = f.pane_at(&plain);
    name_files(&f, &pane, &["sub/guide.md".to_string()]);
    let file = id(&f, &pane, "guide.md");
    assert_eq!(
        opened(&f, &pane, &file)["result"]["text"]["content"],
        "hello"
    );
    let flat = complete(&f, "pane.tree", json!({"pane_id":pane}));
    let flat_id = &flat["result"]["files"][0]["id"];
    repo(&sub, "main");
    assert_eq!(marks(&f, &pane), json!([]));
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
    assert_eq!(opened(&f, &pane, flat_id)["error"]["code"], "file_refused");
    let again = complete(&f, "pane.tree", json!({"pane_id":pane}));
    assert_eq!(again["result"]["files"], json!([]), "{again}");
    fs::rename(sub.join(".git"), top.join("saved")).unwrap();
    assert_eq!(marks(&f, &pane).as_array().unwrap().len(), 1);
    let other = external(&f, "unrelated");
    fs::write(
        top.join(".git"),
        format!("gitdir: {}\n", other.join(".git").display()),
    )
    .unwrap();
    for count in [true, false] {
        let blocked = work(&f, &pane, count);
        assert_eq!(blocked["blocked"][0]["why"], "git_elsewhere", "{blocked}");
        assert!(blocked.get("folder").is_none(), "{blocked}");
    }
    let denied = complete(&f, "pane.tree", json!({"pane_id":pane}));
    assert_eq!(denied["result"]["reason"], "no_checkout", "{denied}");
    assert!(denied["result"].get("kind").is_none());
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
}

#[test]
fn pane_authority_uses_the_kernel_folder_despite_terminal_reports() {
    let _lock = test_lock();
    let f = server();
    let first = external(&f, "first");
    let other = external(&f, "second");
    let pane = f.pane_at(&first);
    let file = first.join("base.txt");
    name_files(&f, &pane, &[file.display().to_string()]);
    let old = id(&f, &pane, "base.txt");
    let show = |path: &Path, tag: &str| {
        let message = format!(
            "\x1b]7;file://{}\x07\n{}\n{tag}\n",
            path.display(),
            other.join("base.txt").display()
        );
        fs::write(f.home.join("report"), message).unwrap();
        f.request(
            "pane.send_text",
            json!({"pane_id":pane,"text":"clear; cat \"$HOME/report\""}),
        );
        f.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
        let seen=f.request("pane.wait_for_output",json!({"pane_id":pane,"source":"recent","lines":24,"match":{"type":"substring","value":tag},"timeout_ms":4000}));
        assert_eq!(seen["result"]["type"], "output_matched", "{seen}");
    };
    show(&other, "other-reported");
    let first_work = work(&f, &pane, true);
    assert_eq!(
        first_work["sections"][0]["checkout"]["name"], "first",
        "{first_work}"
    );
    assert_eq!(marks(&f, &pane), json!([]));
    show(&first, "current-reported");
    move_pane(&f, &pane, &other);
    assert_eq!(opened(&f, &pane, &old)["error"]["code"], "file_refused");
    assert_eq!(
        work(&f, &pane, true)["sections"][0]["checkout"]["name"],
        "second"
    );
    let flat = first.with_file_name("notes");
    fs::create_dir(&flat).unwrap();
    show(&flat, "flat-reported");
    assert!(work(&f, &pane, true).get("folder").is_none());
}

#[test]
fn pane_authority_keeps_configured_files_and_independent_inner_roots() {
    let _lock = test_lock();
    let f = server();
    let bad = f.home.join("broken");
    fs::create_dir(&bad).unwrap();
    fs::write(bad.join(".git"), "gitdir: ../missing").unwrap();
    fs::write(bad.join("note.txt"), "kept").unwrap();
    let pane = f.pane_at(&bad);
    name_files(&f, &pane, &["note.txt".into()]);
    assert_eq!(work(&f, &pane, true)["blocked"][0]["why"], "git_elsewhere");
    let outer = external(&f, "outer");
    let inner = outer.join("blocked");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join(".git"), "gitdir: ../missing").unwrap();
    fs::write(inner.join("note.txt"), "blocked").unwrap();
    let sub = inner.join("project");
    repo(&sub, "main");
    let parent = f.pane_at(&outer);
    let by = agent(&f, &parent);
    started(&by, &parent, &inner);
    started(&by, &parent, &sub);
    by.stop();
    name_files(&f, &parent, &[sub.join("base.txt").display().to_string()]);
    f.print(
        &parent,
        &format!("{}\nrows ready\n", inner.join("note.txt").display()),
    );
    assert!(!marks(&f, &parent).to_string().contains("note.txt"));
}

#[test]
fn pane_authority_locks_browser_store_folders() {
    let _lock = test_lock();
    let f = server();
    for name in [
        "copy/Library/Safari",
        "copy/Library/Application Support/Google/Chrome",
        "copy/Library/Application Support/Signal",
    ] {
        let folder = f.home.join(name);
        fs::create_dir_all(&folder).unwrap();
        let pane = f.pane_at(&folder);
        assert_eq!(
            work(&f, &pane, true)["folder"]["closed"],
            "private",
            "{name}"
        );
    }
}

#[test]
fn pane_authority_case_folded_git_folder_does_not_grant_its_project() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "mixed");
    fs::rename(root.join(".git"), root.join(".GiT")).unwrap();
    if !root.join(".git").is_dir() {
        return;
    }
    let own = f.pane_at(&root);
    let project = work(&f, &own, true);
    assert_eq!(
        project["sections"][0]["checkout"]["name"], "mixed",
        "{project}"
    );
    let pane = f.pane_at(&root.join(".GiT/objects"));
    let answer = work(&f, &pane, true);
    assert!(answer.get("blocked").is_none(), "{answer}");
    f.print(
        &pane,
        &format!("{}\nrows ready\n", root.join("base.txt").display()),
    );
    assert_eq!(marks(&f, &pane), json!([]));
}

#[test]
fn pane_authority_resolves_storage_aliases_before_checking_the_home_root() {
    let _lock = test_lock();
    let f = server();
    let home = f.home.canonicalize().unwrap();
    let alias = Path::new("/System/Volumes/Data").join(home.strip_prefix("/").unwrap());
    if !alias.is_dir() {
        return;
    }
    repo(&home, "main");
    let side = home.with_file_name("linked");
    git(
        &home,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    fs::write(
        side.join(".git"),
        format!(
            "gitdir: {}\n",
            alias.join(".git/worktrees/linked").display()
        ),
    )
    .unwrap();
    let pane = f.pane_at(&side);
    let result = work(&f, &pane, true);
    assert_eq!(result["blocked"][0]["why"], "too_wide", "{result}");
}
#[test]
fn pane_authority_uses_git_for_bare_and_included_layout_settings() {
    let _lock = test_lock();
    let f = server();
    for (i, config) in [
        "[core] bare = true\n",
        "[include]\npath = layout\n",
        "[includeIf \"gitdir:**/worktrees/*\"]\npath = layout\n",
    ]
    .iter()
    .enumerate()
    {
        let source = external(&f, &format!("src{i}"));
        let outer = source.with_file_name(format!("parent{i}"));
        fs::create_dir(&outer).unwrap();
        let storage = outer.join(".git");
        git(
            &source,
            &["clone", "--bare", ".", storage.to_str().unwrap()],
        );
        let active = outer.join("active");
        git(
            &storage,
            &["worktree", "add", "-qb", "topic", active.to_str().unwrap()],
        );
        fs::write(storage.join("layout"), "[core]\n bare = true\n").unwrap();
        fs::write(storage.join("config"), config).unwrap();
        assert_eq!(
            git(&active, &["config", "--includes", "--get", "core.bare"]).trim(),
            "true"
        );
        fs::write(outer.join("sibling.txt"), "sibling").unwrap();
        let pane = f.pane_at(&active);
        f.print(&pane, "../sibling.txt\nbase.txt\nrows ready\n");
        let found = marks(&f, &pane);
        assert_eq!(found.as_array().unwrap().len(), 1, "{i} {found}");
        assert_eq!(found[0]["parts"][0]["text"], "base.txt");
    }
}

#[test]
fn pane_authority_rechecks_included_worktree_settings() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "work");
    let other = external(&f, "other");
    let include = other.join("layout");
    fs::write(&include, format!("[core] worktree = {}\n", root.display())).unwrap();
    git(
        &root,
        &["config", "include.path", include.to_str().unwrap()],
    );
    let pane = f.pane_at(&root);
    name_files(&f, &pane, &["base.txt".to_owned()]);
    let file = id(&f, &pane, "base.txt");
    assert!(opened(&f, &pane, &file)["result"].is_object());
    fs::write(&include, format!("[core] worktree = {}\n", other.display())).unwrap();
    assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
    assert_blocked(&f, &root, "git_elsewhere");
    fs::remove_file(&include).unwrap();
    git(&root, &["config", "extensions.worktreeConfig", "true"]);
    fs::write(
        root.join(".git/config.worktree"),
        format!("[core] worktree = {}\n", other.display()),
    )
    .unwrap();
    assert_blocked(&f, &root, "git_elsewhere");
}

#[test]
fn pane_authority_disables_external_git_filters_including_includes() {
    let _lock = test_lock();
    let f = server();
    let root = external(&f, "filtered");
    let config = root.with_file_name("drivers");
    let witness = root.join(".git/converted");
    fs::write(root.join(".gitattributes"), "*.txt filter=copy.test\n").unwrap();
    // A change of the same size makes Git compare contents. With another
    // size its own status need not start a filter at all.
    fs::write(root.join("base.txt"), "replaced\n").unwrap();
    fs::write(
        &config,
        "[filter \"copy.test\"]\n clean = echo used >> .git/converted && cat\n smudge = echo used >> .git/converted && cat\n required = true\n",
    )
    .unwrap();
    git(&root, &["config", "include.path", config.to_str().unwrap()]);
    git(&root, &["cat-file", "--filters", "HEAD:base.txt"]);
    assert!(witness.exists());
    fs::remove_file(&witness).unwrap();
    git(&root, &["status", "--porcelain"]);
    assert!(witness.exists());
    fs::remove_file(&witness).unwrap();
    let pane = f.pane_at(&root);
    let report = listed(&f, &pane);
    let row = file(&report, "base.txt");
    assert!(row["hash"].is_string(), "{report}");
    assert!(open(&f, &pane, &row["id"])["result"]["patch"].is_string());
    assert!(!witness.exists(), "filter ran during the lane read");
    fs::write(&config,"[filter \"copy.test\"]\n process = echo used >> .git/converted && false\n required = true\n").unwrap();
    fs::write(root.join("base.txt"), "modified\n").unwrap();
    let _ = git_command(&root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(witness.exists());
    fs::remove_file(&witness).unwrap();
    let changed = work(&f, &pane, false);
    assert!(
        changed["total"].as_u64().is_some_and(|n| n > 0),
        "{changed}"
    );
    assert!(!witness.exists());
}

#[test]
fn pane_authority_reserves_capacity_while_external_projects_wait() {
    let _lock = test_lock();
    let probe = checkouts::stand_in(&[
        ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
    ]);
    let f = &probe.fixture;
    let local = f.home.join("project");
    repo(&local, "main");
    let here = f.pane_at(&local);
    let mut held = Vec::new();
    for n in 0..4 {
        let root = external(f, &format!("mount-{}/external-{n}", n / 3));
        let pane = f.pane_at(&root);
        let lock = root.join(".git/stall");
        fs::write(&lock, "").unwrap();
        held.push((pane, lock));
    }
    let count = |pane: &str| f.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    let mut reports: Vec<_> = held.iter().map(|(pane, _)| count(pane)).collect();
    let retry = count(&held[0].0);
    let calls = checkouts::lane_calls(&probe);
    let busy = calls
        .iter()
        .filter(|line| line.contains("/external-"))
        .count();
    for n in 0..4 {
        let root = external(f, &format!("extra-{n}/external-other"));
        let lock = root.join(".git/stall");
        fs::write(&lock, "").unwrap();
        let id = f.pane_at(&root);
        reports.push(count(&id));
        held.push((id, lock));
    }
    let all = checkouts::lane_calls(&probe)
        .into_iter()
        .filter(|line| line.contains("/external-"))
        .count();
    let ready = if busy == 3 {
        Some((
            work(f, &here, true),
            complete(f, "pane.tree", json!({"pane_id":here})),
        ))
    } else {
        None
    };
    for (_, lock) in &held {
        fs::remove_file(lock).unwrap();
    }
    assert_eq!(busy, 3, "unexpected number of blocked reads");
    assert_eq!(all, 6, "external workers must leave room for home");
    for report in reports.iter().chain([&retry]) {
        assert_eq!(report["result"]["partial"], true, "{report}");
        assert_eq!(report["result"]["retry_ms"], 500, "{report}");
    }
    let (answer, tree) = ready.unwrap();
    assert_eq!(
        answer["sections"][0]["checkout"]["name"], "project",
        "{answer}"
    );
    assert_eq!(tree["result"]["total"], 1, "{tree}");
}

#[test]
fn pane_reach_keeps_a_copied_worktree_in_the_server_area() {
    let _lock = test_lock();
    let f = server();
    let main = f.home.join("project");
    repo(&main, "main");
    let side = f.home.join("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let copy = f.home.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(side.join(".git"), copy.join(".git")).unwrap();
    fs::write(copy.join("base.txt"), "changed\n").unwrap();
    let pane = f.pane_at(&copy);
    name_files(&f, &pane, &["base.txt".into()]);
    let file = id(&f, &pane, "base.txt");
    assert_eq!(
        opened(&f, &pane, &file)["result"]["text"]["content"],
        "changed\n"
    );
    for count in [true, false] {
        let result = work(&f, &pane, count);
        assert_eq!(
            result["sections"][0]["checkout"]["name"], "copy",
            "{result}"
        );
        assert!(result.get("blocked").is_none(), "{result}");
    }
}

#[test]
fn pane_reach_keeps_changes_in_a_worktree_linked_to_home() {
    let _lock = test_lock();
    let f = server();
    repo(&f.home, "main");
    let side = f.home.join("side");
    git(
        &f.home,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    fs::write(side.join("base.txt"), "changed\n").unwrap();
    let pane = f.pane_at(&side);
    let result = work(&f, &pane, false);
    assert_eq!(
        result["sections"][0]["files"][0]["path"], "base.txt",
        "{result}"
    );
    assert!(result.get("blocked").is_none(), "{result}");
    assert_blocked(&f, &f.home, "too_wide");
}

#[test]
fn pane_reach_shares_warm_lists_between_panes_with_equal_grants() {
    let _lock = test_lock();
    let log = checkouts::stand_in(&[
        ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
    ]);
    let f = &log.fixture;
    let root = external(f, "project");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let first = f.pane_at(&root);
    let second = f.pane_at(&root);
    let closed = root.with_file_name("unavailable");
    fs::create_dir(&closed).unwrap();
    fs::write(closed.join(".git"), "gitdir: missing").unwrap();
    let by = agent(f, &first);
    let child = started(&by, &first, &closed);
    by.stop();
    let runs = || {
        checkouts::lane_calls(&log)
            .into_iter()
            .filter(|call| call.contains(" status ") || call.contains(" diff "))
            .count()
    };
    let list = work(f, &first, false);
    assert_eq!(list["blocked"][0]["panes"][0]["id"], child, "{list}");
    let warm = runs();
    assert!(warm > 0);
    for pane in [&second, &first, &second] {
        let answer = f.request("pane.work", json!({"pane_id":pane}));
        let list = &answer["result"];
        assert_eq!(list["partial"], false, "{answer}");
        assert_eq!(
            list["sections"][0]["files"][0]["path"], "base.txt",
            "{answer}"
        );
        assert_eq!(list.get("blocked").is_some(), pane == &first, "{answer}");
    }
    assert_eq!(runs(), warm);
}

#[test]
fn pane_reach_a_stalled_started_project_leaves_local_files_available() {
    let _lock = test_lock();
    let log = checkouts::stand_in(&[
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
        ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
    ]);
    let f = &log.fixture;
    let here = f.home.join("local");
    repo(&here, "main");
    let pane = f.pane_at(&here);
    let other = f.pane_at(&here);
    name_files(f, &pane, &["base.txt".into()]);
    let file = id(f, &pane, "base.txt");
    assert_eq!(work(f, &pane, true)["total"], 0);
    let away = external(f, "remote");
    let by = agent(f, &pane);
    let child = started(&by, &pane, &away);
    let reported = external(f, "reported");
    f.print(
        &child,
        &format!("\x1b]7;file://{}\x07\nrows ready\n", reported.display()),
    );
    started(&by, &pane, &away);
    by.stop();
    let stall = away.join(".git/stall");
    fs::write(&stall, "").unwrap();
    let poll = |id: &str| f.request("pane.work", json!({"pane_id":id,"count_only":true}));
    let results: Vec<_> = (0..10).map(|_| poll(&pane)).collect();
    let calls = checkouts::lane_calls(&log)
        .into_iter()
        .filter(|call| call.contains("/remote") && call.contains(" config "))
        .count();
    let nearby = poll(&other);
    let (tx, rx) = std::sync::mpsc::channel();
    let socket = f.server.as_ref().unwrap().socket_path.clone();
    let requests = [
        request(
            "pane.read",
            json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
        ),
        request("pane.files", json!({"pane_id":pane})),
        request("pane.file.stat", json!({"pane_id":pane,"file_id":file})),
        request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":file,"preview":2}),
        ),
    ];
    let reader = thread::spawn(move || {
        let _ = tx.send(requests.map(|text| unix_request(&socket, &text)));
    });
    let answers = rx.recv_timeout(Duration::from_secs(5));
    fs::remove_file(stall).unwrap();
    reader.join().unwrap();
    assert_eq!(calls, 1);
    let [read, files, stat, open] = answers.expect("home files waited for the stalled checkout");
    assert_eq!(read["result"]["read"]["files"][0]["id"], file, "{read}");
    assert_eq!(files["result"]["files"][0]["id"], file, "{files}");
    assert!(stat["result"].is_object(), "{stat}");
    assert!(open["result"]["text"]["content"].is_string(), "{open}");
    assert_eq!(nearby["result"]["total"], 0, "{nearby}");
    for reply in results {
        assert_eq!(reply["result"]["partial"], true, "{reply}");
        assert_eq!(
            reply["result"]["sections"][0]["checkout"]["name"], "local",
            "{reply}"
        );
    }
    let restored = work(f, &pane, true);
    let rows = restored["sections"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{restored}");
    assert_eq!(rows[1]["checkout"]["name"], "remote", "{restored}");
    assert_eq!(rows[1]["panes"].as_array().unwrap().len(), 2, "{restored}");
}

#[cfg(debug_assertions)]
#[test]
fn pane_reach_confirms_one_project_once_for_all_started_worktrees() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let trace = base.join("checks");
    let f = NamedFileServer::start_with(
        base.clone(),
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_REACH_CHECKS", trace.to_str().unwrap()),
        ],
    );
    let main = f.home.join("project");
    repo(&main, "main");
    let pane = f.pane_at(&main);
    let by = agent(&f, &pane);
    for number in 0..10 {
        let name = format!("side-{number}");
        let side = f.home.join(&name);
        git(
            &main,
            &["worktree", "add", "-qb", &name, side.to_str().unwrap()],
        );
        if number < 6 {
            let folder = if number % 2 == 0 {
                side.join("src")
            } else {
                side
            };
            fs::create_dir_all(&folder).unwrap();
            started(&by, &pane, &folder);
        } else if number == 9 {
            fs::remove_dir_all(side).unwrap();
        }
    }
    by.stop();
    name_files(&f, &pane, &["base.txt".into()]);
    fs::write(&trace, "").unwrap();
    assert_eq!(marks(&f, &pane).as_array().unwrap().len(), 1);
    let counts: Vec<usize> = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert!(matches!(counts.as_slice(), [10..=99]), "{counts:?}");
}

#[test]
fn pane_reach_shared_project_preserves_the_active_worktree() {
    let _lock = test_lock();
    let f = server();
    let main = external(&f, "project");
    let side = main.with_file_name("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    fs::write(side.join("base.txt"), "changed\n").unwrap();
    let first = f.pane_at(&main);
    let second = f.pane_at(&side);
    assert_eq!(work(&f, &first, true)["total"], 0);
    let list = work(&f, &second, false);
    assert_eq!(list["sections"][0]["checkout"]["name"], "side", "{list}");
    assert_eq!(
        list["sections"][0]["files"][0]["path"], "base.txt",
        "{list}"
    );
    assert_eq!(work(&f, &first, true)["total"], 0);
}

#[path = "reach/lists.rs"]
mod lists;

#[test]
fn pane_reach_a_stalled_drive_leaves_another_drives_files_available() {
    let _lock = test_lock();
    let log = checkouts::stand_in(&[
        ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
    ]);
    let f = &log.fixture;
    let root = external(f, "ready/project");
    let pane = f.pane_at(&root);
    let mut held = Vec::new();
    for n in 0..3 {
        let root = external(f, &format!("sleeping/project-{n}"));
        let lock = root.join(".git/stall");
        fs::write(&lock, "").unwrap();
        held.push((f.pane_at(&root), lock));
    }
    name_files(f, &pane, &["base.txt".into()]);
    let file = id(f, &pane, "base.txt");
    complete(f, "pane.tree", json!({"pane_id":pane}));
    let count = |id: &str| f.request("pane.work", json!({"pane_id":id, "count_only":true}));
    work(f, &pane, true);
    let replies: Vec<_> = held.iter().map(|(id, _)| count(id)).collect();
    let marks = marks(f, &pane);
    let open = opened(f, &pane, &file);
    let list = count(&pane);
    let tree = f.request("pane.tree", json!({"pane_id":pane}));
    let started = checkouts::lane_calls(&log)
        .into_iter()
        .filter(|line| line.contains("/sleeping/"))
        .count();
    for (_, lock) in held {
        fs::remove_file(lock).unwrap();
    }
    assert_eq!(marks[0]["id"], file, "{marks}");
    assert!(open["result"]["text"]["content"].is_string(), "{open}");
    assert_eq!(list["result"]["partial"], false, "{list}");
    assert_eq!(list["result"]["sections"][0]["checkout"]["name"], "project");
    assert_eq!(tree["result"]["partial"], false, "{tree}");
    assert_eq!(tree["result"]["total"], 1, "{tree}");
    assert_eq!(started, 2);
    for reply in replies {
        assert_eq!(reply["result"]["partial"], true, "{reply}");
    }
}

#[test]
fn pane_reach_a_stalled_linked_checkout_leaves_local_work_whole() {
    let _lock = test_lock();
    let log = checkouts::stand_in(&[
        ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
        ("HERDR_TEST_REACH_CHECKS", ""),
    ]);
    let f = &log.fixture;
    let root = f.home.join("project");
    repo(&root, "main");
    let side = checkouts::base(&log).join("linked");
    git(
        &root,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let lock = side.join(".stall");
    fs::write(&lock, "").unwrap();
    let mut panes = Vec::new();
    for n in 0..4 {
        let dir = root.join(format!("src{n}"));
        fs::create_dir(&dir).unwrap();
        panes.push(f.pane_at(&dir));
    }
    let local = f.home.join("local");
    repo(&local, "main");
    fs::write(local.join("base.txt"), "changed\n").unwrap();
    let other = f.pane_at(&local);
    assert_eq!(work(f, &other, true)["total"], 1);
    let count = |id: &str| f.request("pane.work", json!({"pane_id":id, "count_only":true}));
    for pane in &panes {
        count(pane);
    }
    let reply = count(&other);
    let calls = checkouts::lane_calls(&log)
        .into_iter()
        .filter(|line| line.contains("/linked"))
        .count();
    fs::remove_file(lock).unwrap();
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert_eq!(reply["result"]["total"], 1, "{reply}");
    assert_eq!(calls, 1);
}

#[cfg(debug_assertions)]
fn server_counting_project_walks() -> (NamedFileServer, PathBuf) {
    let base = unique_test_dir();
    let log = base.join("walks");
    let f = NamedFileServer::start_with(
        base.clone(),
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_PROJECT_WALKS", log.to_str().unwrap()),
        ],
    );
    (f, log)
}

#[cfg(debug_assertions)]
#[test]
fn pane_reach_keeps_a_local_project_with_a_leftover_worktree() {
    let _lock = test_lock();
    let (f, log) = server_counting_project_walks();
    let main = f.home.join("main");
    repo(&main, "main");
    let mut sides = Vec::new();
    for name in ["left", "right", "leftover"] {
        let side = f.home.join(name);
        git(
            &main,
            &["worktree", "add", "-qb", name, side.to_str().unwrap()],
        );
        sides.push(side);
    }
    fs::remove_file(sides[2].join(".git")).unwrap();
    let first = f.pane_at(&sides[0]);
    let second = f.pane_at(&main);
    let third = f.pane_at(&sides[1]);
    for pane in [&first, &second, &third] {
        name_files(&f, pane, &["base.txt".into()]);
        assert_eq!(marks(&f, pane).as_array().unwrap().len(), 1);
        name_files(&f, pane, &[main.join("base.txt").display().to_string()]);
        assert_eq!(marks(&f, pane).as_array().unwrap().len(), 1);
    }
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    let copy = f.home.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(sides[0].join(".git"), copy.join(".git")).unwrap();
    fs::write(copy.join("base.txt"), "edited\n").unwrap();
    let copied = f.pane_at(&copy);
    name_files(&f, &copied, &["base.txt".into()]);
    assert_eq!(marks(&f, &copied).as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(log).unwrap().lines().count(), 2);
}

#[cfg(debug_assertions)]
#[test]
fn pane_reach_a_local_checkout_rechecks_its_external_admin_directory() {
    let _lock = test_lock();
    let (f, log) = server_counting_project_walks();
    let main = external(&f, "project");
    let side = f.home.canonicalize().unwrap().join("side");
    git(
        &main,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let refs = main.join(".git/worktrees/side/refs");
    fs::create_dir_all(&refs).unwrap();
    let pane = f.pane_at(&side);
    name_files(&f, &pane, &[main.join("base.txt").display().to_string()]);
    assert_eq!(marks(&f, &pane).as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    fs::create_dir(refs.join("heads")).unwrap();
    assert_eq!(marks(&f, &pane).as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(log).unwrap().lines().count(), 2);
}

#[cfg(debug_assertions)]
#[test]
fn pane_reach_first_open_confirms_an_expired_absence() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let expire = base.join("expire");
    let f = NamedFileServer::start_with(
        base.clone(),
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_EXPIRE_PROJECTS", expire.to_str().unwrap()),
        ],
    );
    let mut taps = Vec::new();
    for layout in ["stamped", "leftover"] {
        let main = f.home.join(layout);
        repo(&main, "main");
        let side = base.canonicalize().unwrap().join(layout);
        git(
            &main,
            &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
        );
        if layout == "leftover" {
            git(&main, &["worktree", "add", "-qb", "old", "old"]);
            fs::remove_file(main.join("old/.git")).unwrap();
        }
        let pane = f.pane_at(&main);
        name_files(&f, &pane, &[side.join("base.txt").display().to_string()]);
        let file = id(&f, &pane, "base.txt");
        assert!(opened(&f, &pane, &file)["result"].is_object());
        let away = side.with_file_name("away");
        fs::rename(&side, &away).unwrap();
        assert_eq!(opened(&f, &pane, &file)["error"]["code"], "file_refused");
        for _ in 0..3 {
            f.request("pane.work", json!({"pane_id":pane,"count_only":true}));
        }
        fs::rename(&away, &side).unwrap();
        fs::write(&expire, "").unwrap();
        taps.push(opened(&f, &pane, &file));
        fs::remove_file(&expire).unwrap();
    }
    assert!(
        taps.iter()
            .all(|tap| tap["result"]["text"]["content"] == "original\n"),
        "{taps:?}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn pane_reach_changing_git_is_busy_until_a_complete_scan() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let flag = base.canonicalize().unwrap().join("project/.git/churn");
    let f = NamedFileServer::start_with(
        base,
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_GIT_CHURN", flag.to_str().unwrap()),
        ],
    );
    let root = external(&f, "project");
    let pane = f.pane_at(&root);
    name_files(&f, &pane, &["base.txt".into()]);
    let file = id(&f, &pane, "base.txt");
    let first = work(&f, &pane, true);
    let checkout = &first["sections"][0]["checkout"]["id"];
    assert!(checkout.is_string(), "{first}");
    let source = opened(&f, &pane, &file);
    let version = &source["result"]["file"]["version"];
    assert!(version.is_string(), "{source}");
    let commits = complete(&f, "pane.commits", json!({"pane_id":pane}));
    let commit = &commits["result"]["landed"][0]["id"];
    assert!(commit.is_string(), "{commits}");

    fs::write(&flag, "").unwrap();
    let open = opened(&f, &pane, &file);
    let list = f.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    assert_eq!(open["error"]["code"], "file_busy", "{open} {list}");
    assert_eq!(list["result"]["partial"], true, "{list}");
    assert!(list["result"]["blocked"].is_null(), "{list}");
    let files = f.request("pane.commit.files", json!({"pane_id":pane,"id":commit}));
    assert_eq!(files["result"]["pending"], true, "{files}");
    let named = f.request("pane.commits.named", json!({"pane_id":pane}));
    for method in [
        "pane.tree",
        "pane.changes",
        "pane.commits",
        "pane.checkouts",
        "pane.file.search",
        "pane.file.history",
        "pane.work.search",
        "pane.file.links",
    ] {
        let mut params = json!({"pane_id":pane});
        match method {
            "pane.file.history" => params["file_id"] = file.clone(),
            "pane.work.search" => params["query"] = json!("base"),
            "pane.file.links" => {
                params = json!({"pane_id":pane,"file_id":file,"version":version,"start_byte":0,"end_byte":9});
            }
            "pane.checkouts" => {}
            _ => params["checkout_id"] = checkout.clone(),
        }
        if method == "pane.file.search" {
            params["query"] = json!("base");
        }
        let reply = f.request(method, params);
        assert_eq!(reply["result"]["partial"], true, "{method} {reply} {named}");
    }
    assert!(
        named["result"]["pending"].as_u64().is_some_and(|n| n > 0),
        "{named}"
    );

    fs::remove_file(flag).unwrap();
    let open = opened(&f, &pane, &file);
    assert_eq!(open["result"]["text"]["content"], "original\n", "{open}");
    let list = work(&f, &pane, true);
    assert_eq!(list["partial"], false, "{list}");
    assert_eq!(list["sections"][0]["checkout"]["id"], *checkout, "{list}");
}

#[cfg(debug_assertions)]
#[test]
fn pane_reach_a_local_checkout_answers_while_its_external_worktree_cannot_be_judged() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let flag = base.canonicalize().unwrap().join("home/project/.git/churn");
    let f = NamedFileServer::start_with(
        base.clone(),
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_GIT_CHURN", flag.to_str().unwrap()),
        ],
    );
    let root = f.home.join("project");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let side = base.canonicalize().unwrap().join("side");
    git(
        &root,
        &["worktree", "add", "-qb", "side", side.to_str().unwrap()],
    );
    let pane = f.pane_at(&root);
    let params = json!({"pane_id":pane});
    let first = work(&f, &pane, true);
    assert_eq!(first["sections"][0]["total"], 1, "{first}");
    complete(&f, "pane.tree", params.clone());

    fs::write(&flag, "").unwrap();
    let list = f.request("pane.work", json!({"pane_id":pane,"count_only":true}));
    let tree = f.request("pane.tree", params.clone());
    fs::remove_file(&flag).unwrap();
    assert_eq!(list["result"]["sections"][0]["total"], 1, "{list}");
    assert!(list["result"]["blocked"].is_null(), "{list}");
    assert!(tree["result"]["entries"][0].is_object(), "{tree}");
}
