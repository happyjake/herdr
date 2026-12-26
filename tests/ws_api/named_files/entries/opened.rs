//! Entries that open like files.

use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::super::images::{check_image, png};
use super::*;

#[path = "tickets.rs"]
mod tickets;

#[path = "compressed.rs"]
mod compressed;

const MIB: usize = 1024 * 1024;

/// An archive's entry, by the id its listing gave.
struct Opened<'a> {
    fixture: &'a NamedFileServer,
    pane: String,
    id: Value,
    version: Value,
}

impl<'a> Archive<'a> {
    fn at(&self, path: &str) -> Opened<'a> {
        let listing = match path.rsplit_once('/') {
            Some((folder, _)) => self.folder(folder),
            None => self.list(json!({})),
        };
        let id = entry(&listing, path.rsplit('/').next().unwrap())["id"].clone();
        assert!(id.is_string(), "{path} is locked: {listing}");
        self.by_id(id)
    }

    fn by_id(&self, id: Value) -> Opened<'a> {
        Opened {
            fixture: self.fixture,
            pane: self.pane.clone(),
            id,
            version: self.version.clone(),
        }
    }
}

impl<'a> Opened<'a> {
    /// The entry as an archive of its own.
    fn archive(&self) -> Archive<'a> {
        Archive {
            fixture: self.fixture,
            pane: self.pane.clone(),
            id: self.id.as_str().unwrap().to_owned(),
            version: self.version.clone(),
        }
    }

    fn call(&self, method: &str, more: Value) -> Value {
        let mut params = json!({"pane_id":self.pane,"file_id":self.id});
        if !matches!(method, "pane.file.open" | "pane.file.stat") {
            params["version"] = self.version.clone();
        }
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        let socket = &self.fixture.server.as_ref().unwrap().socket_path;
        let mut stream = UnixStream::connect(socket).unwrap();
        let wait = Duration::from_secs(20);
        stream.set_read_timeout(Some(wait)).unwrap();
        writeln!(stream, "{}", request(method, params)).unwrap();
        // Replies are large here, and this reads them a block at a time.
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    fn open(&self) -> Value {
        self.call(
            "pane.file.open",
            json!({"preview":2,"accept":["info","entries","model"],"width_px":65}),
        )
    }

    fn bytes(&self, offset: usize) -> Value {
        self.call("pane.file.bytes", json!({"offset":offset}))
    }

    fn whole(&self, method: &str) -> Vec<u8> {
        let size = self.call("pane.file.stat", json!({}))["result"]["size"].clone();
        let mut bytes = Vec::new();
        while bytes.len() as u64 != size.as_u64().unwrap() {
            let reply = self.call(method, json!({"offset":bytes.len()}));
            let part = reply["result"]["bytes_b64"].as_str();
            let part = STANDARD
                .decode(part.unwrap_or_else(|| panic!("{reply}")))
                .unwrap();
            assert!(!part.is_empty(), "{reply}");
            bytes.extend(part);
        }
        bytes
    }
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
}

/// Every method that takes an entry's id for a file's.
fn reads() -> [(&'static str, Value); 7] {
    [
        ("pane.file.open", json!({"preview":2})),
        ("pane.file.stat", json!({})),
        ("pane.file.chunk", json!({"offset":0})),
        ("pane.file.bytes", json!({"offset":0})),
        ("pane.file.info", json!({})),
        ("pane.file.entries", json!({})),
        ("pane.file.ticket", json!({})),
    ]
}

/// The size and outcome of each copy the server made, oldest first.
fn made(fixture: &NamedFileServer) -> Vec<(Value, Value)> {
    trace(fixture, "entry")
        .iter()
        .map(|event| (event["size"].clone(), event["outcome"].clone()))
        .collect()
}

fn info_fixture(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    fs::read(folder.join(name)).unwrap()
}

/// Set a field at the same place in every header of a zip's index, and at its
/// place in every local header.
fn patch(mut zip: Vec<u8>, index: usize, local: usize, value: &[u8]) -> Vec<u8> {
    for at in 0..zip.len() - 4 {
        let field = match &zip[at..at + 4] {
            b"PK\x01\x02" => at + index,
            b"PK\x03\x04" => at + local,
            _ => continue,
        };
        zip[field..field + value.len()].copy_from_slice(value);
    }
    zip
}

fn every_container(contents: &[Content<'_>]) -> [(&'static str, Vec<u8>); 3] {
    let tar = tar(contents);
    [
        ("bundle.zip", zip(contents)),
        ("bundle.tar.gz", fixtures::gzip(&tar)),
        ("bundle.tar", tar),
    ]
}

#[test]
fn named_file_entries_open_like_the_same_file_on_disk() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let text: String = (0..60_000).map(|n| format!("line {n}\n")).collect();
    let files: [(&str, Vec<u8>); 10] = [
        ("notes.md", text.into_bytes()),
        ("wide.png", png(192, 96, [220, 40, 50])),
        ("settings.plist", info_fixture("plist/Info.plist")),
        ("program", info_fixture("macho/unsigned")),
        ("notes.db", info_fixture("sqlite/notes.db")),
        ("dots.ttf", info_fixture("font/dots.ttf")),
        ("compose.yaml", info_fixture("yaml/compose.yaml")),
        ("server.der", info_fixture("x509/server.der")),
        ("app.apk", info_fixture("apk/release.apk")),
        ("empty.txt", Vec::new()),
    ];
    for (name, bytes) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|file| format!("./{}", file.0)).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let on_disk = Archive::all(&fixture, &names);
    let stored: Vec<_> = files.iter().map(|file| format!("in/{}", file.0)).collect();
    let contents: Vec<Content<'_>> = stored
        .iter()
        .zip(&files)
        .map(|(path, file)| (path.as_str(), Some(&file.1[..])))
        .collect();
    for (name, bytes) in every_container(&contents) {
        let archive = Archive::new(&fixture, name, &bytes);
        let changed = if name == "bundle.zip" {
            315_532_800_000_i64
        } else {
            1_700_000_000_000
        };
        for ((file, content), disk) in files.iter().zip(&on_disk) {
            let disk = disk.by_id(disk.id.clone().into());
            let inside = archive.at(&format!("in/{file}"));
            let open = |target: &Opened<'_>| {
                let mut reply = target.open();
                assert_eq!(reply["result"]["type"], "pane_file", "{file}: {reply}");
                let facts = reply["result"]["file"].as_object_mut().unwrap();
                let place = ["path", "version", "modified_ms"].map(|key| facts.remove(key));
                facts.remove("checkout");
                (reply["result"].clone(), place)
            };
            let (expected, _) = open(&disk);
            let (reply, [path, version, modified_ms]) = open(&inside);
            assert_eq!(reply, expected, "{name} {file}");
            assert_eq!(reply["file"]["name"], *file);
            assert_eq!(reply["file"]["size"], content.len());
            assert_eq!(path.unwrap(), format!("~/{name} \u{203a} in/{file}"));
            assert_eq!(version.as_ref(), Some(&archive.version));
            assert_eq!(modified_ms.unwrap(), changed);
            let stat = inside.call("pane.file.stat", json!({}));
            assert_eq!(
                stat["result"],
                json!({"type":"pane_file_stat","version":archive.version,"size":content.len(),"modified_ms":changed})
            );
            for method in ["pane.file.chunk", "pane.file.bytes"] {
                assert_eq!(inside.whole(method), *content, "{name} {file} {method}");
            }
            let info = |target: &Opened<'_>| target.call("pane.file.info", json!({}));
            if reply["file"].get("format").is_some() {
                assert_eq!(info(&inside)["result"]["type"], "pane_file_info");
                assert_eq!(info(&inside)["result"], info(&disk)["result"], "{file}");
            } else {
                assert_eq!(code(&info(&inside)), "info_unavailable", "{file}");
            }
        }
        // The comparison is worth something only if the kinds are real.
        let reply = archive.at("in/wide.png").open();
        check_image(&reply, [128, 64], [192, 96]);
        for (file, format) in [
            ("settings.plist", "plist"),
            ("program", "macho"),
            ("notes.db", "sqlite"),
            ("dots.ttf", "font"),
            ("compose.yaml", "yaml"),
            ("server.der", "x509"),
            ("app.apk", "apk"),
        ] {
            let reply = archive.at(&format!("in/{file}")).open();
            assert_eq!(reply["result"]["file"]["format"], format, "{file}");
        }
        let window = archive.at("in/notes.md").open()["result"]["text"].clone();
        let further = json!({"preview":2,"place":{"from_byte":window["end_byte"]}});
        let next = archive.at("in/notes.md").call("pane.file.open", further);
        assert_eq!(next["result"]["text"]["start_byte"], window["end_byte"]);
        assert!(window["end_byte"].as_u64() > Some(0), "{window}");
    }
}

/// A whole archive by its folders, without the ids, which only folders have.
fn shown(archive: &Archive<'_>, dir: Option<&Value>) -> Vec<Value> {
    let params = dir.map_or(json!({}), |dir| json!({"dir":dir}));
    let mut found = Vec::new();
    for mut entry in archive.list(params)["entries"].as_array().unwrap().clone() {
        let id = entry.as_object_mut().unwrap().remove("id");
        assert!(id.is_none() || entry["dir"] == true, "{entry}");
        found.push(entry);
        if let Some(id) = id {
            found.push(shown(archive, Some(&id)).into());
        }
    }
    found
}

#[test]
fn named_file_entry_that_only_lists_names_does_so_like_on_disk() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let archives = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archives");
    let files = [
        ("plain.7z", fs::read(archives.join("plain.7z")).unwrap()),
        ("xz.deb", fs::read(archives.join("xz.deb")).unwrap()),
        (
            "product.pkg",
            fs::read(archives.join("product.pkg")).unwrap(),
        ),
        ("disk.dmg", info_fixture("dmg/hfs-zlib.dmg")),
    ];
    let contents = files
        .each_ref()
        .map(|(name, file)| (*name, Some(&file[..])));
    let two = zip(&contents);
    let deep = zip(&[("three.zip", Some(&zip(&contents)))]);
    fs::write(fixture.home.join("two.zip"), two).unwrap();
    fs::write(fixture.home.join("deep.zip"), deep).unwrap();
    for (name, bytes) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let all = ["two.zip", "deep.zip"]
        .into_iter()
        .chain(files.each_ref().map(|file| file.0));
    let mut all = Archive::all(&fixture, &all.collect::<Vec<_>>());
    let on_disk = all.split_off(2);
    let deep = all.pop().unwrap().at("three.zip").archive();
    for ((name, _), disk) in files.iter().zip(&on_disk) {
        let inside = all[0].at(name);
        let reply = inside.open();
        assert_eq!(reply["result"]["listing"], "names", "{reply}");
        assert_eq!(reply["result"]["file"]["kind"], "archive", "{name}");
        let expected = shown(disk, None);
        assert!(expected.iter().any(|entry| entry["dir"] == true), "{name}");
        assert_eq!(shown(&inside.archive(), None), expected, "{name}");
        assert_eq!(shown(&deep.at(name).archive(), None), expected, "{name}");
    }
    let info = |target: &Opened<'_>| target.call("pane.file.info", json!({}))["result"].clone();
    let disk = &on_disk[3];
    let expected = info(&disk.by_id(disk.id.clone().into()));
    assert_eq!(expected["format"], "dmg");
    assert_eq!(info(&all[0].at("disk.dmg")), expected);
}

#[test]
fn named_file_entry_a_fourth_archive_deep_lists_no_names() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let image = info_fixture("dmg/hfs-zlib.dmg");
    let mut bytes = zip(&[("disk.dmg", Some(&image))]);
    for _ in 0..2 {
        bytes = zip(&[("in.zip", Some(&bytes))]);
    }
    let archive = Archive::new(&fixture, "bundle.zip", &bytes);
    let fourth = archive
        .at("in.zip")
        .archive()
        .at("in.zip")
        .archive()
        .at("disk.dmg");
    assert_eq!(code(&fourth.open()), "entry_too_deep");
    assert_eq!(fourth.archive().refusal(json!({})), "entry_too_deep");
    let plain = fourth.call("pane.file.open", json!({"preview":2}));
    assert_eq!(plain["result"]["file"]["kind"], "other", "{plain}");
}

#[test]
fn named_file_entry_reads_on_past_its_first_chunk_and_window() {
    const CHUNK: usize = 783_360;
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // Two chunks and two windows long.
    let text: String = (0..135_000).map(|n| format!("line {n}\n")).collect();
    let text = text.as_bytes();
    assert!((CHUNK + 1..2 * CHUNK).contains(&text.len()));
    fs::write(fixture.home.join("notes.md"), text).unwrap();
    let on_disk = Archive::all(&fixture, &["./notes.md"]).pop().unwrap();
    let on_disk = on_disk.by_id(on_disk.id.clone().into());
    for (name, bytes) in every_container(&[("in/notes.md", Some(text))]) {
        let inside = Archive::new(&fixture, name, &bytes).at("in/notes.md");
        let window = |file: &Opened<'_>, from: usize| {
            let place = json!({"preview":2,"place":{"from_byte":from}});
            let reply = file.call("pane.file.open", place);
            assert_eq!(reply["result"]["type"], "pane_file", "{reply}");
            reply["result"]["text"].clone()
        };
        let first = window(&inside, 0);
        let end = first["end_byte"].as_u64().unwrap() as usize;
        assert!(0 < end && end < text.len(), "{end}");
        assert_eq!(first["content"].as_str().unwrap().as_bytes(), &text[..end]);
        let second = window(&inside, end);
        assert_eq!(second["start_byte"], end);
        assert_eq!(second["content"].as_str().unwrap().as_bytes(), &text[end..]);
        assert_eq!(second, window(&on_disk, end), "{name}");

        let chunk = |file: &Opened<'_>| {
            file.call("pane.file.chunk", json!({"offset":CHUNK}))["result"].clone()
        };
        let second = chunk(&inside);
        assert_eq!(second, chunk(&on_disk), "{name}");
        let bytes = STANDARD.decode(second["bytes_b64"].as_str().unwrap());
        assert_eq!(bytes.unwrap(), &text[CHUNK..], "{name}");
    }
}

#[test]
fn named_file_entry_without_a_time_has_its_archives() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let bytes = patch(zip(&[("a.txt", Some(b"abc"))]), 12, 10, &[0; 4]);
    let archive = Archive::new(&fixture, "bundle.zip", &bytes);
    assert!(archive.list(json!({}))["entries"][0]
        .get("modified_ms")
        .is_none());
    let stat = |file: &Opened<'_>| file.call("pane.file.stat", json!({}))["result"].clone();
    let whole = stat(&archive.by_id(archive.id.clone().into()));
    let inside = archive.at("a.txt");
    assert_eq!(stat(&inside)["modified_ms"], whole["modified_ms"]);
    let opened = inside.open()["result"]["file"].clone();
    assert_eq!(opened["modified_ms"], whole["modified_ms"]);
}

#[test]
fn named_file_entry_larger_than_the_limit_is_refused() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let zeros = vec![0; 32 * MIB + 1];
    let contents: &[Content<'_>] = &[("full.bin", Some(&zeros[1..])), ("over.bin", Some(&zeros))];
    for (name, bytes) in [
        ("bundle.zip", zip(contents)),
        ("bundle.tgz", fixtures::gzip(&tar(contents))),
    ] {
        let archive = Archive::new(&fixture, name, &bytes);
        let over = archive.at("over.bin");
        let before = made(&fixture);
        for (method, more) in reads() {
            let reply = over.call(method, more);
            match method {
                "pane.file.stat" => assert_eq!(reply["result"]["size"], zeros.len()),
                _ => assert_eq!(code(&reply), "entry_too_large", "{method}"),
            }
        }
        // Its size was enough to tell.
        assert_eq!(made(&fixture), before, "{name}");
        let full = archive.at("full.bin").bytes(32 * MIB - 1);
        assert_eq!(full["result"]["size"], 32 * MIB, "{name}: {full}");
    }

    // One that claims to be small is stopped where it is not.
    let small = 100_u32.to_le_bytes();
    let lying = Archive::new(&fixture, "lying.zip", &patch(zip(contents), 24, 22, &small));
    let before = made(&fixture).len();
    assert_eq!(code(&lying.at("over.bin").open()), "entry_too_large");
    assert_eq!(
        made(&fixture)[before..],
        [(json!(100), json!("entry_too_large"))]
    );
    // Under the limit it opens, at the size it has.
    let full = lying.at("full.bin");
    let size = |reply: Value| reply["result"]["size"].clone();
    assert_eq!(size(full.call("pane.file.stat", json!({}))), 100);
    assert_eq!(full.open()["result"]["file"]["size"], 32 * MIB);
    assert_eq!(size(full.call("pane.file.stat", json!({}))), 32 * MIB);
}

#[test]
fn named_file_entry_is_judged_at_the_version_of_the_request() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let over = vec![0; 32 * MIB + 1];
    let contents: &[Content<'_>] = &[
        ("a.txt", Some(b"abc")),
        ("over.bin", Some(&over)),
        ("docs/b.txt", Some(b"abc")),
        ("plans.txt", Some(b"abc")),
    ];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let held = archive.at("a.txt");
    let locked = archive.at("plans.txt");
    fixture.reload("extra_secrets = [\"plans.txt\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    while code_or_none(&locked.call("pane.file.stat", json!({}))) != Some("entry_refused") {
        assert!(Instant::now() < deadline, "the entry still answers");
        thread::sleep(Duration::from_millis(20));
    }
    // A current id beside a version that is not: that comes before the secret
    // list, the folder and the size, and before any copy.
    for mut file in [archive.at("over.bin"), held, archive.at("docs"), locked] {
        file.version = "v_stale".into();
        for (method, more) in reads() {
            if !matches!(method, "pane.file.open" | "pane.file.stat") {
                assert_eq!(code(&file.call(method, more)), "file_changed", "{method}");
            }
        }
    }
    assert_eq!(made(&fixture), []);
}

#[test]
fn named_file_entry_without_room_for_its_copy_is_busy() {
    no_room_is_busy("0");
}

#[test]
fn named_file_entry_is_busy_when_the_request_ends_before_its_wait_for_room() {
    no_room_is_busy("1000");
}

/// `late` is by how many milliseconds the wait for room outlasts the request.
fn no_room_is_busy(late: &str) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[
            ("HERDR_TEST_ENTRY_COPY_BYTES", "100"),
            ("HERDR_TEST_ENTRY_ROOM_LATE_MS", late),
        ],
    );
    let contents: &[Content<'_>] = &[
        ("small.bin", Some(&[1; 100])),
        ("a.bin", Some(&[1; 101])),
        ("b.bin", Some(&[1; 101])),
    ];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let small = archive.at("small.bin").bytes(0);
    assert_eq!(small["result"]["size"], 100, "{small}");
    // For each entry one request makes the copy, and two wait for that one.
    let socket = &fixture.server.as_ref().unwrap().socket_path;
    let files = ["a.bin", "b.bin"].map(|name| archive.at(name));
    let mut readers = Vec::new();
    for file in [&files[0], &files[1], &files[0], &files[1]] {
        let mut reader = JsonLineReader::connect(socket);
        reader.send_line(&request(
            "pane.file.bytes",
            json!({"pane_id":file.pane,"file_id":file.id,"version":file.version,"offset":0}),
        ));
        readers.push(reader);
        thread::sleep(Duration::from_millis(50));
    }
    for reader in &mut readers {
        let reply = reader.read_json_line(Duration::from_secs(20));
        assert_eq!(code(&reply), "file_busy", "{reply}");
    }
    let busy: Vec<_> = made(&fixture)[1..]
        .iter()
        .map(|(_, outcome)| outcome.clone())
        .collect();
    assert_eq!(busy, ["file_busy", "file_busy"]);
}

#[test]
fn named_file_entries_open_three_archives_deep() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let fourth = zip(&[("d.txt", Some(b"four"))]);
    let third = zip(&[("c.txt", Some(b"three")), ("fourth.zip", Some(&fourth))]);
    let second = fixtures::gzip(&tar(&[
        ("b.txt", Some(b"two")),
        ("x/third.zip", Some(&third)),
    ]));
    let first = zip(&[("a.txt", Some(b"one")), ("second.tgz", Some(&second))]);
    let same = zip(&[("second.zip", Some(&zip(&[("third.zip", Some(&third))])))]);
    fs::write(fixture.home.join("first.zip"), first).unwrap();
    fs::write(fixture.home.join("same.zip"), same).unwrap();
    let archives = Archive::all(&fixture, &["first.zip", "same.zip"]);
    let read = |file: &Opened<'_>| file.open()["result"]["text"]["content"].clone();

    let same = archives[1]
        .at("second.zip")
        .archive()
        .at("third.zip")
        .archive();
    assert_eq!(names(&same.list(json!({}))), ["c.txt", "fourth.zip"]);
    assert_eq!(read(&same.at("c.txt")), "three");

    let second = archives[0].at("second.tgz");
    let opened = second.open()["result"].clone();
    assert_eq!(opened["file"]["kind"], "archive");
    assert_eq!(opened["listing"], "open");
    let second = second.archive();
    assert_eq!(second.list(json!({}))["container"], "tar.gz");
    assert_eq!(read(&second.at("b.txt")), "two");
    let third = second.at("x/third.zip").archive();
    let text = third.at("c.txt");
    assert_eq!(read(&text), "three");
    assert_eq!(
        text.open()["result"]["file"]["path"],
        "~/first.zip \u{203a} second.tgz \u{203a} x/third.zip \u{203a} c.txt"
    );
    let found = third.list(json!({"query":"c.txt"}));
    assert_eq!(found["entries"][0]["id"], text.id);

    // The fourth is a file like any other until it is asked for its list.
    let deep = third.at("fourth.zip");
    assert_eq!(
        code(&deep.call("pane.file.entries", json!({}))),
        "entry_too_deep"
    );
    assert_eq!(code(&deep.open()), "entry_too_deep");
    let plain = deep.call("pane.file.open", json!({"preview":2}));
    assert_eq!(plain["result"]["file"]["kind"], "archive", "{plain}");
    assert_eq!(deep.whole("pane.file.bytes"), fourth);
}

#[test]
fn named_file_entries_are_judged_at_every_read() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // Certificates alone open a `.pem` on disk, and never one in an archive.
    let chain = info_fixture("x509/chain.pem");
    fs::write(fixture.home.join("chain.pem"), &chain).unwrap();
    let on_disk = Archive::all(&fixture, &["./chain.pem"]).pop().unwrap();
    let on_disk = on_disk.by_id(on_disk.id.clone().into()).open();
    assert_eq!(on_disk["result"]["file"]["format"], "x509", "{on_disk}");
    let inner = zip(&[
        (".env", Some(b"abc")),
        ("chain.pem", Some(&chain)),
        ("free.txt", Some(b"abc")),
        ("plans/budget.txt", Some(b"abc")),
    ]);
    let contents: &[Content<'_>] = &[
        (".env", Some(b"abc")),
        ("chain.pem", Some(&chain)),
        ("free.txt", Some(b"abc")),
        ("plans/budget.txt", Some(b"abc")),
        ("inner.zip", Some(&inner)),
        ("vault.zip", Some(&inner)),
    ];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let inside = archive.at("inner.zip").archive();
    for top in [archive.list(json!({})), inside.list(json!({}))] {
        for name in [".env", "chain.pem"] {
            let entry = entry(&top, name);
            assert_eq!(entry["secret"], true, "{name}");
            assert!(entry.get("id").is_none(), "{name}");
        }
    }

    // Ids given out before a rule made their entries secret.
    let locked = [
        archive.at("plans/budget.txt"),
        inside.at("plans/budget.txt"),
        archive.at("vault.zip"),
        archive.at("vault.zip").archive().at("free.txt"),
    ];
    let free = [archive.at("free.txt"), inside.at("free.txt")];
    for file in locked.iter().chain(&free) {
        assert_eq!(file.open()["result"]["type"], "pane_file");
    }
    fixture.reload("extra_secrets = [\"plans\", \"vault.zip\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    while code_or_none(&locked[0].call("pane.file.stat", json!({}))) != Some("entry_refused") {
        assert!(Instant::now() < deadline, "the entry still answers");
        thread::sleep(Duration::from_millis(20));
    }
    for file in &locked {
        for (method, more) in reads() {
            assert_eq!(code(&file.call(method, more)), "entry_refused", "{method}");
        }
    }
    for file in &free {
        assert_eq!(file.open()["result"]["type"], "pane_file");
    }
}

fn code_or_none(reply: &Value) -> Option<&str> {
    reply["error"]["code"].as_str()
}

#[test]
fn named_file_entry_copies_go_least_recently_read_first() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let sizes = [30 * MIB, 29 * MIB, 28 * MIB];
    let zeros = vec![0; sizes[0]];
    let contents: &[Content<'_>] = &[
        ("a.bin", Some(&zeros)),
        ("b.bin", Some(&zeros[..sizes[1]])),
        ("c.bin", Some(&zeros[..sizes[2]])),
    ];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let [a, b, c] = ["a.bin", "b.bin", "c.bin"].map(|name| archive.at(name));
    let ok = |file: &Opened<'_>, size: usize| {
        let reply = file.bytes(size - 1);
        assert_eq!(reply["result"]["bytes_b64"], "AA==", "{reply}");
    };
    ok(&a, sizes[0]);
    ok(&b, sizes[1]);
    // Both fit, and neither is made twice.
    ok(&a, sizes[0]);
    let chunk = b.call("pane.file.chunk", json!({"offset":0}));
    assert_eq!(chunk["result"]["offset"], 0, "{chunk}");
    ok(&a, sizes[0]);
    // A stat is no read, so the second is the one to go.
    b.call("pane.file.stat", json!({}));
    ok(&c, sizes[2]);
    ok(&a, sizes[0]);
    ok(&b, sizes[1]);
    let expected = [0, 1, 2, 1].map(|n| (json!(sizes[n]), json!("ok")));
    assert_eq!(made(&fixture), expected);
}

#[test]
fn named_file_entry_copies_go_when_nobody_reads_them() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_ENTRY_COPY_MS", "700")],
    );
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&[("a.txt", Some(b"abc"))]));
    let file = archive.at("a.txt");
    // A stat makes no copy and keeps none.
    file.call("pane.file.stat", json!({}));
    assert_eq!(made(&fixture).len(), 0);
    file.open();
    assert_eq!(made(&fixture).len(), 1);
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        let stat = file.call("pane.file.stat", json!({}));
        assert_eq!(stat["result"]["size"], 3);
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(file.bytes(0)["result"]["bytes_b64"], "YWJj");
    assert_eq!(made(&fixture).len(), 2);
}

#[test]
fn named_file_entry_wanted_twice_at_once_is_made_once() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let zeros = vec![0; 32 * MIB];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&[("a.bin", Some(&zeros))]));
    let file = archive.at("a.bin");
    let read = request(
        "pane.file.bytes",
        json!({"pane_id":file.pane,"file_id":file.id,"version":file.version,"offset":0}),
    );
    let socket = &fixture.server.as_ref().unwrap().socket_path;
    let mut readers = [(); 3].map(|()| JsonLineReader::connect(socket));
    for reader in &mut readers {
        reader.send_line(&read);
    }
    for reader in &mut readers {
        let reply = reader.read_json_line(Duration::from_secs(20));
        assert_eq!(reply["result"]["size"], 32 * MIB, "{reply}");
    }
    assert_eq!(made(&fixture), [(json!(32 * MIB), json!("ok"))]);
}

#[test]
fn named_file_entry_ids_end_with_their_archives_version() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let inner = zip(&[("deep.txt", Some(b"abc"))]);
    let contents: &[Content<'_>] = &[("a.txt", Some(b"abc")), ("inner.zip", Some(&inner))];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let mut files = [
        archive.at("a.txt"),
        archive.at("inner.zip"),
        archive.at("inner.zip").archive().at("deep.txt"),
    ];
    for file in &files {
        assert_eq!(file.open()["result"]["type"], "pane_file");
    }
    let contents: &[Content<'_>] = &[
        ("a.txt", Some(b"other")),
        ("b.txt", Some(b"more")),
        ("inner.zip", Some(&inner)),
    ];
    fs::write(fixture.home.join("bundle.zip"), zip(contents)).unwrap();
    let old = archive.version.clone();
    let stat = archive.by_id(archive.id.clone().into());
    let new = stat.call("pane.file.stat", json!({}))["result"]["version"].clone();
    assert_ne!(new, old);
    // An old id is no good beside the new version either.
    for version in [old, new.clone()] {
        for file in &mut files {
            file.version = version.clone();
            for (method, more) in reads() {
                assert_eq!(code(&file.call(method, more)), "file_changed", "{method}");
            }
        }
    }
    let current = Archive {
        version: new,
        ..archive
    };
    let text = current.at("a.txt").open()["result"]["text"]["content"].clone();
    assert_eq!(text, "other");
}

/// Every file and folder below a folder, with its size and last change.
fn below(folder: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut found = Vec::new();
    for item in fs::read_dir(folder).unwrap() {
        let item = item.unwrap();
        let facts = fs::symlink_metadata(item.path()).unwrap();
        if facts.is_dir() {
            found.extend(below(&item.path()));
        }
        found.push((item.path(), facts.len(), facts.modified().unwrap()));
    }
    found.sort();
    found
}

#[test]
fn named_file_entries_write_nothing_to_disk() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let temp = base.join("temp");
    fs::create_dir_all(&temp).unwrap();
    // A login shell would find an installed pi, which herdr asks for its models
    // at the start and which keeps files of its own.
    let fixture = NamedFileServer::start_with(
        base,
        "[terminal]\nshell_mode = \"non_login\"\n",
        &[("TMPDIR", temp.to_str().unwrap())],
    );
    let zeros = vec![0; 20 * MIB];
    let program = info_fixture("macho/unsigned");
    let inner = zip(&[("deep.txt", Some(b"abc")), ("zeros.bin", Some(&zeros))]);
    let contents: &[Content<'_>] = &[("program", Some(&program)), ("inner.zip", Some(&inner))];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    // A pane's shell may keep files of its own, but writes none while it waits.
    let before = [below(&fixture.home), below(&temp)];
    assert!(!before[0].is_empty());
    archive.at("program").open();
    let info = archive.at("program").call("pane.file.info", json!({}));
    assert_eq!(info["result"]["format"], "macho");
    let inside = archive.at("inner.zip").archive();
    assert_eq!(inside.at("deep.txt").whole("pane.file.bytes"), b"abc");
    let zeros = inside.at("zeros.bin");
    assert_eq!(zeros.bytes(0)["result"]["size"], 20 * MIB);
    assert_eq!([below(&fixture.home), below(&temp)], before);
}

#[test]
fn named_file_entries_that_do_not_read_whole_say_why() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let good = zip(&[("a.txt", Some(b"abc"))]);
    let noise: Vec<u8> = (0..4000_u32).map(|n| ((n * n) >> 5) as u8).collect();
    let cut = tar(&[("whole.txt", Some(b"abc")), ("cut.bin", Some(&noise))]);
    let mut stream = zip(&[("a.txt", Some(b"abc"))]);
    // The first block of the deflate stream gets a kind that does not exist.
    stream[35] |= 0b110;
    // A hole of 4096 bytes, stored as the one block that is not empty.
    let mut hole = fixtures::tar_header(b"hole", 512, b'S');
    hole[257..265].copy_from_slice(b"ustar  \0");
    hole[386..410].copy_from_slice(b"00000000000\x0000000001000\0");
    hole[483..495].copy_from_slice(b"00000010000\0");
    fixtures::tar_checksum(&mut hole);
    let mut sparse = hole.to_vec();
    sparse.extend([1; 512]);
    sparse.extend([0; 1024]);
    let files = [
        ("sparse.tar", sparse, "hole"),
        ("locked.zip", patch(good.clone(), 8, 6, &[1]), "a.txt"),
        ("packed.zip", patch(good, 10, 8, &[12]), "a.txt"),
        ("stream.zip", stream, "a.txt"),
        ("cut.tar", cut[..3000].to_vec(), "cut.bin"),
    ];
    for (name, bytes, _) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let archives = Archive::all(&fixture, &files.each_ref().map(|file| file.0));
    for (archive, (name, _, inside)) in archives.iter().zip(&files) {
        let expected = if *name == "locked.zip" {
            "archive_encrypted"
        } else {
            "archive_malformed"
        };
        assert_eq!(code(&archive.at(inside).open()), expected, "{name}");
    }
    let whole = archives[4].at("whole.txt").open();
    assert_eq!(whole["result"]["text"]["content"], "abc", "{whole}");

    // Of two entries at one path the later is read, as the listing says.
    let twice: &[Content<'_>] = &[
        ("a/../twice.txt", Some(b"first")),
        ("twice.txt", Some(b"the later one")),
        ("app\\notes.txt", Some(b"by backslash")),
    ];
    for (name, bytes) in every_container(twice) {
        let bytes = written_on(0, bytes);
        let archive = Archive::new(&fixture, name, &bytes);
        let read = |path: &str| archive.at(path).whole("pane.file.bytes");
        assert_eq!(read("twice.txt"), b"the later one", "{name}");
        if name == "bundle.zip" {
            assert_eq!(read("app/notes.txt"), b"by backslash");
        }
    }
}

#[test]
fn named_file_entry_ids_name_files_of_their_pane_alone() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let archive = Archive::new(
        &fixture,
        "bundle.zip",
        &zip(&[("docs/a.txt", Some(b"abc"))]),
    );
    let folder = archive.at("docs");
    let mut file = archive.at("docs/a.txt");
    for (method, more) in reads() {
        let made_up = archive.by_id("fe_unknown".into());
        assert_eq!(code(&made_up.call(method, more.clone())), "entry_unknown");
        let reply = folder.call(method, more);
        assert_eq!(code(&reply), "invalid_params", "{method}");
    }
    file.pane = fixture.pane();
    assert_eq!(code(&file.open()), "entry_unknown");
}

#[test]
fn named_file_entry_copies_write_one_trace_line_each() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let inner = zip(&[("deep.txt", Some(b"abcd"))]);
    let contents: &[Content<'_>] = &[("a.txt", Some(b"abc")), ("inner.zip", Some(&inner))];
    let archive = Archive::new(&fixture, "bundle.tar", &tar(contents));
    let file = archive.at("a.txt");
    file.open();
    file.open();
    file.bytes(0);
    let inside = archive.at("inner.zip");
    let deep = inside.archive().at("deep.txt");
    deep.bytes(0);
    let events = trace(&fixture, "entry");
    let seen: Vec<_> = events
        .iter()
        .map(|event| {
            assert!(event["ms"].is_u64(), "{event}");
            assert!(event["path"].as_str().unwrap().ends_with("bundle.tar"));
            assert_eq!(event["pane_id"], archive.pane);
            ["container", "size", "outcome"].map(|key| event[key].clone())
        })
        .collect();
    assert_eq!(
        seen,
        [
            [json!("tar"), json!(3), json!("ok")],
            [json!("tar"), json!(inner.len()), json!("ok")],
            [json!("zip"), json!(4), json!("ok")],
        ]
    );
}

#[test]
fn named_file_entry_whose_size_no_number_holds_is_too_large_for_a_stat() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let mut extra = b"\x01\0\x08\0".to_vec();
    extra.extend(9_007_199_254_740_993_u64.to_le_bytes());
    let mut zip = fixtures::zip_with_metadata(&[(b"large", 0, &extra)], 0);
    let end = zip.len() - 22;
    let index = u32::from_le_bytes(zip[end + 16..end + 20].try_into().unwrap()) as usize;
    zip[index + 24..index + 28].fill(0xff);
    let archive = Archive::new(&fixture, "large.zip", &zip);
    let listing = archive.list(json!({}));
    assert_eq!(entry(&listing, "large").get("size"), None, "{listing}");
    let stat = archive.at("large").call("pane.file.stat", json!({}));
    assert_eq!(code(&stat), "entry_too_large");
}
