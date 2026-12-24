//! Disk images, which are listed and whose files do not open.

use super::*;

#[path = "../../../support/dmg_fixture.rs"]
#[allow(dead_code)] // The reader's own tests use other parts of it.
mod dmg_fixture;

fn real(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/dmg");
    fs::read(folder.join(name)).unwrap()
}

/// The listing with its folders' ids taken out, and none on a file.
fn without_folder_ids(mut listing: Value) -> Value {
    for entry in listing["entries"].as_array_mut().unwrap() {
        let id = entry.as_object_mut().unwrap().remove("id");
        assert_eq!(id.is_some(), entry["dir"] == true, "{entry}");
    }
    listing
}

#[test]
fn named_file_open_offers_a_disk_images_names_only_when_asked() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let image = real("hfs-zlib.dmg");
    let cases: &[(&str, &[u8], bool)] = &[
        ("tool.dmg", &image, true),
        ("TOOL2.DMG", &image, true),
        ("locked.dmg", &real("encrypted.dmg"), true),
        // Neither the name nor the bytes decide alone.
        ("tool.bin", &image, false),
        ("noise.dmg", b"\x79\0\xff\xfe noise", false),
    ];
    for (name, bytes, _) in cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = cases.iter().map(|case| case.0).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut open = |name: &str, accept: Value| {
        let mut params = json!({"pane_id":pane,"file_id":marks[name],"preview":2});
        if !accept.is_null() {
            params["accept"] = accept;
        }
        raw_reply(&mut ws, "pane.file.open", params)
    };
    for (name, _, image) in cases {
        let plain = open(name, Value::Null);
        assert_eq!(open(name, json!(["later"])), plain, "{name}");
        let asked: Value = serde_json::from_str(&open(name, json!(["info", "entries"]))).unwrap();
        let informed: Value = serde_json::from_str(&open(name, json!(["info"]))).unwrap();
        let mut expected: Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(expected["result"]["file"]["kind"], "other", "{name}");
        assert!(expected["result"]["head_b64"].is_string(), "{name}");
        if *image {
            expected["result"]["file"]["format"] = "dmg".into();
        }
        assert_eq!(informed["result"], expected["result"], "{name}");
        if *image {
            let result = expected["result"].as_object_mut().unwrap();
            result.remove("head_b64");
            result.insert("listing".into(), "names".into());
            result["file"]["kind"] = "archive".into();
            result["file"]["media_type"] = "application/x-apple-diskimage".into();
        }
        assert_eq!(asked["result"], expected["result"], "{name}");
    }
}

#[test]
fn named_file_entries_list_and_search_a_disk_image() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    const DATE: i64 = 1_704_135_845_000;
    let file = |name: &str, size: u64| json!({"name":name,"size":size,"modified_ms":DATE});
    for name in [
        "hfs-zlib.dmg",
        "hfs-bzip2.dmg",
        "hfs-lzma.dmg",
        "apfs-zlib.dmg",
        "apfs-lzfse.dmg",
    ] {
        let archive = Archive::new(&fixture, name, &real(name));
        let top = archive.list(json!({}));
        assert_eq!(top["container"], "dmg", "{name}");
        assert_eq!(top["total"], 16, "{name}");
        let mut entries = without_folder_ids(top)["entries"].clone();
        // The link was made with the image. Only HFS+ says how long it is.
        let link = entries[3].as_object_mut().unwrap();
        assert!(link.remove("modified_ms").is_some(), "{name}");
        let length = link.remove("size");
        assert_eq!(length.is_some(), name.starts_with("hfs"), "{name}");
        let mut secret = file(".env", 5);
        secret["secret"] = true.into();
        assert_eq!(
            entries,
            json!([
                {"name":"Read me","dir":true,"count":4},
                {"name":"Tool.app","dir":true,"count":1},
                secret,
                {"name":"Applications"},
            ]),
            "{name}"
        );
        assert_eq!(
            without_folder_ids(archive.folder("Tool.app/Contents"))["entries"],
            json!([
                {"name":"MacOS","dir":true,"count":2},
                {"name":"Resources","dir":true,"count":1},
                file("Info.plist", 9),
            ]),
            "{name}"
        );
        assert_eq!(
            without_folder_ids(archive.folder("Tool.app/Contents/Resources/en.lproj"))["entries"],
            json!([file("Main.strings", 3)]),
            "{name}"
        );
        // One file with two names, of which each volume keeps the size once.
        let found = without_folder_ids(archive.list(json!({"query":"tool"})));
        let program = |name: &str, path: &str| {
            let mut file = file(name, 8);
            file["path"] = path.into();
            file
        };
        assert_eq!(
            found["entries"],
            json!([
                {"name":"Tool.app","dir":true,"count":1,"path":""},
                program("same-tool", "Read me"),
                program("tool", "Tool.app/Contents/MacOS"),
            ]),
            "{name}"
        );
        assert_eq!(found.get("total"), None, "{name}");
        let folder = archive.list(json!({"query":"en.lproj"}));
        let folder = archive.list(json!({"dir":folder["entries"][0]["id"]}));
        assert_eq!(names(&folder), ["Main.strings"], "{name}");
        // HFS+ keeps the accent apart from its letter, and APFS as it came.
        for query in ["caf\u{e9}", "cafe\u{301}"] {
            let found = archive.list(json!({"query":query}));
            let stored = if name.starts_with("hfs") {
                "cafe\u{301}.txt"
            } else {
                "caf\u{e9}.txt"
            };
            assert_eq!(names(&found), [stored], "{name} {query}");
        }
        // A colon is how the system shows a slash in a name.
        let found = archive.list(json!({"query":"a:b"}));
        assert_eq!(found["entries"][0]["path"], "Read me", "{name}");
    }
}

#[test]
fn named_file_entries_refuse_a_disk_image_with_a_code_for_each_reason() {
    use dmg_fixture::{folder, hfs, Image};

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // More catalog than one run may read, and as much as it may.
    let image = |leaves: u32| {
        let mut catalog = vec![(2, vec![folder(1, "Disk", 2), folder(2, "docs", 20)])];
        catalog.extend((3..=leaves).map(|next| (next, Vec::new())));
        catalog.push((0, Vec::new()));
        Image::new().raw("disk", &hfs(&catalog)).finish()
    };
    let whole = real("apfs-zlib.dmg");
    let files: &[(&str, &[u8], &str)] = &[
        ("locked.dmg", &real("encrypted.dmg"), "archive_encrypted"),
        ("large.dmg", &image(2100), "archive_too_large"),
        ("cut.dmg", &whole[..whole.len() - 1], "archive_malformed"),
        (
            "other.dmg",
            &Image::new().raw("disk", &[7; 4096]).finish(),
            "archive_malformed",
        ),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let archives = Archive::all(
        &fixture,
        &files.iter().map(|file| file.0).collect::<Vec<_>>(),
    );
    for (archive, (name, _, code)) in archives.iter().zip(files) {
        assert_eq!(archive.refusal(json!({})), *code, "{name}");
        assert_eq!(archive.refusal(json!({"query":"a"})), *code, "{name}");
    }
    let outcomes: Vec<_> = events(&fixture)
        .iter()
        .map(|event| (event["container"].clone(), event["outcome"].clone()))
        .collect();
    let expected = files
        .iter()
        .flat_map(|file| [file.2; 2])
        .map(|code| (json!("dmg"), json!(code)))
        .collect::<Vec<_>>();
    assert_eq!(outcomes, expected);
    let archive = Archive::new(&fixture, "within.dmg", &image(2000));
    assert_eq!(names(&archive.list(json!({}))), ["docs"]);
}
