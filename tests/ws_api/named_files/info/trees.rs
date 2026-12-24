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
