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
    let bytes = fs::read(source.join("wal.db")).unwrap();
    fs::write(folder.join("jobs.db"), &bytes).unwrap();
    // What a writer keeps beside the file while it is open.
    let mut wal = vec![0x37, 0x7f, 0x06, 0x82, 0, 0x2d, 0xe2, 0x18];
    wal.resize(32 + 24 + 512, 0);
    fs::write(folder.join("jobs.db-wal"), &wal).unwrap();
    fs::write(folder.join("jobs.db-shm"), vec![0; 32768]).unwrap();
    let before = listing(&folder);
    assert_eq!(before.len(), 3);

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
        serde_json::from_slice(&fs::read(source.join("wal.db.json")).unwrap()).unwrap();
    expected["type"] = "pane_file_info".into();
    assert_eq!(reply["result"], expected);

    assert_eq!(listing(&folder), before);
    assert_eq!(fs::read(folder.join("jobs.db")).unwrap(), bytes);
    assert_eq!(fs::read(folder.join("jobs.db-wal")).unwrap(), wal);
}
