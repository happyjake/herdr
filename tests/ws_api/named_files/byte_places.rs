use super::*;
use std::os::unix::fs::MetadataExt as _;

fn check_window(window: &Value, source: &str, start: usize, end: usize, first_line: usize) {
    assert_eq!(window["start_byte"], start);
    assert_eq!(window["end_byte"], end);
    assert_eq!(window["first_line"], first_line);
    assert_eq!(window["more_before"], start > 0);
    assert_eq!(window["more_after"], end < source.len());
    assert!(source.is_char_boundary(start) && source.is_char_boundary(end));
    assert!(window["content"].as_str().unwrap().as_bytes() == &source.as_bytes()[start..end]);
}

#[test]
fn named_file_open_classifies_each_placed_window_by_its_own_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("late.md");
    let mut source = late_nul_markdown();
    let end = source.len();
    fs::write(&path, &source).unwrap();
    let marks = listed(&fixture, &pane, &["late.md"]);
    let mut client = Client::new(&fixture);
    let mut open = |preview, place| {
        client.both(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks["late.md"],"preview":preview,"place":place}),
        )
    };
    for preview in [1, 2] {
        let no_place = open(preview, Value::Null);
        assert_eq!(result(&no_place)["file"]["kind"], "other");
        assert!(result(&no_place).get("text").is_none());
        let first = open(preview, json!({"before_byte":1}));
        assert_eq!(result(&first)["file"]["kind"], "text");
        check_window(&result(&first)["text"], &source, 0, 1, 1);
        let tail = open(preview, json!({"from_byte":end}));
        assert_eq!(result(&tail)["file"]["kind"], "text");
        check_window(&result(&tail)["text"], &source, end, end, 1);
    }

    // Give the line selector enough context to start beyond the first line.
    let appended = format!("\n{}", "tail\n".repeat(201));
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(appended.as_bytes())
        .unwrap();
    source.push_str(&appended);
    let start = end + 1;
    for preview in [1, 2] {
        let line = open(preview, json!({"line":202}));
        let byte = open(preview, json!({"from_byte":start}));
        assert_eq!(line, byte);
        assert_eq!(result(&line)["file"]["kind"], "text");
        check_window(&result(&line)["text"], &source, start, source.len(), 2);
    }
}

#[test]
fn named_file_byte_places_without_a_character_boundary_return_other() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut source = late_nul_markdown().into_bytes();
    let run = source.len();
    source.extend_from_slice(b"\x80\x81\x82\x83tail");
    fs::write(fixture.home.join("late.md"), &source).unwrap();
    let marks = listed(&fixture, &pane, &["late.md"]);
    let mut client = Client::new(&fixture);
    let mut open = |preview, place| {
        client.both(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks["late.md"],"preview":preview,"place":place}),
        )
    };
    for preview in [1, 2] {
        let invalid_window = open(preview, json!({"from_byte":run - 1}));
        assert_eq!(result(&invalid_window)["file"]["kind"], "other");
        assert!(result(&invalid_window).get("text").is_none());
        for place in [json!({"from_byte":run}), json!({"before_byte":run + 3})] {
            assert_eq!(open(preview, place), invalid_window);
        }
    }
}

#[test]
fn named_file_byte_places_adjust_only_utf8_boundaries_and_clamp_at_eof() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let source = "one\r\ntw𐍈\nlast";
    fs::write(fixture.home.join("lines.txt"), source).unwrap();
    let marks = listed(&fixture, &pane, &["lines.txt"]);
    let id = &marks["lines.txt"];
    let mut client = Client::new(&fixture);
    let size = source.len();
    for (place, start, end, line) in [
        (json!({"from_byte":0}), 0, size, 1),
        (json!({"from_byte":2}), 2, size, 1),
        (json!({"from_byte":8}), 11, size, 2),
        (json!({"from_byte":9}), 11, size, 2),
        (json!({"from_byte":10}), 11, size, 2),
        (json!({"from_byte":size}), size, size, 3),
        (json!({"from_byte":u64::MAX}), size, size, 3),
        (json!({"before_byte":0}), 0, 0, 1),
        (json!({"before_byte":2}), 0, 2, 1),
        (json!({"before_byte":8}), 0, 7, 1),
        (json!({"before_byte":9}), 0, 7, 1),
        (json!({"before_byte":10}), 0, 7, 1),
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
    check_window(&result(&with_preview)["text"], source, 2, size, 1);
}

#[test]
fn named_file_byte_places_require_exactly_one_object_selector() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("lines.txt"), "one\ntwo\n").unwrap();
    let marks = listed(&fixture, &pane, &["lines.txt"]);
    let id = &marks["lines.txt"];
    let mut client = Client::new(&fixture);
    for place in [
        json!({"line":2,"from_byte":10}),
        json!({"line":2,"before_byte":10}),
        json!({"from_byte":10,"before_byte":20}),
        json!({"from_byte":-1,"before_byte":20}),
        json!({"line":null,"from_byte":10,"before_byte":20}),
    ] {
        assert_eq!(
            client.open(&pane, id, place)["error"]["code"],
            "invalid_params"
        );
    }
    for place in [
        json!({}),
        json!([1]),
        json!({"line":null}),
        json!({"from_byte":-1}),
        json!({"before_byte":1.5}),
    ] {
        assert_eq!(
            client.open(&pane, id, place)["error"]["code"],
            "invalid_request"
        );
    }
}

#[test]
fn named_file_byte_places_follow_level_two_text_classification() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let source = "ID3 plain text\nsecond line\n";
    fs::write(fixture.home.join("text.bin"), source).unwrap();
    let marks = listed(&fixture, &pane, &["text.bin"]);
    let mut client = Client::new(&fixture);
    for (place, start, end) in [
        (json!({"from_byte":4}), 4, source.len()),
        (json!({"before_byte":7}), 0, 7),
    ] {
        let mut params =
            json!({"pane_id":pane,"file_id":marks["text.bin"],"preview":1,"place":place});
        let legacy = client.both("pane.file.open", params.clone());
        params["preview"] = 2.into();
        let current = client.both("pane.file.open", params);
        assert_eq!(current, legacy);
        assert_eq!(result(&current)["file"]["kind"], "text");
        check_window(&result(&current)["text"], source, start, end, 1);
    }
}

#[test]
fn named_file_non_text_previews_ignore_places_and_reject_conflicting_selectors() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let png = images::png(1, 1, [50, 80, 130]);
    let files: &[(&str, &[u8], [&str; 2])] = &[
        (
            "track.bin",
            include_bytes!("fixtures/frame.mp3"),
            ["other", "audio"],
        ),
        (
            "aac.bin",
            include_bytes!("fixtures/audio.aac"),
            ["other", "audio"],
        ),
        (
            "clip.bin",
            include_bytes!("fixtures/video.mp4"),
            ["other", "video"],
        ),
        ("picture.bin", &png, ["image", "image"]),
        ("diagram.svg", b"<svg/>", ["svg", "svg"]),
        (
            "document.pdf",
            include_bytes!("fixtures/blank.pdf"),
            ["other", "pdf"],
        ),
        ("unknown.bin", b"\0\x01\0", ["other", "other"]),
        ("notes.txt", b"fixture\n", ["text", "text"]),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|(name, ..)| *name).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, _, kinds) in files {
        for (level, kind) in [1, 2].into_iter().zip(kinds) {
            let mut params = json!({"pane_id":pane,"file_id":marks[*name],"preview":level});
            let preview = client.both("pane.file.open", params.clone());
            assert_eq!(
                result(&preview)["file"]["kind"],
                *kind,
                "{name} level {level}"
            );

            params["place"] = json!({"line":12,"from_byte":1});
            let malformed = client.both("pane.file.open", params.clone());
            assert_eq!(
                malformed["error"]["code"], "invalid_params",
                "{name} level {level}"
            );

            if *kind != "text" {
                for place in [
                    json!({"line":12}),
                    json!({"from_byte":1}),
                    json!({"before_byte":1}),
                ] {
                    params["place"] = place.clone();
                    let reply = client.both("pane.file.open", params.clone());
                    assert!(
                        reply == preview,
                        "{name} level {level} with {place} changed the reply"
                    );
                }
            }
        }
    }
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
    check_walks(&source, false);
}

#[test]
fn named_file_byte_places_walk_through_a_long_unicode_line() {
    let source = format!("header\r\n{}\r\nlast🙂", "𐍈é€".repeat(420_000));
    check_walks(&source, false);
}

#[test]
fn named_file_byte_places_walk_a_single_line_across_cache_eviction() {
    check_walks(&"x".repeat(3 * 1024 * 1024), true);
}

fn check_walks(source: &str, evict: bool) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("walk.txt"), source).unwrap();
    let mut names = vec!["walk.txt".to_owned()];
    if evict {
        for index in 0..16 {
            let name = format!("decoy-{index}.txt");
            fs::write(fixture.home.join(&name), "decoy\n").unwrap();
            names.push(name);
        }
    }
    let marks = listed(
        &fixture,
        &pane,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    );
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
            for edge in [start, end] {
                assert_ne!(
                    source.as_bytes().get(edge.wrapping_sub(1)..=edge),
                    Some(&b"\r\n"[..])
                );
            }
            if !backward {
                line += line_breaks(content);
            }
            pages.push(content.to_owned());
            if cursor == if backward { 0 } else { size } {
                break;
            }
            for name in &names[1..] {
                let reply = fixture.request(
                    "pane.file.open",
                    json!({"pane_id":pane,"file_id":marks[name]}),
                );
                assert_eq!(result(&reply)["text"]["content"], "decoy\n");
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
fn named_file_byte_places_answer_the_same_after_a_rewrite_or_cold_open() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("rewrite.txt");
    fs::write(&path, "abc").unwrap();
    let marks = listed(&fixture, &pane, &["rewrite.txt"]);
    let mut client = Client::new(&fixture);
    let old = client.open(&pane, &marks["rewrite.txt"], json!("end"));
    assert_eq!(result(&old)["text"]["end_byte"], 3);
    let inode = fs::metadata(&path).unwrap().ino();
    let source = "012345\nok\n";
    fs::write(&path, source).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    let place = json!({"from_byte":3});
    let warm = client.open(&pane, &marks["rewrite.txt"], place.clone());

    let cold_fixture = NamedFileServer::start();
    let cold_pane = cold_fixture.pane();
    fs::write(cold_fixture.home.join("rewrite.txt"), source).unwrap();
    let cold_marks = listed(&cold_fixture, &cold_pane, &["rewrite.txt"]);
    let cold = Client::new(&cold_fixture).open(&cold_pane, &cold_marks["rewrite.txt"], place);
    assert_eq!(result(&warm)["text"], result(&cold)["text"]);
    check_window(&result(&warm)["text"], source, 3, source.len(), 1);
}

#[test]
fn named_file_byte_places_are_independent_of_other_panes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let other = fixture.pane();
    let source = "x".repeat(3 * 1024 * 1024);
    for name in ["walk.txt", "seed.txt"] {
        fs::write(fixture.home.join(name), &source).unwrap();
    }
    let marks = listed(&fixture, &pane, &["walk.txt", "seed.txt"]);
    let other_marks = listed(&fixture, &other, &["walk.txt"]);
    let mut client = Client::new(&fixture);
    let seed = client.open(&pane, &marks["seed.txt"], json!("start"));
    let byte = result(&seed)["text"]["end_byte"].as_u64().unwrap();
    let place = json!({"from_byte":byte});
    let before = client.open(&pane, &marks["walk.txt"], place.clone());
    let peer = Client::new(&fixture).open(&other, &other_marks["walk.txt"], json!("start"));
    assert_eq!(result(&peer)["text"]["end_byte"], byte);
    let after = client.open(&pane, &marks["walk.txt"], place);
    assert!(
        before == after,
        "another pane changed the window at byte {byte}"
    );
    assert_eq!(result(&after)["text"]["start_byte"], byte);
    assert_eq!(result(&after)["text"]["first_line"], 1);
}

#[test]
fn named_file_byte_places_keep_the_lf_of_a_crlf_completed_by_append() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("split.txt");
    fs::write(&path, "one\r").unwrap();
    let marks = listed(&fixture, &pane, &["split.txt"]);
    let mut client = Client::new(&fixture);
    let before = client.open(&pane, &marks["split.txt"], json!("end"));
    check_window(&result(&before)["text"], "one\r", 0, 4, 1);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\ntwo\n")
        .unwrap();
    let after = client.open(
        &pane,
        &marks["split.txt"],
        json!({"from_byte":result(&before)["text"]["end_byte"]}),
    );
    check_window(&result(&after)["text"], "one\r\ntwo\n", 4, 9, 1);
    assert_eq!(result(&after)["text"]["content"], "\ntwo\n");
}

#[test]
fn named_file_byte_places_report_the_line_containing_an_interior_offset() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let source = "a\nb\nc\nd\ne\nf\nseventh\neighth\n";
    fs::write(fixture.home.join("lines.txt"), source).unwrap();
    let marks = listed(&fixture, &pane, &["lines.txt"]);
    let reply = Client::new(&fixture).open(&pane, &marks["lines.txt"], json!({"from_byte":15}));
    check_window(&result(&reply)["text"], source, 15, source.len(), 7);
}

#[test]
fn named_file_byte_places_refresh_checkpoints_after_an_in_place_rewrite() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("counts.txt");
    let tail = "z".repeat(1_100_000);
    fs::write(&path, format!("{}{tail}", "a\n".repeat(32_768))).unwrap();
    let inode = fs::metadata(&path).unwrap().ino();
    let marks = listed(&fixture, &pane, &["counts.txt"]);
    let mut client = Client::new(&fixture);
    let before = client.open(&pane, &marks["counts.txt"], json!("end"));
    assert!(result(&before)["text"]["start_byte"].as_u64().unwrap() > 65_536);
    assert_eq!(result(&before)["text"]["first_line"], 32_769);
    // The rewrite grows the file and leaves the bytes at the old tail intact.
    fs::write(&path, format!("{}\n{tail}z", "x".repeat(65_535))).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    let after = client.open(&pane, &marks["counts.txt"], json!("end"));
    assert_ne!(
        result(&before)["file"]["version"],
        result(&after)["file"]["version"]
    );
    assert_eq!(result(&after)["text"]["first_line"], 2);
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
