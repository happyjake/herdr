use super::super::checkouts::move_pane;
use super::*;

fn work(fixture: &NamedFileServer, pane: &str, count_only: bool) -> Value {
    let reply = complete(
        fixture,
        "pane.work",
        json!({"pane_id":pane,"count_only":count_only}),
    );
    assert_eq!(reply["result"]["type"], "pane_work", "{reply}");
    reply["result"].clone()
}

#[test]
fn live_folder_lists_newest_files_and_moves_with_the_pane() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("notes");
    for n in 0..205 {
        let file = write(&root, &format!("sub/{n:03}.txt"), "note");
        fs::File::open(file)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1000 + n)),
            )
            .unwrap();
    }
    write(&root, ".env", "hidden");
    write(&root, ".ssh/key", "hidden");
    let next = write(&fixture.home, "next/new.txt", "second");
    symlink(&next, root.join("link")).unwrap();
    repo(&root.join("inner"), "main");
    let pane = fixture.pane_at(&root);
    for count_only in [false, true] {
        let result = work(&fixture, &pane, count_only);
        assert_eq!(result["reason"], "no_checkout");
        assert_eq!(result["folder"], json!({"name":"notes","path":"~/notes"}));
    }
    let list = root_level(&fixture, &pane);
    assert_eq!(list["kind"], "flat", "{list}");
    assert_eq!(list["folder"], json!({"path":"~/notes"}));
    assert!(list.get("checkout").is_none());
    assert_eq!(list["total"], 205);
    assert_eq!(list["more"], 5);
    assert_eq!(list["hidden"], 2);
    assert!(list.get("truncated").is_none());
    assert_eq!(
        rows(&list, "files"),
        (5..205)
            .rev()
            .map(|n| format!("{n:03}.txt"))
            .collect::<Vec<_>>()
    );
    let id = &list["files"][0]["id"];
    assert_eq!(
        file_open(&fixture, &pane, id)["result"]["text"]["content"],
        "note"
    );
    assert_eq!(root_level(&fixture, &pane)["files"][0]["id"], *id);
    move_pane(&fixture, &pane, next.parent().unwrap());
    assert!(file_open(&fixture, &pane, id).get("error").is_some());
    assert_eq!(work(&fixture, &pane, true)["folder"]["path"], "~/next");
    let after = root_level(&fixture, &pane);
    assert_eq!(rows(&after, "files"), ["new.txt"]);
    assert_eq!(
        file_open(&fixture, &pane, &after["files"][0]["id"])["result"]["text"]["content"],
        "second"
    );
}

fn closed(fixture: &NamedFileServer, root: &Path, reason: &str) {
    let pane = fixture.pane_at(root);
    let result = work(fixture, &pane, true);
    assert_eq!(result["folder"]["closed"], reason, "{result}");
    assert_eq!(result["reason"], "no_checkout");
    let tree = root_level(fixture, &pane);
    assert_eq!(tree["reason"], "no_checkout", "{tree}");
    assert!(tree.get("kind").is_none());
}

#[test]
fn live_folder_closes_home() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    closed(&fixture, &fixture.home, "home");
}

#[test]
fn live_folder_closes_temp() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    closed(&fixture, Path::new("/tmp"), "temp");
}

#[test]
fn live_folder_closes_drive() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    closed(&fixture, Path::new("/"), "drive");
}

#[test]
fn live_folder_closes_listed_root() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let listed = fixture.home.join("listed");
    fs::create_dir(&listed).unwrap();
    fixture.reload(&format!("extra_roots = [{}]", json!(listed)));
    closed(&fixture, &listed, "listed");
}

#[test]
fn live_folder_closes_system() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    closed(&fixture, Path::new("/usr/bin"), "system");
}

#[test]
fn live_folder_closes_private() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let private = fixture.home.join(".ssh");
    fs::create_dir(&private).unwrap();
    closed(&fixture, &private, "private");
}

#[test]
fn live_folder_closes_unreadable() {
    use std::os::unix::fs::PermissionsExt as _;
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let dir = fixture.home.join("execute-only");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o111)).unwrap();
    if dir.read_dir().is_err() {
        closed(&fixture, &dir, "unreadable");
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn live_folder_and_all_files_bound_large_levels() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let dir = fixture.home.join("wide");
    fs::create_dir(&dir).unwrap();
    let count = if std::env::var_os("HERDR_TEST_WIDE_FOLDER").is_some() {
        100_000
    } else {
        5_001
    };
    for n in 0..count {
        fs::write(dir.join(format!("file-{n:06}")), "").unwrap();
    }
    let pane = fixture.pane_at(&dir);
    let list = root_level(&fixture, &pane);
    assert_eq!(list["total"], 5000, "{list}");
    assert_eq!(list["more"], 4800);
    assert_eq!(list["truncated"], true);
    git(&dir, &["init", "-q", "-b", "main"]);
    let result = level(&fixture, json!({"pane_id":pane,"all_files":true}));
    assert_eq!(result["total"], count, "{result}");
    assert_eq!(result["more"], count - 500);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["entries"][499]["name"], "file-000499");
}

#[test]
fn live_folder_closes_other_owner() {
    use std::os::unix::fs::MetadataExt as _;
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let owner = fixture.home.metadata().unwrap().uid();
    if let Some(shared) = ["/Users/Shared", "/home"]
        .into_iter()
        .map(Path::new)
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_dir() && meta.uid() != owner)
        })
    {
        closed(&fixture, shared, "other_owner");
    }
}

#[test]
fn live_folder_opens_owned_files_outside_the_configured_roots() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let dir = base.join("outside");
    let fixture =
        NamedFileServer::start_with(base, "", &[("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")]);
    write(&dir, "note.txt", "reachable");
    write(&dir, ".env", "hidden");
    let pane = fixture.pane_at(&dir);
    let result = work(&fixture, &pane, true);
    assert_eq!(result["folder"]["name"], "outside", "{result}");
    assert!(result["folder"].get("closed").is_none(), "{result}");
    let list = root_level(&fixture, &pane);
    assert_eq!(rows(&list, "files"), ["note.txt"]);
    assert_eq!(list["hidden"], 1);
    let id = &list["files"][0]["id"];
    assert_eq!(
        file_open(&fixture, &pane, id)["result"]["text"]["content"],
        "reachable"
    );
    let stat = || fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
    let before = stat();
    assert!(before.get("error").is_none(), "{before}");
    move_pane(&fixture, &pane, &fixture.home);
    assert!(file_open(&fixture, &pane, id).get("error").is_some());
    assert!(stat().get("error").is_some());
}
