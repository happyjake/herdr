use super::*;

fn check_window(window: &Value, source: &str, start: usize, end: usize, first_line: usize) {
    assert_eq!(window["start_byte"], start);
    assert_eq!(window["end_byte"], end);
    assert_eq!(window["first_line"], first_line);
    assert_eq!(window["more_before"], start > 0);
    assert_eq!(window["more_after"], end < source.len());
    assert!(source.is_char_boundary(start) && source.is_char_boundary(end));
    assert!(window["content"].as_str().unwrap().as_bytes() == &source.as_bytes()[start..end]);
    for edge in [start, end] {
        assert_ne!(
            source.as_bytes().get(edge.wrapping_sub(1)..=edge),
            Some(&b"\r\n"[..])
        );
    }
}

#[test]
fn named_file_byte_places_snap_inside_lines_and_clamp_at_file_edges() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let source = "one\r\ntwö\nlast";
    fs::write(fixture.home.join("lines.txt"), source).unwrap();
    let marks = listed(&fixture, &pane, &["lines.txt"]);
    let id = &marks["lines.txt"];
    let mut client = Client::new(&fixture);
    let size = source.len();
    for (place, start, end, line) in [
        (json!({"from_byte":0}), 0, size, 1),
        (json!({"from_byte":2}), 5, size, 2),
        (json!({"from_byte":8}), 10, size, 3),
        (json!({"from_byte":size}), size, size, 3),
        (json!({"from_byte":u64::MAX}), size, size, 3),
        (json!({"before_byte":0}), 0, 0, 1),
        (json!({"before_byte":2}), 0, 0, 1),
        (json!({"before_byte":8}), 0, 5, 1),
        (json!({"before_byte":size}), 0, size, 1),
        (json!({"before_byte":u64::MAX}), 0, size, 1),
    ] {
        let reply = client.open(&pane, id, place);
        check_window(&result(&reply)["text"], source, start, end, line);
    }
    let with_preview = client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2,"place":{"from_byte":2,"future":true}}),
    );
    check_window(&result(&with_preview)["text"], source, 5, size, 2);
}

#[test]
fn named_file_byte_places_walk_twenty_mib_in_each_direction() {
    let mut source = String::with_capacity(20 * 1024 * 1024);
    let payload = "x".repeat(249);
    for line in 0..(20 * 1024 * 1024 / 256) {
        use std::fmt::Write as _;
        writeln!(source, "{line:05} {payload}").unwrap();
    }
    assert_eq!(source.len(), 20 * 1024 * 1024);
    check_walks(&source);
}

#[test]
fn named_file_byte_places_walk_through_a_long_unicode_line() {
    let source = format!("header\r\n{}\r\nlast🙂", "𐍈é€".repeat(420_000));
    check_walks(&source);
}

fn check_walks(source: &str) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("walk.txt"), source).unwrap();
    let marks = listed(&fixture, &pane, &["walk.txt"]);
    let id = &marks["walk.txt"];
    let mut client = Client::new(&fixture);
    let size = source.len();
    let line_breaks = |text: &str| text.bytes().filter(|&byte| byte == b'\n').count();
    for backward in [false, true] {
        let mut place = if backward {
            json!("end")
        } else {
            json!("start")
        };
        let mut cursor = if backward { size } else { 0 };
        let mut line = if backward { line_breaks(source) + 1 } else { 1 };
        let mut pages = Vec::new();
        loop {
            let reply = client.open(&pane, id, place);
            let window = &result(&reply)["text"];
            let start = window["start_byte"].as_u64().unwrap() as usize;
            let end = window["end_byte"].as_u64().unwrap() as usize;
            assert!(start < end, "the walk must advance at byte {cursor}");
            let content = window["content"].as_str().unwrap();
            if backward {
                assert_eq!(end, cursor);
                line -= line_breaks(content);
                cursor = start;
                place = json!({"before_byte":cursor});
            } else {
                assert_eq!(start, cursor);
                cursor = end;
                place = json!({"from_byte":cursor});
            }
            check_window(window, source, start, end, line);
            if !backward {
                line += line_breaks(content);
            }
            pages.push(content.to_owned());
            if cursor == if backward { 0 } else { size } {
                break;
            }
        }
        assert!(pages.len() >= 3);
        if backward {
            pages.reverse();
        }
        assert!(pages.concat() == source);
    }
}

#[test]
fn named_file_byte_places_follow_a_log_append_without_rereading_old_lines() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("growing.txt");
    let original = "existing\nolder\n";
    fs::write(&path, original).unwrap();
    let marks = listed(&fixture, &pane, &["growing.txt"]);
    let id = &marks["growing.txt"];
    let mut client = Client::new(&fixture);
    let before = client.open(&pane, id, json!("end"));
    let appended = "new\nnewest\n";
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(appended.as_bytes())
        .unwrap();
    let after = client.open(
        &pane,
        id,
        json!({"from_byte":result(&before)["text"]["end_byte"]}),
    );
    let source = format!("{original}{appended}");
    check_window(
        &result(&after)["text"],
        &source,
        original.len(),
        source.len(),
        3,
    );
    assert_ne!(
        result(&before)["file"]["version"],
        result(&after)["file"]["version"]
    );
}

#[test]
fn named_file_byte_places_preserve_legacy_open_replies() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("legacy.txt");
    let payload = "x".repeat(57);
    let source: String = (1..=20_000)
        .map(|line| format!("{line:05} {payload}\n"))
        .collect();
    fs::write(&path, &source).unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let marks = listed(&fixture, &pane, &["legacy.txt"]);
    let mut client = Client::new(&fixture);
    // Byte ranges captured from the legacy server for this fixture.
    for (place, start, end, first_line) in [
        (json!("start"), 0, 1_032_000, 1),
        (json!("end"), 248_000, 1_280_000, 3876),
        (json!({"line":18_123}), 1_147_008, 1_280_000, 17_923),
    ] {
        let reply = raw_reply(
            &mut client.ws,
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks["legacy.txt"],"place":place}),
        );
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        // The version is keyed per server. Every other wire byte is fixed.
        let version = result(&parsed)["file"]["version"].as_str().unwrap();
        let content = serde_json::to_string(&source[start..end]).unwrap();
        let more_before = start > 0;
        let more_after = end < source.len();
        let expected = format!(
            concat!(
                r#"{{"id":"named-file-test","result":{{"type":"pane_file","file":{{"#,
                r#""name":"legacy.txt","path":"~/legacy.txt","size":1280000,"modified_ms":1700000000000,"#,
                r#""version":"{}","kind":"text","media_type":"text/plain","exportable":true}},"#,
                r#""text":{{"content":{},"start_byte":{},"end_byte":{},"first_line":{},"#,
                r#""more_before":{},"more_after":{}}}}}}}"#
            ),
            version, content, start, end, first_line, more_before, more_after
        );
        assert!(reply == expected, "legacy {place} response changed");
    }
}
