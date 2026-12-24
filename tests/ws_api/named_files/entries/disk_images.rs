//! Disk images, which are listed and whose files do not open.

use super::super::info::dmg_fixture;
use super::*;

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
    // Its first chunk stands in the file as it is on the disk.
    let volume = dmg_fixture::hfs(&[(0, vec![dmg_fixture::folder(1, "Disk", 2)])]);
    let mut raw = dmg_fixture::Image::raw_first();
    raw = raw.raw("disk", &volume);
    let raw = raw.finish();
    let cases: &[(&str, &[u8], bool)] = &[
        ("tool.dmg", &image, true),
        ("TOOL2.DMG", &image, true),
        ("locked.dmg", &real("encrypted.dmg"), true),
        // Neither the name nor the bytes decide alone.
        ("tool.bin", &image, false),
        ("noise.dmg", b"\x79\0\xff\xfe noise", false),
        // A download that stopped, and what is left of its first chunk.
        ("stopped.dmg", &image[..image.len() - 1], false),
        ("chunk.dmg", &image[..64], false),
        ("raw.dmg", &raw, true),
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
fn named_file_open_tells_a_disk_image_whatever_it_starts_with() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let volume = dmg_fixture::hfs(&[
        (
            2,
            vec![
                dmg_fixture::folder(1, "Disk", 2),
                dmg_fixture::folder(2, "docs", 20),
            ],
        ),
        (0, Vec::new()),
    ]);
    let starting = |start: &[u8]| {
        let mut prefix = start.to_vec();
        prefix.resize(8192, b'x');
        let image = dmg_fixture::Image::raw_first();
        image.raw("prefix", &prefix).raw("disk", &volume).finish()
    };
    // They start as a bzip2 and an xz file, a text, a tar, and pictures do.
    let packed = tar(&[("a.txt", Some(b"words"))]);
    let files = [
        ("hfs-bzip2.dmg", real("hfs-bzip2.dmg"), b"BZh".as_slice()),
        ("hfs-lzma.dmg", real("hfs-lzma.dmg"), b"\xfd7zXZ\0"),
        ("text.dmg", starting(b""), b"xxx"),
        ("tar.dmg", starting(&packed), b"a.txt\0"),
        ("gif.dmg", starting(b"GIF89a"), b"GIF89a"),
        ("pdf.dmg", starting(b"%PDF-1.7"), b"%PDF-"),
    ];
    for (name, bytes, start) in &files {
        assert!(bytes.starts_with(start), "{name}");
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let archives = Archive::all(&fixture, &files.each_ref().map(|file| file.0));
    for (archive, (name, ..)) in archives.iter().zip(&files) {
        let ask = |method: &str, more: Value| {
            let mut params = json!({"pane_id":archive.pane,"file_id":archive.id});
            let more = more.as_object().unwrap().clone();
            params.as_object_mut().unwrap().extend(more);
            fixture.request(method, params)["result"].clone()
        };
        for accept in [json!(["info", "entries"]), json!(["entries"])] {
            let reply = ask("pane.file.open", json!({"preview":2,"accept":accept}));
            assert_eq!(reply["file"]["kind"], "archive", "{name}: {reply}");
            let media_type = &reply["file"]["media_type"];
            assert_eq!(media_type, "application/x-apple-diskimage", "{name}");
            assert_eq!(reply["listing"], "names", "{name}");
            assert_eq!(reply.get("single"), None, "{name}");
            let format = accept.as_array().unwrap().len() == 2;
            let format = if format { json!("dmg") } else { Value::Null };
            assert_eq!(reply["file"]["format"], format, "{name}");
        }
        let listing = archive.list(json!({}));
        assert_eq!(listing["container"], "dmg", "{name}");
        assert!(!names(&listing).is_empty(), "{name}");
        let info = ask("pane.file.info", json!({"version":archive.version}));
        assert_eq!(info["format"], "dmg", "{name}: {info}");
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
    let hollow = real("refused/hollow.dmg");
    let files: &[(&str, &[u8], &str)] = &[
        ("locked.dmg", &real("encrypted.dmg"), "archive_encrypted"),
        ("large.dmg", &image(2100), "archive_too_large"),
        ("hollow.dmg", &hollow, "archive_malformed"),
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

#[test]
fn named_file_open_takes_the_word_of_no_name_for_a_disk_image() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // It starts as a zlib stream does.
    let text = b"x = 1\n".as_slice();
    // So does the first name in this archive.
    let packed = tar(&[("x notes.txt", Some(b"words"))]);
    // The end of an image is text enough to stand in one, but not at its end.
    let quoted = [b"koly".as_slice(), &[b'\n'; 512]].concat();
    for (name, bytes) in [
        ("notes.dmg", text),
        ("tar.dmg", &packed),
        ("quoted.dmg", &quoted),
    ] {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = ["notes.dmg", "tar.dmg", "quoted.dmg"];
    let [notes, tar, quoted] = Archive::all(&fixture, &names).try_into().ok().unwrap();
    let open = |archive: &Archive| {
        let params = json!({
            "pane_id":archive.pane, "file_id":archive.id, "preview":2,
            "accept":["info", "entries"],
        });
        fixture.request("pane.file.open", params)["result"].clone()
    };
    for (file, content) in [(&notes, text), (&quoted, b"koly\n")] {
        let reply = open(file);
        assert_eq!(reply["file"]["kind"], "text", "{reply}");
        assert_eq!(reply["file"].get("format"), None);
        assert_eq!(reply.get("listing"), None);
        let shown = reply["text"]["content"].as_str().unwrap();
        assert!(shown.as_bytes().starts_with(content), "{reply}");
        assert_eq!(file.refusal(json!({})), "archive_malformed");
    }
    let reply = open(&tar);
    assert_eq!(reply["file"]["kind"], "archive", "{reply}");
    assert_eq!(reply["file"].get("format"), None);
    assert_eq!(reply["listing"], "open");
    let listing = tar.list(json!({}));
    assert_eq!(listing["container"], "tar");
    assert_eq!(super::names(&listing), ["x notes.txt"]);
    assert!(listing["entries"][0]["id"].is_string());
}
