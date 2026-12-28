//! YAML, TOML and XML: text files whose format an open names without a parse.

use super::*;

const BOMB_LEVELS: usize = 10;

fn text_fixture(path: &str) -> Vec<u8> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    fs::read(root.join(path)).unwrap()
}

fn bomb() -> String {
    let mut text = "a0: &a0 [lol, lol, lol, lol, lol, lol, lol, lol, lol]\n".to_owned();
    for level in 1..BOMB_LEVELS {
        let aliases = vec![format!("*a{}", level - 1); 9].join(", ");
        text.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
    }
    text
}

fn open(fixture: &NamedFileServer, pane: &str, id: &str) -> Value {
    open_at(&socket(fixture), pane, id)
}

fn open_at(socket: &Path, pane: &str, id: &str) -> Value {
    slow_request(
        socket,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info"]}),
    )
}

#[test]
fn named_file_open_names_a_text_format_by_its_name_and_first_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let svg = "<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n";
    let mut over = "- a\n".repeat(256 * 1024);
    over.push_str("- b\n");
    let files: Vec<(&str, Vec<u8>, Option<&str>)> = vec![
        (
            "compose.yaml",
            text_fixture("yaml/compose.yaml"),
            Some("yaml"),
        ),
        (
            "documents.yml",
            text_fixture("yaml/documents.yml"),
            Some("yaml"),
        ),
        (
            "config.toml",
            text_fixture("toml/config.toml"),
            Some("toml"),
        ),
        ("config.xml", text_fixture("xml/config.xml"), Some("xml")),
        ("broken.yaml", b"a: 1\na: 2\n".to_vec(), Some("yaml")),
        ("broken.toml", b"just words\n".to_vec(), Some("toml")),
        ("broken.xml", b"<a><b></a>\n".to_vec(), Some("xml")),
        ("bomb.yaml", bomb().into_bytes(), Some("yaml")),
        (
            "deep.yaml",
            ("[".repeat(200) + &"]".repeat(200)).into_bytes(),
            Some("yaml"),
        ),
        ("over.yaml", over.into_bytes(), None),
        ("picture.xml", svg.as_bytes().to_vec(), None),
        ("notes.txt", b"a: 1\n".to_vec(), None),
    ];
    for (name, bytes, _) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|(name, ..)| *name).collect();
    let marks = listed_here(&fixture, &pane, &names);
    let info = |name: &str| {
        let id = &marks[name];
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        slow_request(&socket(&fixture), "pane.file.info", params)
    };
    // A reply as long as `over.yaml`'s is slow to read on the test's socket.
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    for (name, bytes, format) in &files {
        let params = json!({"pane_id":pane,"file_id":marks[*name],"preview":2,"accept":["info"]});
        let reply = raw_reply(&mut ws, "pane.file.open", params);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        let file = &result(&reply)["file"];
        assert_eq!(
            file.get("format").and_then(Value::as_str),
            *format,
            "{name}"
        );
        assert_eq!(file.get("info_first"), None, "{name}");
        let kind = if *name == "picture.xml" {
            "svg"
        } else {
            "text"
        };
        assert_eq!(file["kind"], kind, "{name}");
        let shown = reply["result"]["text"]["content"].as_str().unwrap();
        assert!(
            !shown.is_empty() && bytes.starts_with(shown.as_bytes()),
            "{name}"
        );
        assert_eq!(helpers(&fixture), [0_u32; 0], "{name}");
        // Without the word the reply says nothing of it.
        let params = json!({"pane_id":pane,"file_id":marks[*name],"preview":2});
        let plain = raw_reply(&mut ws, "pane.file.open", params);
        let plain: Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(result(&plain)["file"].get("format"), None, "{name}");
    }

    for name in ["compose.yaml", "documents.yml", "config.toml", "config.xml"] {
        let folder = name.rsplit('.').next().unwrap().replace("yml", "yaml");
        let mut expected: Value =
            serde_json::from_slice(&text_fixture(&format!("{folder}/{name}.json"))).unwrap();
        expected["type"] = "pane_file_info".into();
        assert_eq!(info(name)["result"], expected, "{name}");
    }
    for (name, refusal) in [
        ("broken.yaml", "info_malformed"),
        ("broken.toml", "info_malformed"),
        ("broken.xml", "info_malformed"),
        ("bomb.yaml", "info_too_large"),
        ("deep.yaml", "info_too_large"),
        ("over.yaml", "info_unavailable"),
        ("picture.xml", "info_unavailable"),
        ("notes.txt", "info_unavailable"),
    ] {
        assert_eq!(code(&info(name)), refusal, "{name}");
        let next = fixture.request("ping", json!({}));
        assert_eq!(next["result"]["type"], "pong", "{name}");
    }

    // A file that was fine at its open and is not any more.
    let id = &marks["config.toml"];
    let stale = info_params(&pane, id, &version(&fixture, &pane, id));
    fs::write(fixture.home.join("config.toml"), "a = [1, 2\n").unwrap();
    assert_eq!(
        code(&fixture.request("pane.file.info", stale)),
        "file_changed"
    );
    assert_eq!(code(&info("config.toml")), "info_malformed");
    let reply = open(&fixture, &pane, id);
    assert_eq!(result(&reply)["text"]["content"], "a = [1, 2\n");
    assert_eq!(result(&reply)["file"]["format"], "toml");

    // Text in its first bytes, and not in the rest of what the open reads.
    let binary = "a: ".to_owned() + &"x".repeat(9000) + "\0";
    fs::write(fixture.home.join("compose.yaml"), binary).unwrap();
    let reply = open(&fixture, &pane, &marks["compose.yaml"]);
    assert_eq!(result(&reply)["file"]["kind"], "other");
    assert_eq!(result(&reply)["file"].get("format"), None);
}

/// Files of each text format, whole and damaged.
const TEXTS: [(&str, &str, &str); 6] = [
    ("a.yaml", "a: 1\n", "yaml"),
    ("b.toml", "a = 1\n", "toml"),
    ("c.xml", "<a/>\n", "xml"),
    ("broken.yaml", "a: [\n", "yaml"),
    ("broken.toml", "words\n", "toml"),
    ("broken.xml", "<a>\n", "xml"),
];

#[cfg(debug_assertions)]
#[test]
fn named_file_open_of_a_text_format_starts_no_helper() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    // Long enough that a helper on one of them cannot be missed.
    let files = [
        ("long.yaml", "- a: 1\n".repeat(140_000), "yaml"),
        (
            "long.toml",
            format!("a = [{}]", "1,".repeat(500_000)),
            "toml",
        ),
        (
            "long.xml",
            format!("<a>{}</a>", "<b/>".repeat(250_000)),
            "xml",
        ),
    ];
    for (name, text, _) in &files {
        fs::write(fixture.home.join(name), text).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &["long.yaml", "long.toml", "long.xml"]);
    let ws_addr = fixture.server.as_ref().unwrap().ws_addr;
    for (name, _, format) in &files {
        let id = &marks[*name];
        let open = json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info"]});
        let reply = thread::scope(|scope| {
            let request = scope.spawn(|| {
                let mut ws = WsClient::connect(ws_addr, TEST_TOKEN);
                let reply = raw_reply(&mut ws, "pane.file.open", open);
                // Time for one that the open would leave behind.
                thread::sleep(Duration::from_millis(300));
                reply
            });
            while !request.is_finished() {
                assert_eq!(helpers(&fixture), [0_u32; 0], "{name}");
            }
            request.join().unwrap()
        });
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(result(&reply)["file"]["format"], *format, "{name}");

        // Its info does start one, and that one is seen.
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        thread::scope(|scope| {
            let request = scope.spawn(|| {
                let mut ws = WsClient::connect(ws_addr, TEST_TOKEN);
                raw_reply(&mut ws, "pane.file.info", params)
            });
            wait_for_helpers(&fixture, 1);
            request.join().unwrap();
        });
    }
}

#[cfg(debug_assertions)]
#[test]
fn named_file_open_of_a_text_format_waits_for_no_helper() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let sleepers = ["slow-0", "slow-1"];
    for name in sleepers {
        fs::write(fixture.home.join(name), "\0herdr-test:sleep\n").unwrap();
    }
    for (name, text, _) in TEXTS {
        fs::write(fixture.home.join(name), text).unwrap();
    }
    let mut tar = Vec::new();
    for (name, text, _) in TEXTS {
        fixtures::tar_entry(&mut tar, name.as_bytes(), b'0', text.as_bytes());
    }
    tar.extend([0; 1024]);
    fs::write(fixture.home.join("texts.tar"), tar).unwrap();
    let names: Vec<_> = sleepers
        .into_iter()
        .chain(TEXTS.map(|(name, ..)| name))
        .chain(["texts.tar"])
        .collect();
    let marks = listed_here(&fixture, &pane, &names);
    let socket = socket(&fixture);
    let tar = &marks["texts.tar"];
    let params = info_params(&pane, tar, &version(&fixture, &pane, tar));
    let listing = fixture.request("pane.file.entries", params);
    let inside = |name: &str| {
        let mut entries = listing["result"]["entries"].as_array().unwrap().iter();
        let entry = entries.find(|entry| entry["name"] == name).unwrap();
        entry["id"].as_str().unwrap()
    };
    // Taking an entry out of its archive does need a helper, once.
    for (name, ..) in TEXTS {
        open(&fixture, &pane, inside(name));
    }
    thread::scope(|scope| {
        let asleep = sleepers.map(|name| {
            let id = &marks[name];
            let params = info_params(&pane, id, &version(&fixture, &pane, id));
            let socket = &socket;
            scope.spawn(move || slow_request(socket, "pane.file.info", params))
        });
        wait_for_helpers(&fixture, 2);
        let running = helpers(&fixture);
        for (name, text, format) in TEXTS {
            let reply = open(&fixture, &pane, &marks[name]);
            assert_eq!(result(&reply)["file"]["format"], format, "{name}");
            assert_eq!(result(&reply)["text"]["content"], text, "{name}");
            let reply = open(&fixture, &pane, inside(name));
            assert_eq!(result(&reply)["file"]["format"], format, "{name}");
            assert_eq!(result(&reply)["text"]["content"], text, "{name}");
        }
        // The same two still hold both turns, so no open had one.
        assert_eq!(helpers(&fixture), running);
        for request in asleep {
            assert_eq!(code(&request.join().unwrap()), "info_timeout");
        }
    });
}

#[test]
fn named_file_open_names_no_text_format_for_a_file_that_is_no_text() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names = ["cut.yaml", "cut.toml", "cut.xml"];
    for name in names {
        // The whole file, and it ends inside a character.
        fs::write(fixture.home.join(name), b"<a>\xe4\xbd\xa0\xe5\xa5").unwrap();
    }
    let marks = listed_here(&fixture, &pane, &names);
    for name in names {
        let id = &marks[name];
        let reply = open(&fixture, &pane, id);
        assert_eq!(result(&reply)["file"]["kind"], "other", "{name}");
        assert_eq!(result(&reply)["file"].get("format"), None, "{name}");
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        let info = fixture.request("pane.file.info", params);
        assert_eq!(code(&info), "info_unavailable", "{name}");
    }
}

#[test]
fn named_file_tree_cache_keeps_only_requested_forms() {
    let _lock = test_lock();
    let (fixture, program) = server_with_own_program();
    let pane = fixture.pane();
    let pong = fixture.request("ping", json!({}));
    assert_eq!(
        pong["result"]["capabilities"]["named_files"]["info_tree_text"],
        true
    );

    let names = ["value-first.yaml", "text-first.xml"];
    fs::write(
        fixture.home.join(names[0]),
        "z: {y: 1.2300, b: -0}\na: true\n",
    )
    .unwrap();
    fs::write(
        fixture.home.join(names[1]),
        r#"<root z="1" a="2">first<z><y/><b/></z><a/><z/>last</root>"#,
    )
    .unwrap();
    let marks = listed_here(&fixture, &pane, &names);
    let ask = |name: &str, text: Option<bool>| {
        let id = &marks[name];
        let mut params = info_params(&pane, id, &version(&fixture, &pane, id));
        if let Some(text) = text {
            params["tree_text"] = text.into();
        }
        fixture.request("pane.file.info", params)
    };
    let legacy = ask(names[0], None);
    assert_eq!(
        legacy["result"]["parts"][0],
        json!({"type":"tree","value":{"a":true,"z":{"b":0,"y":1.23}}})
    );
    let xml = ask(names[1], Some(true));
    assert_eq!(
        xml["result"]["parts"][0],
        json!({"type":"tree","text":r##"{"root":{"@z":"1","@a":"2","#text":["first","last"],"z":[{"y":null,"b":null},null],"a":null}}"##})
    );

    let update = program.with_extension("new");
    fs::copy("/bin/cat", &update).unwrap();
    fs::rename(update, program).unwrap();
    assert_eq!(ask(names[0], Some(false)), legacy);
    assert_eq!(ask(names[1], Some(true)), xml);
    assert_eq!(code(&ask(names[0], Some(true))), "helper_unavailable");
    assert_eq!(code(&ask(names[1], None)), "helper_unavailable");
}

#[test]
fn named_file_tree_text_keeps_repeated_plist_keys_in_place() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let xml = concat!(
        "<plist><dict><key>z</key><array><dict>",
        "<key>z</key><real>1.50</real><key>a</key><integer>-0</integer>",
        "</dict></array><key>a</key><integer>2</integer><key>z</key><integer>3</integer>",
        "</dict></plist>"
    );
    let objects: &[&[u8]] = &[
        &[0xd3, 1, 2, 1, 3, 4, 5],
        b"\x51z",
        b"\x51a",
        &[0xa1, 6],
        &[0x10, 2],
        &[0x10, 3],
        &[0xd2, 1, 2, 7, 8],
        &[0x10, 5],
        &[0x10, 6],
    ];
    let mut binary = b"bplist00".to_vec();
    let mut offsets = Vec::new();
    for object in objects {
        offsets.push(u8::try_from(binary.len()).unwrap());
        binary.extend_from_slice(object);
    }
    let table_at = binary.len() as u64;
    binary.extend(offsets);
    binary.extend([0, 0, 0, 0, 0, 0, 1, 1]);
    for number in [objects.len() as u64, 0, table_at] {
        binary.extend(number.to_be_bytes());
    }
    let files = [
        (
            "tree.plist",
            xml.as_bytes(),
            r#"{"z":[{"z":1.50,"a":-0}],"a":2,"z":3}"#,
        ),
        (
            "binary.plist",
            binary.as_slice(),
            r#"{"z":[{"z":5,"a":6}],"a":2,"z":3}"#,
        ),
        (
            "tree.toml",
            b"[zed.nested]\nz = 1.50\na = 3\n[alpha]\nx = true\n[zed]\nz = 2\n",
            r#"{"zed":{"nested":{"z":1.50,"a":3},"z":2},"alpha":{"x":true}}"#,
        ),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, ..)| name));
    for (name, _, text) in files {
        let id = &marks[name];
        let mut params = info_params(&pane, id, &version(&fixture, &pane, id));
        let legacy = fixture.request("pane.file.info", params.clone());
        assert_eq!(
            legacy["result"]["parts"][0],
            json!({"type":"tree","value":serde_json::from_str::<Value>(text).unwrap()}),
            "{name}"
        );
        params["tree_text"] = true.into();
        let reply = fixture.request("pane.file.info", params);
        assert_eq!(
            reply["result"]["parts"][0],
            json!({"type":"tree","text":text}),
            "{name}"
        );
    }
}

#[test]
fn named_file_tree_text_fits_after_outer_json_escaping() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let item = r#""\"#.repeat(175);
    let text = format!("- '{item}'\n").repeat(1200);
    let name = "large.yaml";
    let short = "short-spelling.yaml";
    fs::write(fixture.home.join(name), text).unwrap();
    fs::write(fixture.home.join(short), "- 1e8\n".repeat(150_000)).unwrap();
    let marks = listed_here(&fixture, &pane, &[name, short]);
    let id = &marks[name];
    let mut params = info_params(&pane, id, &version(&fixture, &pane, id));
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let raw = raw_reply(&mut ws, "pane.file.info", params.clone());
    let reply: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        reply["result"]["parts"][0]["value"]
            .as_array()
            .unwrap()
            .len(),
        1200
    );
    assert_eq!(reply["result"]["parts"][0].get("cut"), None);

    params["tree_text"] = true.into();
    let raw = raw_reply(&mut ws, "pane.file.info", params);
    assert!((900_000..=1_000_000).contains(&raw.len()), "{}", raw.len());
    let reply: Value = serde_json::from_str(&raw).unwrap();
    let part = &reply["result"]["parts"][0];
    assert_eq!(part["cut"], true);
    let values: Vec<String> = serde_json::from_str(part["text"].as_str().unwrap()).unwrap();
    assert!((600..1200).contains(&values.len()), "{}", values.len());
    assert!(values.iter().all(|value| *value == item));

    // The inverse case is a spelling that takes less room than its value.
    let id = &marks[short];
    let mut params = info_params(&pane, id, &version(&fixture, &pane, id));
    let legacy = ws.request(&request("pane.file.info", params.clone()));
    assert_eq!(legacy["result"]["parts"][0]["cut"], true);
    params["tree_text"] = true.into();
    let ordered = ws.request(&request("pane.file.info", params));
    let part = &ordered["result"]["parts"][0];
    assert_eq!(part.get("cut"), None);
    let whole = format!("[{}1e8]", "1e8,".repeat(149_999));
    assert!(part["text"].as_str() == Some(&whole));
}

#[test]
fn named_file_malformed_tree_reports_character_locations_without_source_text() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        (
            "bad.yaml",
            r#"{MARKER_KEY: "éMARKER_VALUE", MARKER_KEY: 2}"#,
            1,
            Some(31),
        ),
        (
            "bad.toml",
            "other = [\"éMARKER_VALUE\", MARKER_KEY]\n",
            1,
            Some(27),
        ),
        (
            "duplicate.toml",
            "MARKER_KEY = \"MARKER_VALUE\"\nMARKER_KEY = 2\n",
            2,
            None,
        ),
        (
            "bad.xml",
            "<MARKER_KEY>éMARKER_VALUE</MARKER_END>",
            1,
            Some(26),
        ),
        (
            "bad.plist",
            "<plist>\n<string>éMARKER_VALUE</MARKER_KEY>\n</plist>",
            2,
            Some(22),
        ),
        ("binary.plist", "bplist00", 0, None),
    ];
    for (name, text, ..) in files {
        fs::write(fixture.home.join(name), text).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, ..)| name));
    for (name, _, line, column) in files {
        let id = &marks[name];
        let mut params = info_params(&pane, id, &version(&fixture, &pane, id));
        let legacy = fixture.request("pane.file.info", params.clone());
        params["tree_text"] = true.into();
        let ordered = fixture.request("pane.file.info", params);
        assert_eq!(legacy["error"], ordered["error"], "{name}");
        assert_eq!(code(&ordered), "info_malformed", "{name}");
        let error = &ordered["error"];
        assert!(!error.to_string().contains("MARKER_"), "{name}: {error}");
        if line == 0 {
            assert!(error.get("data").is_none(), "{error}");
            continue;
        }
        let data = &error["data"];
        assert_eq!(data["line"], line, "{name}: {data}");
        if let Some(column) = column {
            assert_eq!(data["column"], column, "{name}: {data}");
        }
        let reason = data["reason"].as_str().unwrap();
        assert!(
            reason.starts_with(|ch: char| ch.is_ascii_lowercase()),
            "{name}: {data}"
        );
        assert!(
            reason.chars().count() <= 160 && !reason.ends_with('.'),
            "{name}: {data}"
        );
    }
}

fn ask_tree(fixture: &NamedFileServer, pane: &str, id: &str, tree_text: bool) -> Value {
    let mut params = info_params(pane, id, &version(fixture, pane, id));
    params["tree_text"] = tree_text.into();
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    ws.request(&request("pane.file.info", params))
}

#[test]
fn named_file_tree_forms_have_independent_alias_limits() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let short = format!("n: &id [{}0]\nc: *id\nd: *id\n", "1e8,".repeat(40_000));
    let long = format!(
        "n: &outer [&inner [{}0]]\n",
        "1.0000000000000001,".repeat(30_000)
    );
    fs::write(fixture.home.join("short.yaml"), short).unwrap();
    fs::write(fixture.home.join("long.yaml"), long).unwrap();
    let marks = listed_here(&fixture, &pane, &["short.yaml", "long.yaml"]);
    for (name, refused_text) in [("short.yaml", false), ("long.yaml", true)] {
        let id = &marks[name];
        let refused = ask_tree(&fixture, &pane, id, refused_text);
        assert_eq!(refused["error"]["code"], "info_too_large", "{name}");
        let reply = ask_tree(&fixture, &pane, id, !refused_text);
        let part = &reply["result"]["parts"][0];
        assert_eq!(part["type"], "tree", "{name}");
        assert_eq!(part.get("cut"), None, "{name}");
    }
}

#[test]
fn named_file_tree_text_preserves_yaml_alias_and_mapping_key_spellings() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    for (name, text) in [
        (
            "keys.yaml",
            "n: &id 1.0000000000000001\n*id : ok\n? {z: 2, a: 1}\n: map\n",
        ),
        (
            "duplicate.yaml",
            "n: &id 1.0000000000000001\n*id : alias\n1.0000000000000001: direct\n",
        ),
    ] {
        fs::write(fixture.home.join(name), text).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &["keys.yaml", "duplicate.yaml"]);
    let reply = ask_tree(&fixture, &pane, &marks["keys.yaml"], true);
    assert_eq!(
        reply["result"]["parts"][0]["text"],
        r#"{"n":1.0000000000000001,"1.0000000000000001":"ok","{\"z\":2,\"a\":1}":"map"}"#
    );
    let duplicate = ask_tree(&fixture, &pane, &marks["duplicate.yaml"], true);
    assert_eq!(duplicate["error"]["code"], "info_malformed");
}

#[test]
fn named_file_tree_text_rejects_equivalent_yaml_keys() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("array.yaml", "? [1.50]\n: first\n? [1.5]\n: second\n"),
        (
            "map.yaml",
            "? {z: 1.50, a: 2.0}\n: first\n? {a: 2.00, z: 1.5}\n: second\n",
        ),
    ];
    for (name, source) in files {
        fs::write(fixture.home.join(name), source).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, _)| name));
    for (name, _) in files {
        for tree_text in [false, true] {
            let reply = ask_tree(&fixture, &pane, &marks[name], tree_text);
            assert_eq!(
                code(&reply),
                "info_malformed",
                "{name} tree_text={tree_text}"
            );
        }
    }
}

#[test]
fn named_file_tree_drops_an_incomplete_yaml_key() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let text = format!(
        "? {{}}\n: 0\npadding: '{}'\n? {{z: 1}}\n: 2\n",
        "x".repeat(998_970)
    );
    let name = "cut-key.yaml";
    fs::write(fixture.home.join(name), text).unwrap();
    let marks = listed_here(&fixture, &pane, &[name]);
    let reply = ask_tree(&fixture, &pane, &marks[name], false);
    let part = &reply["result"]["parts"][0];
    assert_eq!(part["cut"], true, "{}", reply["error"]);
    assert_eq!(part["value"]["{}"], 0);
}

#[test]
fn named_file_tree_text_uses_the_last_byte_for_a_complete_tree() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let value = "x".repeat(998_988);
    let name = "full.xml";
    fs::write(fixture.home.join(name), format!("<a>{value}</a>")).unwrap();
    let marks = listed_here(&fixture, &pane, &[name]);
    let reply = ask_tree(&fixture, &pane, &marks[name], true);
    let part = &reply["result"]["parts"][0];
    assert_eq!(part.get("cut"), None);
    assert!(part["text"].as_str() == Some(&format!(r#"{{"a":"{value}"}}"#)));
}

#[test]
fn named_file_tree_text_charges_only_separators_between_items() {
    const ITEMS: usize = 130_000;
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let xml = format!(
        "<plist><array>{}</array></plist>",
        "<array><string/></array>".repeat(ITEMS)
    );
    // The outer array points to an array whose only member is an empty string.
    let mut binary = b"bplist00\xaf\x12".to_vec();
    binary.extend((ITEMS as u32).to_be_bytes());
    binary.extend(std::iter::repeat_n(1, ITEMS));
    let inner = binary.len() as u32;
    binary.extend([0xa1, 2, 0x50]);
    let table = binary.len() as u64;
    for offset in [8, inner, inner + 2] {
        binary.extend(offset.to_be_bytes());
    }
    binary.extend([0, 0, 0, 0, 0, 0, 4, 1]);
    for field in [3, 0, table] {
        binary.extend(field.to_be_bytes());
    }
    let yaml = "- [\"\"]\n".repeat(ITEMS);
    let files = [
        ("full.yaml", yaml.as_bytes()),
        ("xml.plist", xml.as_bytes()),
        ("binary.plist", binary.as_slice()),
    ];
    for (name, source) in files {
        fs::write(fixture.home.join(name), source).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, _)| name));
    let expected = format!(r#"[{}[""]]"#, r#"[""],"#.repeat(ITEMS - 1));
    let mut cut = Vec::new();
    for (name, _) in files {
        let reply = ask_tree(&fixture, &pane, &marks[name], true);
        let part = &reply["result"]["parts"][0];
        if part.get("cut").is_some() || part["text"].as_str() != Some(&expected) {
            let items: Vec<Vec<String>> =
                serde_json::from_str(part["text"].as_str().unwrap()).unwrap();
            cut.push((name, items.len()));
        }
    }
    assert!(cut.is_empty(), "expected {ITEMS} entries, got {cut:?}");
}

#[test]
fn named_file_plist_reader_stops_at_the_size_limit() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let name = "cut.plist";
    let text = format!(
        "<plist><array><string>{}</string><unused/></array></plist>",
        "x".repeat(1_050_000)
    );
    fs::write(fixture.home.join(name), text).unwrap();
    let marks = listed_here(&fixture, &pane, &[name]);
    for tree_text in [false, true] {
        let reply = ask_tree(&fixture, &pane, &marks[name], tree_text);
        assert_eq!(
            reply["result"]["parts"][0]["cut"], true,
            "{}",
            reply["error"]
        );
    }
}

#[test]
fn named_file_malformed_tree_points_to_the_offending_character() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let nul = format!("\u{feff}key: {}\0", "é".repeat(8192));
    let files = [
        ("tab.yaml", "root:\n  z: ok\n \tfoo: bad\n", 3, 2),
        ("list-tab.yaml", "list:\n\t- item\n", 2, 1),
        ("attribute.xml", "<a\n z=\"q\"\n foo=unquoted/>", 3, 6),
        ("stray.xml", "<a/>\r\nMARKER", 2, 1),
        ("stray.plist", "<plist><string/></plist>\r\nMARKER", 2, 1),
        ("nul.yaml", nul.as_str(), 1, 8198),
    ];
    for (name, text, ..) in files {
        fs::write(fixture.home.join(name), text).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, ..)| name));
    for (name, _, line, column) in files {
        let reply = ask_tree(&fixture, &pane, &marks[name], true);
        assert_eq!(reply["error"]["code"], "info_malformed", "{name}");
        let data = &reply["error"]["data"];
        assert_eq!(data["line"], line, "{name}: {data}");
        assert_eq!(data["column"], column, "{name}: {data}");
    }
}

#[test]
fn named_file_malformed_tree_explains_duplicate_toml_definitions_and_stray_cdata() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        (
            "table.toml",
            "[MARKER_TABLE]\nx=1\n[MARKER_TABLE]\ny=2\n",
            "this table is already defined",
        ),
        (
            "key.toml",
            "MARKER_KEY=1\nMARKER_KEY=2\n",
            "this key is already defined",
        ),
        (
            "cdata.xml",
            "<a/>\n<![CDATA[MARKER_VALUE]]>",
            "cdata must be inside the root element",
        ),
    ];
    for (name, text, _) in files {
        fs::write(fixture.home.join(name), text).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, ..)| name));
    for (name, _, reason) in files {
        let reply = ask_tree(&fixture, &pane, &marks[name], false);
        assert_eq!(reply["error"]["code"], "info_malformed", "{name}");
        assert_eq!(reply["error"]["data"]["reason"], reason, "{name}");
    }
}
