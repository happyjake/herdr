use super::super::checkouts::move_pane;
use super::*;

fn landed_id(fixture: &NamedFileServer, pane: &str, hash: &str) -> Value {
    let list = commits(fixture, pane);
    list["landed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["short"]
                .as_str()
                .is_some_and(|prefix| hash.starts_with(prefix))
        })
        .unwrap_or_else(|| panic!("missing landed commit: {list}"))["id"]
        .clone()
}

/// `listed`: whether the pane's own checkout is given in lists.
fn own_door(fixture: &NamedFileServer, root: &Path, listed: bool) {
    let pane = fixture.pane_at(root);
    let list = super::super::checkouts::checkouts(fixture, &pane);
    let own: Vec<_> = list["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| (&entry["name"], &entry["own"]))
        .collect();
    let (name, yes) = (json!(root.file_name().unwrap().to_str()), json!(true));
    let expected = if listed { vec![(&name, &yes)] } else { vec![] };
    assert_eq!(own, expected, "{list}");
    let hash = tip(root);
    let id = landed_id(fixture, &pane, &hash);
    assert_eq!(card(fixture, &pane, &id)["result"]["id"], id);
    let list = files(fixture, &pane, &id);
    let file_id = &file(&list, "base.txt")["id"];
    warm_commit_file(fixture, &pane, file_id);
    for method in ["pane.change.hunks", "pane.change.open"] {
        let reply = complete(fixture, method, json!({"pane_id":pane,"id":file_id}));
        assert_eq!(&reply["result"]["id"], file_id, "{method}: {reply}");
    }
    assert_eq!(show(fixture, &pane, &hash), id);
    let list = named(fixture, &pane);
    let groups: Vec<_> = list["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| (&group["checkout"]["name"], &group["commits"][0]["id"]))
        .collect();
    let expected = if listed { vec![(&name, &id)] } else { vec![] };
    assert_eq!(groups, expected, "{list}");
}

#[test]
fn named_commits_own_submodule_confirms_and_opens_commit_files() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let fixture = &stand.fixture;
    let source = checkout(fixture, "source");
    let parent = checkout(fixture, "parent");
    git(
        &parent,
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
    commit(&parent);
    own_door(fixture, &parent.join("module"), true);
}

/// The commits of a submodule the pane left and still names a file of: they
/// open when the pane may be given it, and only then.
fn left_submodule(name: &str, given: bool) {
    let stand = stand_in(&[]);
    let fixture = &stand.fixture;
    let source = checkout(fixture, "source");
    let parent = checkout(fixture, "parent");
    git(
        &parent,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            // The rule can refuse the folder without refusing this name.
            "--name",
            "stored",
            source.to_str().unwrap(),
            name,
        ],
    );
    commit(&parent);
    let root = parent.join(name);
    let pane = fixture.pane_at(&root);
    let id = landed_id(fixture, &pane, &tip(&root));
    assert_eq!(card(fixture, &pane, &id)["result"]["id"], id);

    move_pane(fixture, &pane, &parent);
    print(fixture, &pane, &root.join("base.txt").display().to_string());
    read(fixture, &pane, true, 24);
    let list = super::super::checkouts::checkouts(fixture, &pane);
    let module = list["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name);
    assert_eq!(module.is_some(), given, "{list}");
    let shown = card(fixture, &pane, &id);
    if let Some(module) = module {
        assert_ne!(module["own"], true, "{list}");
        assert_eq!(shown["result"]["id"], id, "{shown}");
        let landed = complete(
            fixture,
            "pane.commits",
            json!({"pane_id":pane,"checkout_id":module["id"]}),
        );
        assert_eq!(landed["result"]["landed"][0]["id"], id, "{landed}");
        let list = files(fixture, &pane, &id);
        warm_commit_file(fixture, &pane, &file(&list, "base.txt")["id"]);
    } else {
        assert_eq!(code(&shown), "commit_unknown", "{shown}");
        let reply = fixture.request("pane.commit.files", json!({"pane_id":pane,"id":id}));
        assert_eq!(code(&reply), "commit_unknown", "{reply}");
    }
}

#[test]
fn named_commits_of_a_listed_submodule_open_from_another_checkout() {
    let _lock = test_lock();
    left_submodule("module", true);
}

#[test]
fn named_commits_of_a_submodule_at_a_refused_root_stay_closed() {
    let _lock = test_lock();
    left_submodule("token", false);
}

#[test]
fn named_commits_own_checkout_at_a_refused_root_confirms_and_opens() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let fixture = &stand.fixture;
    own_door(fixture, &checkout(fixture, "proj/token"), false);
}

#[test]
fn named_commits_a_relisted_own_id_uses_the_own_checkout_door() {
    let _lock = test_lock();
    relisted_own_id(false);
}

#[test]
fn named_commits_a_relisted_id_survives_a_move_from_the_refused_main_checkout() {
    let _lock = test_lock();
    relisted_own_id(true);
}

fn relisted_own_id(move_checkout: bool) {
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let root = checkout(f, "proj/restricted-main");
    let control = tip(&root);
    let hash = super::review::next_commit(&root, "topic.txt");
    let linked = root.parent().unwrap().join("linked");
    git(
        &root,
        &["worktree", "add", "-qb", "topic", linked.to_str().unwrap()],
    );
    let pane = f.pane_at(if move_checkout { &root } else { &linked });
    let id = show(f, &pane, &hash);
    if move_checkout {
        f.request(
            "pane.send_text",
            json!({"pane_id":pane,"text":"cd ../linked"}),
        );
        f.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    }
    name_file(f, &pane, &linked.join("base.txt"));
    let listed = read(f, &pane, false, 24);
    let ordinary_id = &listed["files"][0]["id"];
    assert!(ordinary_id.is_string(), "{listed}");

    f.reload("extra_secrets = ['**/proj/restricted-main']");
    assert_eq!(
        super::super::checkouts::checkouts(f, &pane)["checkouts"],
        json!([])
    );
    assert_eq!(landed_id(f, &pane, &hash), id);
    let never_named = landed_id(f, &pane, &control);
    for (id, path) in [(&id, "topic.txt"), (&never_named, "base.txt")] {
        let card = card(f, &pane, id);
        assert_eq!(&card["result"]["id"], id, "{card}");
        let changed = complete(
            f,
            "pane.commit.change",
            json!({"pane_id":pane,"id":id,"file_id":ordinary_id}),
        );
        assert_eq!(changed["result"]["type"], "pane_commit_change", "{changed}");
        let listed = files(f, &pane, id);
        warm_commit_file(f, &pane, &file(&listed, path)["id"]);
    }
}

pub(super) fn valid_change_file(
    f: &NamedFileServer,
    pane: &str,
    checkout_id: &Value,
    commit: &Value,
) -> Value {
    let reply = complete(
        f,
        "pane.file.search",
        json!({"pane_id":pane,"query":"other.txt","checkout_id":checkout_id}),
    );
    let id = &reply["result"]["files"][0]["id"];
    assert!(id.is_string(), "{reply}");
    let change = complete(
        f,
        "pane.commit.change",
        json!({"pane_id":pane,"id":commit,"file_id":id}),
    );
    assert_eq!(change["result"]["type"], "pane_commit_change", "{change}");
    assert_eq!(change["result"]["kind"], "new", "{change}");
    id.clone()
}

pub(super) fn warm_commit_file(f: &NamedFileServer, pane: &str, id: &Value) -> Value {
    let opened = file_read(f, "pane.file.open", json!({"pane_id":pane,"file_id":id}));
    let version = &opened["result"]["file"]["version"];
    assert!(version.is_string(), "{opened}");
    let chunk = file_read(
        f,
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":id,"version":version,"offset":0}),
    );
    assert_eq!(chunk["result"]["type"], "pane_file_chunk", "{chunk}");
    assert!(
        chunk["result"]["bytes_b64"]
            .as_str()
            .is_some_and(|bytes| !bytes.is_empty()),
        "{chunk}"
    );
    version.clone()
}

#[test]
fn named_commits_another_checkout_stays_refused_after_reload() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let own = checkout(f, "own");
    let other = checkout(f, "proj/other");
    let hash = super::review::next_commit(&other, "other.txt");
    let pane = f.pane_at(&own);
    name_file(f, &pane, &other.join("base.txt"));
    let id = show(f, &pane, &hash);
    let list = files(f, &pane, &id);
    let file_id = &file(&list, "other.txt")["id"];
    let group = named(f, &pane);
    let ordinary = valid_change_file(f, &pane, &group["groups"][0]["checkout"]["id"], &id);
    let version = warm_commit_file(f, &pane, file_id);

    f.reload("extra_secrets = ['**/proj/other']");
    assert_eq!(named(f, &pane)["groups"], json!([]));
    for (method, params) in [
        ("pane.commit.card", json!({"pane_id":pane,"id":id})),
        (
            "pane.commit.change",
            json!({"pane_id":pane,"id":id,"file_id":ordinary}),
        ),
        ("pane.commit.files", json!({"pane_id":pane,"id":id})),
        ("pane.file.open", json!({"pane_id":pane,"file_id":file_id})),
        (
            "pane.file.chunk",
            json!({"pane_id":pane,"file_id":file_id,"version":version,"offset":0}),
        ),
        ("pane.change.hunks", json!({"pane_id":pane,"id":file_id})),
        ("pane.change.open", json!({"pane_id":pane,"id":file_id})),
    ] {
        let reply = f.request(method, params);
        assert_eq!(code(&reply), "commit_unknown", "{method}: {reply}");
        assert!(reply.get("result").is_none(), "{method}: {reply}");
    }
}

#[test]
#[cfg(debug_assertions)]
fn named_commits_reach_expires_while_all_confirmation_slots_are_busy() {
    let _lock = test_lock();
    let stand = stand_in(&[
        ("HERDR_TEST_CONFIRMATION_SLOTS", "2"),
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
    ]);
    let f = &stand.fixture;
    let own = checkout(f, "own");
    let other = checkout(f, "other");
    let hash = super::review::next_commit(&other, "other.txt");
    let pane = f.pane_at(&own);
    let anchor = other.join("base.txt");
    name_file(f, &pane, &anchor);
    let id = show(f, &pane, &hash);
    let confirmed = Instant::now();
    let roots = [checkout(f, "first"), checkout(f, "second")];
    let busy: Vec<_> = roots.iter().map(|root| f.pane_at(root)).collect();
    let stall = stand.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    let pids: Vec<_> = roots
        .iter()
        .zip(&busy)
        .map(|(root, pane)| super::review::stalled_confirmation(&stand, root, pane))
        .collect();
    let keep_busy = || {
        for pane in &busy {
            assert_eq!(named(f, pane)["pending"], 1);
        }
        assert!(pids.iter().copied().all(alive));
    };
    while confirmed.elapsed() < Duration::from_millis(5100) {
        keep_busy();
        thread::sleep(Duration::from_millis(120));
    }
    print(f, &pane, &format!("{hash}\nab123cd"));
    fs::remove_file(anchor).unwrap();
    let lost = Instant::now();
    let first = read(f, &pane, true, 24);
    assert_eq!(marks(&first)[0]["id"], id, "{first}");
    while lost.elapsed() < Duration::from_millis(7100) {
        keep_busy();
        thread::sleep(Duration::from_millis(130));
    }
    let later = read(f, &pane, true, 24);
    assert!(
        lost.elapsed() < Duration::from_secs(8),
        "probe missed its deadline"
    );
    assert!(
        marks(&later).is_empty(),
        "mark survived a due read judgment: {later}"
    );
    assert_eq!(named(f, &pane)["groups"], json!([]));
    fs::remove_file(stall).unwrap();
}

#[test]
fn named_commits_list_refreshes_reach_after_reload_without_a_read() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let f = &stand.fixture;
    let own = checkout(f, "own");
    let other = checkout(f, "other");
    let hash = super::review::next_commit(&other, "other.txt");
    let pane = f.pane_at(&own);
    name_file(f, &pane, &other.join("base.txt"));
    let id = show(f, &pane, &hash);
    assert_eq!(named(f, &pane)["groups"][0]["commits"][0]["id"], id);
    f.reload("extra_secrets = ['unrelated.txt']");
    let started = Instant::now();
    loop {
        let list = named(f, &pane);
        if list["groups"][0]["commits"][0]["id"] == id {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "list requests never refreshed reach"
        );
        thread::sleep(Duration::from_millis(50));
    }
}
