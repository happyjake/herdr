use super::*;

fn stat(client: &mut Client<'_>, pane: &str, id: &str) -> Value {
    client.both("pane.file.stat", json!({"pane_id":pane,"file_id":id}))
}

fn trace_file(fixture: &NamedFileServer) -> PathBuf {
    server_log_path(&fixture.server.as_ref().unwrap().config_home).with_file_name("named-files.log")
}

#[test]
fn named_file_stat_reads_no_content() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("probe.txt", b"fixture\n".to_vec(), "text"),
        (
            "index.zip",
            b"PK\x05\x06".iter().copied().chain([0; 18]).collect(),
            "archive",
        ),
        ("image.png", images::png(8, 4, [0; 3]), "image"),
        ("bytes.bin", vec![0, 1, 2, 3], "other"),
    ];
    for (name, bytes, _) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &files.each_ref().map(|case| case.0));
    let mut client = Client::new(&fixture);
    for (name, bytes, kind) in files {
        let id = &marks[name];
        let path = fixture.home.join(name);
        let file = fs::File::open(&path).unwrap();
        let accessed = || file.metadata().unwrap().accessed().unwrap();
        let reset = || {
            let old = UNIX_EPOCH + Duration::from_secs(946_656_000);
            file.set_times(fs::FileTimes::new().set_accessed(old))
                .unwrap();
        };
        reset();
        let before = accessed();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let tracks_reads = accessed() != before;

        reset();
        let before = accessed();
        let reply = stat(&mut client, &pane, id);
        let probe = &reply["result"];
        assert_eq!(probe["type"], "pane_file_stat", "{name}");
        if tracks_reads {
            assert_eq!(accessed(), before, "stat read {name}");
        } else {
            eprintln!("skipping access-time check for {name} on a filesystem that leaves it unchanged on read");
        }
        let reply = client.both(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2}),
        );
        let preview = &result(&reply)["file"];
        assert_eq!(preview["kind"], kind, "{name}");
        assert_eq!(
            *probe,
            json!({"type":"pane_file_stat","version":preview["version"],"size":preview["size"],"modified_ms":preview["modified_ms"]}),
            "{name}"
        );
        if tracks_reads {
            assert_ne!(accessed(), before, "open did not read {name}");
        }
    }
}

#[test]
fn named_file_stat_refuses_an_unreadable_file_like_open() {
    use std::os::unix::fs::PermissionsExt as _;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("report.txt");
    fs::write(&path, "fixture\n").unwrap();
    let marks = listed(&fixture, &pane, &["report.txt"]);
    let id = &marks["report.txt"];
    let mut client = Client::new(&fixture);
    let opened = client.open(&pane, id, Value::Null);
    assert_eq!(result(&opened)["text"]["content"], "fixture\n");

    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let opened = client.open(&pane, id, Value::Null);
    assert_eq!(opened["error"]["code"], "file_refused");
    let probed = stat(&mut client, &pane, id);
    assert_eq!(probed, opened);

    let events = client.trace();
    assert_eq!(events.len(), 6);
    let normalize = |mut event: Value| {
        event.as_object_mut().unwrap().remove("ts");
        event
    };
    assert_eq!(normalize(events[2].clone()), normalize(events[4].clone()));
    assert_eq!(normalize(events[3].clone()), normalize(events[5].clone()));
    assert_eq!(events[2]["outcome"], "file_refused");
    assert_eq!(events[2]["size"], 8);
}

#[test]
fn named_file_stat_matches_open_across_append_rewrite_and_replace() {
    use std::os::unix::fs::MetadataExt as _;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("report.txt");
    fs::write(&path, "first\n").unwrap();
    let change_time = || {
        let metadata = fs::metadata(&path).unwrap();
        (metadata.ctime(), metadata.ctime_nsec())
    };
    let marks = listed(&fixture, &pane, &["report.txt"]);
    let id = &marks["report.txt"];
    let mut client = Client::new(&fixture);
    let mut last = Value::Null;
    let contents = [
        "first\n",
        "first\nsecond\n",
        "third\nfourth\n",
        "fifth\nsixth!\n",
    ];
    for (index, content) in contents.into_iter().enumerate() {
        let trace_before = fs::read(trace_file(&fixture)).ok();
        let reply = stat(&mut client, &pane, id);
        assert_eq!(fs::read(trace_file(&fixture)).ok(), trace_before);
        let probe = &reply["result"];
        assert_eq!(probe["type"], "pane_file_stat", "{reply}");
        assert_eq!(probe["size"], content.len());
        let file_time = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            probe["modified_ms"].as_u64().unwrap() as u128,
            file_time.duration_since(UNIX_EPOCH).unwrap().as_millis()
        );
        assert!(probe["version"].as_str().unwrap().starts_with("v_"));
        assert_ne!(probe["version"], last);
        last = probe["version"].clone();
        let reply = client.open(&pane, id, Value::Null);
        let opened = result(&reply);
        assert_eq!(opened["text"]["content"], content);
        assert_eq!(
            *probe,
            json!({
                "type":"pane_file_stat",
                "version":opened["file"]["version"],
                "size":opened["file"]["size"],
                "modified_ms":opened["file"]["modified_ms"]
            })
        );
        // The successful open is the positive control for the trace check.
        assert_ne!(fs::read(trace_file(&fixture)).ok(), trace_before);
        let Some(&next) = contents.get(index + 1) else {
            break;
        };
        let before = change_time();
        match content {
            "first\n" => fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"second\n")
                .unwrap(),
            "first\nsecond\n" => fs::write(&path, next).unwrap(),
            "third\nfourth\n" => {
                let replacement = fixture.home.join("replacement.txt");
                fs::write(&replacement, next).unwrap();
                fs::rename(replacement, &path).unwrap();
            }
            _ => unreachable!(),
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while change_time() == before {
            assert!(
                Instant::now() < deadline,
                "filesystem change-time clock did not advance after writing {next:?}"
            );
            thread::sleep(Duration::from_millis(1));
            fs::write(&path, next).unwrap();
        }
    }
}

#[test]
fn named_file_stat_applies_current_policy_and_traces_refusals_like_open() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names = ["allowed.txt", "gone.txt", "alias.txt", "restricted.txt"];
    for name in names {
        fs::write(fixture.home.join(name), "fixture\n").unwrap();
    }
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);

    fs::remove_file(fixture.home.join("gone.txt")).unwrap();
    fs::remove_file(fixture.home.join("alias.txt")).unwrap();
    fs::create_dir(fixture.home.join(".ssh")).unwrap();
    fs::write(fixture.home.join(".ssh/key.txt"), "fixture\n").unwrap();
    std::os::unix::fs::symlink(".ssh/key.txt", fixture.home.join("alias.txt")).unwrap();
    fixture.reload("extra_secrets = [\"restricted.txt\"]\n");

    for (id, code) in [
        ("f_unlisted", "file_unknown"),
        (&marks["gone.txt"], "file_gone"),
        (&marks["alias.txt"], "file_refused"),
        (&marks["restricted.txt"], "file_refused"),
        (&marks["allowed.txt"], "named_files_off"),
    ] {
        let allowed = &marks["allowed.txt"];
        assert_eq!(
            stat(&mut client, &pane, allowed)["result"]["type"],
            "pane_file_stat"
        );
        assert_eq!(
            client.open(&pane, allowed, Value::Null)["result"]["type"],
            "pane_file"
        );
        if code == "named_files_off" {
            fixture.reload("enabled = false\n");
        }
        let before = client.trace().len();
        let refused = stat(&mut client, &pane, id);
        assert_eq!(refused["error"]["code"], code, "{refused}");
        assert_eq!(refused, client.open(&pane, id, Value::Null));
        let events = client.trace();
        assert_eq!(events.len(), before + 4);
        let (probes, opens) = events[before..].split_at(2);
        for (probe, open) in probes.iter().zip(opens) {
            for field in [
                "event",
                "outcome",
                "file_id",
                "pane_id",
                "path",
                "size",
                "kind",
                "credential_id",
                "label",
                "local",
            ] {
                assert_eq!(probe[field], open[field], "{field}");
            }
            assert_eq!(probe["outcome"], code);
        }
    }
}
