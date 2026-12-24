use super::*;

fn plist_fixture(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/plist");
    fs::read(folder.join(name)).unwrap()
}

#[test]
fn named_property_lists_give_one_tree_and_keep_their_kinds() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let xml = plist_fixture("Info-xml.plist");
    let files: [(&str, &[u8]); 4] = [
        ("binary.plist", &plist_fixture("Info.plist")),
        ("source.plist", &xml),
        ("words.plist", b"{ old = style; }\n"),
        ("bytes.plist", b"\0\x01\x02\x03"),
    ];
    for (name, bytes) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, _)| name));
    let open = |name: &str| {
        fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks[name],"preview":2,"accept":["info"]}),
        )
    };
    for (name, kind, format) in [
        ("binary.plist", "other", json!("plist")),
        ("source.plist", "text", json!("plist")),
        ("words.plist", "text", Value::Null),
        ("bytes.plist", "other", Value::Null),
    ] {
        let reply = open(name);
        let file = &result(&reply)["file"];
        assert_eq!(file["kind"], kind, "{name}");
        assert_eq!(file["format"], format, "{name}");
        assert_eq!(file["info_first"], Value::Null, "{name}");
    }
    let source = open("source.plist");
    assert_eq!(
        result(&source)["text"]["content"].as_str().unwrap(),
        std::str::from_utf8(&xml).unwrap()
    );

    let info = |name: &str| {
        let id = &marks[name];
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        fixture.request("pane.file.info", params)
    };
    let expected: Value = serde_json::from_slice(&plist_fixture("Info.plist.json")).unwrap();
    for name in ["binary.plist", "source.plist"] {
        let reply = info(name);
        assert_eq!(reply["result"]["format"], "plist", "{name}");
        assert_eq!(reply["result"]["parts"], expected["parts"], "{name}");
    }
    for name in ["words.plist", "bytes.plist"] {
        assert_eq!(code(&info(name)), "info_unavailable", "{name}");
    }
}
