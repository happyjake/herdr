use super::*;

/// Each file of a folder with its size and changed time.
fn listing(folder: &Path) -> Vec<(std::ffi::OsString, u64, std::time::SystemTime)> {
    let mut files: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let facts = entry.metadata().unwrap();
            (entry.file_name(), facts.len(), facts.modified().unwrap())
        })
        .collect();
    files.sort();
    files
}

#[test]
fn named_database_is_read_without_touching_its_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/sqlite");
    let folder = fixture.home.join("store");
    fs::create_dir(&folder).unwrap();
    // A real pair, as SQLite has it while the file is open: the last row is
    // only in the log, and SQLite would show it.
    let pair = ["jobs.db", "jobs.db-wal"].map(|name| {
        let bytes = fs::read(source.join("live").join(name)).unwrap();
        fs::write(folder.join(name), &bytes).unwrap();
        (name, bytes)
    });
    let last = b"only in the log";
    let holds = |bytes: &[u8]| bytes.windows(last.len()).any(|part| part == last);
    assert!(!holds(&pair[0].1) && holds(&pair[1].1));
    let before = listing(&folder);
    assert_eq!(before.len(), 2);

    let id = &listed_here(&fixture, &pane, &["store/jobs.db"])["store/jobs.db"];
    let open = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info"]}),
    );
    let file = &result(&open)["file"];
    assert_eq!(file["kind"], "other");
    assert_eq!(file["format"], "sqlite");
    let params = info_params(&pane, id, &version(&fixture, &pane, id));
    let reply = fixture.request("pane.file.info", params);
    let mut expected: Value =
        serde_json::from_slice(&fs::read(source.join("live/jobs.db.json")).unwrap()).unwrap();
    expected["type"] = "pane_file_info".into();
    assert_eq!(reply["result"], expected);

    assert_eq!(listing(&folder), before);
    for (name, bytes) in pair {
        assert_eq!(fs::read(folder.join(name)).unwrap(), bytes, "{name}");
    }
}
