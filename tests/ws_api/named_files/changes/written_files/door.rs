use super::*;

fn fixture() -> NamedFileServer {
    NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT, ("TZ", "UTC")])
}

fn outside_id(result: &Value, name: &str) -> String {
    rows(&result["outside"])
        .iter()
        .find(|row| row["name"] == name)
        .and_then(|row| row["id"].as_str())
        .expect("outside row missing")
        .to_owned()
}

fn open(fixture: &NamedFileServer, pane: &str, id: &str) -> Value {
    reply(
        fixture,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id}),
    )
}

fn assert_unknown_at_every_open(fixture: &NamedFileServer, pane: &str, id: &str, version: &Value) {
    for method in [
        "pane.file.open",
        "pane.file.stat",
        "pane.file.chunk",
        "pane.file.bytes",
        "pane.file.ticket",
    ] {
        let params = match method {
            "pane.file.chunk" | "pane.file.bytes" => {
                json!({"pane_id":pane,"file_id":id,"version":version,"offset":0})
            }
            "pane.file.ticket" => json!({"pane_id":pane,"file_id":id,"version":version}),
            _ => json!({"pane_id":pane,"file_id":id}),
        };
        assert_eq!(
            reply(fixture, method, params)["error"]["code"],
            "file_unknown",
            "{method}"
        );
    }
}

#[test]
fn written_files_outside_rejects_an_allowed_file_swapped_in_after_listing() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let draft = fixture.home.join("draft.txt");
    let other = fixture.home.join("unwritten.txt");
    fs::write(&draft, "original fixture").unwrap();
    fs::write(&other, "unwritten fixture").unwrap();
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&draft, "write", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let id = outside_id(&ready(&fixture, &pane, WORK), "draft.txt");
    let original = open(&fixture, &pane, &id);
    assert_eq!(original["result"]["text"]["content"], "original fixture");
    fs::remove_file(&draft).unwrap();
    std::os::unix::fs::symlink(&other, &draft).unwrap();
    assert_unknown_at_every_open(&fixture, &pane, &id, &original["result"]["file"]["version"]);
}

#[test]
fn written_files_outside_rejects_a_retargeted_link_even_after_rescanning() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let original = fixture.home.join("original.txt");
    let other = fixture.home.join("other.txt");
    let link = fixture.home.join("link.txt");
    fs::write(&original, "original fixture").unwrap();
    fs::write(&other, "unwritten fixture").unwrap();
    std::os::unix::fs::symlink(&original, &link).unwrap();
    let transcript = record(&fixture, "session");
    write_record(
        &transcript,
        &(claude_write(&original, "first", 1) + &claude_write(&link, "second", 2)),
    );
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let id = outside_id(&ready(&fixture, &pane, WORK), "original.txt");
    let opened = open(&fixture, &pane, &id);
    assert_eq!(opened["result"]["text"]["content"], "original fixture");
    let before = job_bytes(&fixture).len();
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&other, &link).unwrap();
    eventually(|| {
        // Refresh the pane's table without issuing another outside ID.
        ask(&fixture, &pane, NAMED);
        (job_bytes(&fixture).len() > before).then_some(())
    });
    assert_unknown_at_every_open(&fixture, &pane, &id, &opened["result"]["file"]["version"]);
}

#[test]
fn written_files_outside_ids_are_pane_local_and_expire_with_their_paths() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let stranger = fixture.pane();
    assert_eq!(state(&ask(&fixture, &stranger, NAMED)), "none");
    let original = fixture.home.join("original.txt");
    let retained = fixture.home.join("retained.txt");
    fs::write(&original, "original fixture").unwrap();
    fs::write(&retained, "retained fixture").unwrap();
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&original, "first", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let id = outside_id(&ready(&fixture, &pane, WORK), "original.txt");
    assert_eq!(
        open(&fixture, &pane, &id)["result"]["text"]["content"],
        "original fixture"
    );
    assert_eq!(
        open(&fixture, &stranger, &id)["error"]["code"],
        "file_unknown",
        "cross-pane outside ID"
    );

    let mut suffix = claude_write(&retained, "retained", 3);
    for index in 1..4096 {
        suffix.push_str(&claude_write(
            &fixture.home.join(format!("gone-{index:04}.txt")),
            &format!("call-{index}"),
            2,
        ));
    }
    let mut append = fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    append.write_all(suffix.as_bytes()).unwrap();
    drop(append);
    let retained_id = eventually(|| {
        let listing = ask(&fixture, &pane, WORK);
        let outside = &listing["outside"];
        (outside["total"] == 1 && rows(outside)[0]["name"] == "retained.txt")
            .then(|| outside_id(&listing, "retained.txt"))
    });
    assert_eq!(
        open(&fixture, &pane, &id)["error"]["code"],
        "file_unknown",
        "evicted path"
    );
    assert_eq!(
        open(&fixture, &pane, &retained_id)["result"]["text"]["content"],
        "retained fixture"
    );
    let next = record(&fixture, "next");
    write_record(&next, "");
    report_session(&fixture, &pane, "claude", "next", Some(&next), 2);
    assert_eq!(
        open(&fixture, &pane, &retained_id)["error"]["code"],
        "file_unknown",
        "cleared session"
    );
}

fn header_io(fixture: &NamedFileServer) -> (u64, u64) {
    eventually(|| {
        audit(fixture).lines().find_map(|line| {
            let mut parts = line.strip_prefix("header io ")?.split_whitespace();
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
    })
}

#[test]
fn written_files_agy_subagent_metadata_uses_buffered_reads() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let session = "00000000-0000-4000-8000-000000000001";
    let child = "00000000-0000-4000-8000-000000000002";
    let brain = agy_brain(&fixture, session);
    let meta = json!({"conversationId":child,"text":MARKER});
    let mut data = meta.to_string();
    data.push_str(&" ".repeat(1024 - data.len()));
    let file = fixture.home.join("child.txt");
    fs::write(&file, "fixture").unwrap();
    write_record(&agy_log(&brain), "");
    write_record(&brain.join(".system_generated/subagents/child.json"), &data);
    write_record(&agy_log(&agy_brain(&fixture, child)), &agy_write(&file));
    report_session(&fixture, &pane, "agy", session, None, 1);
    outside_id(&ready(&fixture, &pane, WORK), "child.txt");
    let (reads, bytes) = header_io(&fixture);
    assert_eq!(bytes, 1024);
    assert!(
        (1..=4).contains(&reads),
        "{reads} reads for a one-KiB header"
    );
}

#[test]
fn written_files_agy_caps_metadata_reads_over_the_whole_walk() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let session = |index: usize| format!("00000000-0000-4000-8000-{index:012x}");
    for index in 0..=65 {
        let brain = agy_brain(&fixture, &session(index));
        write_record(&agy_log(&brain), "");
        if index < 65 {
            let meta = json!({"conversationId":session(index + 1),"text":MARKER});
            write_record(
                &brain.join(".system_generated/subagents/child.json"),
                &meta.to_string(),
            );
        }
    }
    let file = fixture.home.join("last.txt");
    fs::write(&file, "fixture").unwrap();
    write_record(
        &agy_log(&agy_brain(&fixture, &session(64))),
        &agy_write(&file),
    );
    report_session(&fixture, &pane, "agy", &session(0), None, 1);
    outside_id(&ready(&fixture, &pane, WORK), "last.txt");
    assert_eq!(
        audit(&fixture)
            .lines()
            .filter(|line| *line == "open header worker")
            .count(),
        64,
        "the metadata limit spans the whole walk",
    );
}

#[test]
fn written_files_closed_agy_discovery_releases_both_workers() {
    let _lock = test_lock();
    let fixture = fixture();
    let healthy = fixture.pane();
    let file = fixture.home.join("healthy.txt");
    fs::write(&file, "fixture").unwrap();
    let transcript = record(&fixture, "healthy");
    write_record(&transcript, &claude_write(&file, "write", 1));
    report_session(
        &fixture,
        &healthy,
        "claude",
        "healthy",
        Some(&transcript),
        1,
    );
    let huge = json!({"conversationId":"00000000-0000-4000-8000-000000000099",
        "text":MARKER.repeat(1572864 / MARKER.len())})
    .to_string();
    let mut panes = Vec::new();
    for index in 1..=2 {
        let pane = fixture.pane();
        let session = format!("00000000-0000-4000-8000-{index:012x}");
        let brain = agy_brain(&fixture, &session);
        write_record(&agy_log(&brain), "");
        for child in 0..8 {
            write_record(
                &brain.join(format!(".system_generated/subagents/sub-{child}.json")),
                &huge,
            );
        }
        report_session(&fixture, &pane, "agy", &session, None, 1);
        panes.push(pane);
    }
    for pane in &panes {
        ask(&fixture, pane, NAMED);
    }
    eventually(|| {
        (audit(&fixture)
            .lines()
            .filter(|line| *line == "open header worker")
            .count()
            >= 2)
            .then_some(())
    });
    for pane in panes {
        assert_eq!(
            reply(&fixture, "pane.close", json!({"pane_id":pane}))["result"]["type"],
            "ok"
        );
    }
    let deadline = Instant::now() + Duration::from_millis(1000);
    loop {
        let listing = ask(&fixture, &healthy, WORK);
        assert!(Instant::now() < deadline, "NOT complete within 1,000 ms");
        if state(&listing) == "ready" {
            outside_id(&listing, "healthy.txt");
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        audit(&fixture)
            .lines()
            .all(|line| !line.starts_with("header io ")),
        "overlarge metadata was read"
    );
}

#[test]
fn written_files_codex_stops_at_a_decisive_header_and_bounds_a_second_line() {
    let _lock = test_lock();
    for parent in [Some("unrelated-parent"), None] {
        let fixture = fixture();
        let pane = fixture.pane();
        let root = rollout(&fixture, "ours");
        let unrelated = rollout(&fixture, "unrelated");
        write_record(&root, "");
        let mut first =
            json!({"type":"session_meta","payload":{"id":"unrelated","parent_thread_id":parent}})
                .to_string();
        first.push_str(&" ".repeat(119 - first.len()));
        first.push('\n');
        let foreign = json!({"type":"response_item","payload":{"content":MARKER.repeat(2 * 1024 * 1024 / MARKER.len())}});
        write_record(&unrelated, &format!("{first}{foreign}\n"));
        report_session(&fixture, &pane, "codex", "ours", None, 1);
        let result = ready(&fixture, &pane, WORK);
        assert!(rows(&result["outside"]).is_empty());
        let (_, bytes) = header_io(&fixture);
        if parent.is_some() {
            assert_eq!(
                bytes,
                first.len() as u64,
                "a decisive first line ends discovery"
            );
        } else {
            assert!(
                bytes <= first.len() as u64 + 64 * 1024 + 1,
                "an oversized second line is not a header"
            );
        }
    }
}
