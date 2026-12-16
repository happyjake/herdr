use super::*;

fn row_id(list: &Value, name: &str) -> Value {
    list["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("missing flat file {name}: {list}"))["id"]
        .clone()
}

fn list(fixture: &NamedFileServer, pane: &str, folder: &Value) -> Value {
    let result = level(fixture, json!({"pane_id":pane,"folder_id":folder}));
    assert_eq!(result["kind"], "flat", "{result}");
    result
}

#[test]
fn tree_slice_flat_id_opens_after_thirty_seconds_without_a_walk() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_LOG", "herdr::api::named_files::changes::tree=debug")],
    );
    write(&fixture.home, "notes/first.md", "still here\n");
    let pane = fixture.pane();
    let folder = name_folder(&fixture, &pane, "~/notes/");
    let id = row_id(&list(&fixture, &pane, &folder), "first.md");
    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    let walks = || {
        fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|line| line.contains("read flat folder"))
            .count()
    };
    assert_eq!(walks(), 1, "the first walk must be visible in the log");
    thread::sleep(Duration::from_secs(30));
    let reply = file_open(&fixture, &pane, &id);
    assert_eq!(
        reply["result"]["text"]["content"], "still here\n",
        "{reply}"
    );
    assert_eq!(walks(), 1, "opening an issued id starts no walk");
}

#[test]
fn tree_slice_flat_refresh_keeps_same_paths_and_retires_removed_ids() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    write(&fixture.home, "notes/keep.md", "keep\n");
    let removed = write(&fixture.home, "notes/old.md", "old\n");
    let pane = fixture.pane();
    let folder = name_folder(&fixture, &pane, "~/notes/");
    let first = list(&fixture, &pane, &folder);
    let keep = row_id(&first, "keep.md");
    let old = row_id(&first, "old.md");

    fs::rename(&removed, removed.with_file_name("new.md")).unwrap();
    let still_cached = list(&fixture, &pane, &folder);
    assert_eq!(row_id(&still_cached, "old.md"), old);
    thread::sleep(Duration::from_secs(11));
    assert_eq!(
        file_open(&fixture, &pane, &keep)["result"]["text"]["content"],
        "keep\n"
    );
    let next = list(&fixture, &pane, &folder);
    assert_eq!(rows(&next, "files").len(), 2);
    assert_eq!(row_id(&next, "keep.md"), keep);
    assert_ne!(row_id(&next, "new.md"), old);
    assert_eq!(code(&file_open(&fixture, &pane, &old)), "file_unknown");
}

#[test]
fn tree_slice_ninth_flat_list_evicts_the_least_recently_listed_ids() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut names = Vec::new();
    for n in 0..9 {
        write(&fixture.home, &format!("notes-{n}/file.md"), "contents\n");
        names.push(format!("~/notes-{n}/"));
    }
    print(&fixture, &pane, &names.join("\n"));
    let marks = read(&fixture, &pane, true, 24);
    let folders: Vec<_> = names
        .iter()
        .map(|name| mark(&marks, "folders", name))
        .collect();
    let first = row_id(&list(&fixture, &pane, &folders[0]), "file.md");
    let second = row_id(&list(&fixture, &pane, &folders[1]), "file.md");
    for folder in &folders[2..8] {
        list(&fixture, &pane, folder);
    }
    // Opening a file does not make its folder the most recently listed.
    assert_eq!(
        file_open(&fixture, &pane, &first)["result"]["text"]["content"],
        "contents\n"
    );
    list(&fixture, &pane, &folders[8]);
    let evicted = file_open(&fixture, &pane, &first);
    assert_eq!(evicted["error"]["code"], "file_unknown", "{evicted}");
    assert_eq!(
        file_open(&fixture, &pane, &second)["result"]["text"]["content"],
        "contents\n"
    );
    assert_eq!(
        row_id(&list(&fixture, &pane, &folders[1]), "file.md"),
        second
    );
    assert_ne!(
        row_id(&list(&fixture, &pane, &folders[0]), "file.md"),
        first
    );
    assert_eq!(
        file_open(&fixture, &pane, &second)["result"]["text"]["content"],
        "contents\n",
        "relisting a cached answer refreshes its place in the list order"
    );
}

#[test]
fn tree_slice_retained_flat_id_rejudges_a_file_swapped_for_a_link() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let file = write(&fixture.home, "notes/file.md", "original\n");
    let target = write(&fixture.home, "elsewhere/target.md", "target\n");
    let pane = fixture.pane();
    let folder = name_folder(&fixture, &pane, "~/notes/");
    let id = row_id(&list(&fixture, &pane, &folder), "file.md");
    fs::remove_file(&file).unwrap();
    symlink(target, file).unwrap();
    thread::sleep(Duration::from_secs(11));
    let reply = file_open(&fixture, &pane, &id);
    assert_eq!(reply["error"]["code"], "file_refused", "{reply}");
}
