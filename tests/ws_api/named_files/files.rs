use super::*;
use std::io::{BufRead, BufReader};

fn read_params(pane: &str, lines: usize) -> Value {
    json!({"pane_id":pane,"source":"recent","lines":lines,"named_files":true})
}

fn entries(reply: &Value) -> &[Value] {
    assert_eq!(reply["result"]["type"], "pane_files", "{reply}");
    reply["result"]["files"].as_array().unwrap()
}

fn unix_raw(fixture: &NamedFileServer, method: &str, params: Value) -> String {
    let mut socket = UnixStream::connect(&fixture.server.as_ref().unwrap().socket_path).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(socket, "{}", request(method, params)).unwrap();
    let mut reply = String::new();
    BufReader::new(socket).read_line(&mut reply).unwrap();
    reply
}

#[test]
fn pane_files_preserves_pane_read_and_open_replies() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let report = fs::File::create(fixture.home.join("report.md")).unwrap();
    (&report).write_all(b"report contents\n").unwrap();
    report
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    let pane = fixture.pane();
    fixture.print(&pane, "report.md:3\nrows ready");

    let read = unix_raw(&fixture, "pane.read", read_params(&pane, 2));
    let decoded: Value = serde_json::from_str(&read).unwrap();
    let file = &decoded["result"]["read"]["files"][0];
    let id = file["id"].as_str().unwrap();
    let open = unix_raw(
        &fixture,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id}),
    );
    let decoded: Value = serde_json::from_str(&open).unwrap();
    let version = decoded["result"]["file"]["version"].as_str().unwrap();
    // Preserve the established wire bytes apart from each server's opaque tokens.
    assert_eq!(
        read.replace(id, "FILE_ID"),
        concat!(
            r#"{"id":"named-file-test","result":{"type":"pane_read","read":{"pane_id":"w1:p1","workspace_id":"w1","tab_id":"w1:t1","cols":119,"source":"recent","format":"text","text":"report.md:3\nrows ready\n","revision":0,"truncated":true,"alternate_screen":false,"#,
            r#""files":[{"id":"FILE_ID","parts":[{"line":0,"start":0,"end":11,"text":"report.md:3"}],"at":{"line":3}}]}}}"#,
            "\n"
        )
    );
    assert_eq!(
        open.replace(version, "VERSION"),
        concat!(
            r#"{"id":"named-file-test","result":{"type":"pane_file","file":{"name":"report.md","path":"~/report.md","size":16,"modified_ms":1700000000000,"version":"VERSION","kind":"text","media_type":"text/markdown","exportable":true},"#,
            r#""text":{"content":"report contents\n","start_byte":0,"end_byte":16,"first_line":1,"more_before":false,"more_after":false}}}"#,
            "\n"
        )
    );
}

#[test]
fn pane_files_returns_the_first_printed_paths_and_openable_ids_newest_first() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::create_dir(fixture.home.join("src")).unwrap();
    let names = [
        "absolute.md",
        "home.md",
        "src/relative.md",
        "bare.md",
        "line.md",
    ];
    for name in names {
        fs::write(fixture.home.join(name), b"sample\n").unwrap();
    }
    let absolute = fixture.home.join(names[0]);
    let printed = [
        absolute.to_str().unwrap(),
        "~/home.md",
        "src/relative.md",
        "bare.md",
        "./line.md",
    ];
    let pane = fixture.pane();
    fixture.print(
        &pane,
        &format!(
            "{}\n./line.md:42:7\n./absolute.md\nrows ready\n",
            printed[..4].join("\n")
        ),
    );
    let read = fixture.request("pane.read", read_params(&pane, 14));
    let marks = read["result"]["read"]["files"].as_array().unwrap();
    assert_eq!(marks.len(), 6, "{read}");
    assert_eq!(marks[0]["id"], marks[5]["id"]);
    assert_eq!(marks[4]["parts"][0]["text"], "./line.md:42:7");

    let params = json!({"pane_id":pane,"future_field":true});
    let reply: Value =
        serde_json::from_str(&unix_raw(&fixture, "pane.files", params.clone())).unwrap();
    let files = entries(&reply);
    assert_eq!(files.len(), 5, "{reply}");
    assert_eq!(reply["result"]["more"], false);

    let server = fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    assert_eq!(
        ws.request(&request("ping", json!({})))["result"]["capabilities"]["named_files"]["files"],
        true
    );
    assert_eq!(ws.request(&request("pane.files", params)), reply);
    let trace = server_log_path(&server.config_home).with_file_name("named-files.log");
    assert!(!trace.exists());

    let mut previous_seq = u64::MAX;
    for (index, entry) in (0..5).rev().zip(files) {
        assert_eq!(entry["id"], marks[index]["id"]);
        assert_eq!(entry["printed"], printed[index]);
        assert_eq!(entry["gone"], false);
        assert_eq!(entry["path"], format!("~/{}", names[index]));
        let seq = entry["seq"].as_u64().unwrap();
        assert!(seq < previous_seq);
        previous_seq = seq;
        assert!(entry.get("kind").is_none());

        let opened = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":entry["id"]}),
        );
        assert_eq!(opened["result"]["type"], "pane_file", "{opened}");
        for field in ["name", "path", "size", "modified_ms"] {
            assert_eq!(entry[field], opened["result"]["file"][field], "{field}");
        }
    }
}

#[test]
fn pane_files_rejudges_deleted_and_refused_paths_without_reading() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    for name in ["gone.md", "redirect.md", "metadata.md", "credentials.json"] {
        fs::write(fixture.home.join(name), b"fixture").unwrap();
    }
    let pane = fixture.pane();
    fixture.print(
        &pane,
        "gone.md\nredirect.md\nmetadata.md\ncredentials.json\nrows ready\n",
    );
    let read = fixture.request("pane.read", read_params(&pane, 12));
    let marks = read["result"]["read"]["files"].as_array().unwrap();
    let names: Vec<_> = marks
        .iter()
        .map(|mark| mark["parts"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["gone.md", "redirect.md", "metadata.md"]);

    fs::remove_file(fixture.home.join("gone.md")).unwrap();
    let redirected = fixture.home.join("redirect.md");
    fs::remove_file(&redirected).unwrap();
    symlink("credentials.json", redirected).unwrap();
    let metadata_only = fixture.home.join("metadata.md");
    fs::set_permissions(&metadata_only, fs::Permissions::from_mode(0o000)).unwrap();

    let reply = fixture.request("pane.files", json!({"pane_id":pane}));
    let files = entries(&reply);
    let ids: Vec<_> = files.iter().map(|file| &file["id"]).collect();
    assert_eq!(ids, [&marks[2]["id"], &marks[0]["id"]], "{reply}");
    assert_eq!(files[0]["gone"], false);
    assert_eq!(files[0]["size"], 7);
    assert!(files[0]["modified_ms"].is_i64());
    assert_eq!(files[1]["printed"], "gone.md");
    assert_eq!(files[1]["path"], "~/gone.md");
    assert_eq!(files[1]["gone"], true);
    assert!(files[1].get("size").is_none());
    assert!(files[1].get("modified_ms").is_none());

    let trace = server_log_path(&fixture.server.as_ref().unwrap().config_home)
        .with_file_name("named-files.log");
    assert!(!trace.exists());
    let open = |index: usize| {
        fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks[index]["id"]}),
        )
    };
    assert_eq!(open(1)["error"]["code"], "file_refused");
    if fs::File::open(&metadata_only).is_err() {
        assert_eq!(open(2)["error"]["code"], "file_refused");
    }
    let trace_before = fs::read(&trace).unwrap();
    assert_eq!(
        fixture.request("pane.files", json!({"pane_id":pane})),
        reply
    );
    assert_eq!(fs::read(trace).unwrap(), trace_before);

    fs::write(fixture.home.join("gone.md"), b"restored").unwrap();
    thread::sleep(Duration::from_millis(2050));
    let refreshed = fixture.request("pane.files", json!({"pane_id":pane}));
    let restored = &entries(&refreshed)[1];
    assert_eq!(restored["id"], marks[0]["id"]);
    assert_eq!(restored["gone"], false);
    assert_eq!(restored["size"], 8);
}

#[test]
fn pane_files_limits_the_newest_entries_and_reports_more() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut rows = String::new();
    for index in 0..=512 {
        let name = format!("report-{index:03}.md");
        fs::write(fixture.home.join(&name), b"fixture").unwrap();
        rows.push_str(&name);
        rows.push('\n');
    }
    rows.push_str("rows ready\n");
    fixture.print(&pane, &rows);
    let read = fixture.request("pane.read", read_params(&pane, 540));
    let marks = read["result"]["read"]["files"].as_array().unwrap();
    assert_eq!(marks.len(), 512);
    assert_eq!(marks[0]["parts"][0]["text"], "report-001.md");

    let params = json!({"pane_id":pane});
    let started = Instant::now();
    let cold = unix_raw(&fixture, "pane.files", params.clone());
    let cold_time = started.elapsed();
    let started = Instant::now();
    let warm = unix_raw(&fixture, "pane.files", params.clone());
    let warm_time = started.elapsed();
    assert_eq!(cold, warm);
    let reply: Value = serde_json::from_str(&cold).unwrap();
    assert_eq!(entries(&reply).len(), 512);
    assert_eq!(reply["result"]["more"], false);
    eprintln!(
        "pane.files for 512 ids ({} reply bytes): cold {cold_time:?}, warm {warm_time:?}",
        cold.len()
    );

    let mut older = read_params(&pane, 32);
    older["offset_from_bottom"] = 500.into();
    let read = fixture.request("pane.read", older);
    let oldest = &read["result"]["read"]["files"][0];
    assert_eq!(oldest["parts"][0]["text"], "report-000.md", "{read}");
    let capped = fixture.request("pane.files", params);
    let files = entries(&capped);
    assert_eq!(files.len(), 512);
    assert_eq!(capped["result"]["more"], true);
    let expected = std::iter::once(oldest).chain(marks[1..].iter().rev());
    for (file, mark) in files.iter().zip(expected) {
        assert_eq!(file["id"], mark["id"]);
    }
    assert!(files
        .windows(2)
        .all(|pair| pair[0]["seq"].as_u64().unwrap() > pair[1]["seq"].as_u64().unwrap()));
}

#[test]
fn pane_files_is_scoped_to_one_pane_and_follows_live_config() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("first.md"), b"first").unwrap();
    fs::write(fixture.home.join("second.md"), b"second").unwrap();
    let first = fixture.pane();
    let second = fixture.pane();
    let files = |pane| fixture.request("pane.files", json!({"pane_id":pane}));
    assert!(entries(&files(&first)).is_empty());
    fixture.print(&first, "first.md\nrows ready\n");
    fixture.print(&second, "second.md\nrows ready\n");
    fixture.request("pane.read", read_params(&first, 10));
    fixture.request("pane.read", read_params(&second, 10));
    for (pane, name) in [(&first, "first.md"), (&second, "second.md")] {
        let reply = files(pane);
        let entries = entries(&reply);
        assert_eq!(entries.len(), 1, "{reply}");
        assert_eq!(entries[0]["name"], name);
    }

    let unknown = "w9999:p9999".to_owned();
    assert_eq!(
        files(&unknown),
        fixture.request("pane.get", json!({"pane_id":unknown}))
    );
    assert_eq!(files(&unknown)["error"]["code"], "pane_not_found");

    fixture.reload("enabled = false\n");
    assert_eq!(files(&first)["error"]["code"], "named_files_off");
    let ping = fixture.request("ping", json!({}));
    assert!(ping["result"]["capabilities"].get("named_files").is_none());
}
