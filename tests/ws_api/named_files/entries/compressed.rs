//! Files packed whole: a single one, which opens as what is inside, and tars.
//!
//! The files in `fixtures/compressed` were made by `gzip`, `zstd`, `xz`, and
//! `bzip2`. Those named after zeros hold 33 MiB of them, and those named after
//! the dictionary ask for one of 512 MiB.

use super::super::super::info::helpers;
use super::*;

/// 2023-11-14 22:13:20, as the gzip and the tars have it.
const TIME: i64 = 1_700_000_000_000;

fn packed(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compressed");
    fs::read(folder.join(name)).unwrap()
}

fn bzip2(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), Default::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn zstd(bytes: &[u8]) -> Vec<u8> {
    use ruzstd::encoding::{compress_to_vec, CompressionLevel};
    compress_to_vec(bytes, CompressionLevel::Fastest)
}

/// A frame a decoder has to skip.
fn skipped(len: usize) -> Vec<u8> {
    let mut frame = b"\x5a\x2a\x4d\x18".to_vec();
    frame.extend((len as u32).to_le_bytes());
    frame.resize(8 + len, b'(');
    frame
}

/// A zstd frame of the byte `a`, whose window has this logarithm.
fn windowed(log: u8) -> Vec<u8> {
    let start = [0x28, 0xb5, 0x2f, 0xfd, 0, (log - 10) << 3];
    [&start[..], &[1 | 1 << 3, 0, 0, b'a']].concat()
}

/// The files of the fixtures, as they were packed.
fn contents() -> [(&'static str, &'static str, Vec<u8>); 4] {
    let lines = |line: &dyn Fn(usize) -> String, count| (0..count).map(line).collect::<String>();
    let log = lines(
        &|n| format!("12:00:{:02} request {n} answered\n", n % 60),
        400,
    );
    let items: Vec<_> = (0..200).map(|n| n.to_string()).collect();
    let table = lines(&|n| format!("row {n},{n}\n"), 100);
    [
        ("app.log.gz", "app.log", log.into_bytes()),
        (
            "data.json.zst",
            "data.json",
            format!("{{\"items\": [{}]}}\n", items.join(", ")).into_bytes(),
        ),
        ("words.txt.xz", "words.txt", b"some words\n".repeat(50)),
        (
            "table.csv.bz2",
            "table.csv",
            format!("name,count\n{table}").into_bytes(),
        ),
    ]
}

impl<'a> Archive<'a> {
    fn whole(&self) -> Opened<'a> {
        self.by_id(self.id.clone().into())
    }

    /// The file in this single one.
    fn single(&self) -> Opened<'a> {
        let reply = self.whole().open();
        let id = reply["result"]["single"]["id"].clone();
        assert!(id.is_string(), "{reply}");
        self.by_id(id)
    }
}

/// Plant files, and name them all in one pane.
fn planted<'a>(fixture: &'a NamedFileServer, files: &[(&str, Vec<u8>)]) -> Vec<Archive<'a>> {
    for (name, bytes) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    Archive::all(
        fixture,
        &files.iter().map(|file| file.0).collect::<Vec<_>>(),
    )
}

#[test]
fn named_file_open_offers_the_file_in_a_compressed_one_only_when_asked() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let files = contents().map(|(name, inside, _)| (name, inside, packed(name)));
    let gzip = &files[0].2;
    // Said of themselves, damaged ones look like the others. Nothing is
    // unpacked to find out.
    let damaged = [&packed("words.txt.xz")[..12], b"noise"].concat();
    let skipping = [skipped(9), packed("data.json.zst")].concat();
    type Case<'a> = (&'a str, &'a str, &'a str, &'a [u8]);
    let singles: &[Case<'_>] = &[
        ("app.log.gz", "app.log", "gzip", gzip),
        ("data.json.zst", "data.json", "zstd", &files[1].2),
        ("words.txt.xz", "words.txt", "x-xz", &files[2].2),
        ("table.csv.bz2", "table.csv", "x-bzip2", &files[3].2),
        ("LOUD.LOG.GZ", "LOUD.LOG", "gzip", gzip),
        ("damaged.xz", "damaged", "x-xz", &damaged),
        ("skipping.zst", "skipping", "zstd", &skipping),
        // Not one of a tar, though the first bytes may say so.
        ("plain.tar.gz", "plain.tar", "gzip", gzip),
        ("plain.tgz", "plain", "gzip", gzip),
    ];
    // Neither the name nor the bytes decide alone.
    let others: &[(&str, &[u8])] = &[
        ("app.bin", gzip),
        ("app.log.zst", gzip),
        ("noise.gz", b"\x79\0\xff\xfe noise"),
        ("letters.bz2", b"BZh9\0\xff\xfe"),
    ];
    let all: Vec<_> = singles
        .iter()
        .map(|case| (case.0, case.3.to_vec()))
        .chain(others.iter().map(|case| (case.0, case.1.to_vec())))
        .collect();
    let archives = planted(&fixture, &all);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut open = |archive: &Archive<'_>, accept: Value| {
        let mut params = json!({"pane_id":archive.pane,"file_id":archive.id,"preview":2});
        if !accept.is_null() {
            params["accept"] = accept;
        }
        raw_reply(&mut ws, "pane.file.open", params)
    };
    for (n, archive) in archives.iter().enumerate() {
        let name = all[n].0;
        let plain = open(archive, Value::Null);
        for accept in [json!([]), json!(["info", "model", "later"])] {
            assert_eq!(open(archive, accept), plain, "{name}");
        }
        let asked = open(archive, json!(["info", "entries"]));
        let Some((_, inside, media_type, _)) = singles.get(n) else {
            assert_eq!(asked, plain, "{name}");
            continue;
        };
        let plain: Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(plain["result"]["file"]["kind"], "other", "{name}");
        assert!(plain["result"]["head_b64"].is_string(), "{name}");
        let mut asked: Value = serde_json::from_str(&asked).unwrap();
        let single = asked["result"]["single"].as_object_mut().unwrap();
        let id = single.remove("id").unwrap();
        assert!(id.as_str().unwrap().starts_with("fe_"), "{id}");
        // Nobody knows a size before the file was unpacked.
        let expected = json!({"name":inside});
        let mut file = plain["result"]["file"].clone();
        file["kind"] = "archive".into();
        file["media_type"] = format!("application/{media_type}").into();
        assert_eq!(
            asked["result"],
            json!({"type":"pane_file","file":file,"single":expected}),
            "{name}"
        );
        let info = archive.whole().call("pane.file.info", json!({}));
        assert_eq!(code(&info), "info_unavailable", "{name}");
    }
    assert_eq!(made(&fixture), []);
}

#[test]
fn named_file_in_a_compressed_one_opens_like_the_same_file_on_disk() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let picture = png(192, 96, [220, 40, 50]);
    let list = info_fixture("plist/Info.plist");
    let mut files: Vec<_> = contents()
        .into_iter()
        .map(|(name, inside, bytes)| (name, packed(name), inside, bytes))
        .collect();
    files.extend([
        ("wide.png.bz2", bzip2(&picture), "wide.png", picture),
        ("a.plist.zst", zstd(&list), "a.plist", list),
        ("empty.md.gz", fixtures::gzip(b""), "empty.md", Vec::new()),
    ]);
    for (name, archive, inside, content) in files {
        fs::write(fixture.home.join(name), archive).unwrap();
        fs::write(fixture.home.join(inside), &content).unwrap();
        let [archive, disk] = Archive::all(&fixture, &[name, &format!("./{inside}")])
            .try_into()
            .ok()
            .unwrap();
        let (file, disk) = (archive.single(), disk.whole());
        let stat = file.call("pane.file.stat", json!({}))["result"].clone();
        assert_eq!(stat["version"], archive.version, "{name}: {stat}");
        assert_eq!(stat.get("size"), None, "{name}: {stat}");

        let open = |target: &Opened<'_>| {
            let mut reply = target.open();
            assert_eq!(reply["result"]["type"], "pane_file", "{name}: {reply}");
            let facts = reply["result"]["file"].as_object_mut().unwrap();
            let place = ["path", "version", "modified_ms"].map(|key| facts.remove(key));
            facts.remove("checkout");
            (reply["result"].clone(), place)
        };
        let (reply, [path, version, modified_ms]) = open(&file);
        assert_eq!(reply, open(&disk).0, "{name}");
        assert_eq!(path.unwrap(), format!("~/{name} \u{203a} {inside}"));
        assert_eq!(version.as_ref(), Some(&archive.version));
        let own = archive.whole().call("pane.file.stat", json!({}))["result"].clone();
        let expected = if name == "app.log.gz" {
            &json!(TIME)
        } else {
            &own["modified_ms"]
        };
        assert_eq!(modified_ms.as_ref(), Some(expected), "{name}");
        for method in ["pane.file.chunk", "pane.file.bytes"] {
            assert_eq!(file.whole(method), content, "{name} {method}");
        }
        let info = |target: &Opened<'_>| target.call("pane.file.info", json!({}));
        assert_eq!(info(&file)["result"], info(&disk)["result"], "{name}");
        // By now the size is known.
        let stat = file.call("pane.file.stat", json!({}));
        assert_eq!(stat["result"]["size"], content.len(), "{name}");
        let single = archive.whole().open()["result"]["single"].clone();
        assert_eq!(single["size"], content.len(), "{name}");
        let listing = archive.list(json!({}));
        assert_eq!(listing["entries"][0]["size"], content.len(), "{name}");
    }
    let made = trace(&fixture, "entry");
    let containers: Vec<_> = made
        .iter()
        .map(|event| event["container"].clone())
        .collect();
    assert_eq!(containers, ["gz", "zst", "xz", "bz2", "bz2", "zst", "gz"]);
}

/// Every name of a tar under a packing, with the word for its container.
fn tars() -> Vec<(String, &'static str, Vec<u8>)> {
    let tar = tar(&[
        ("docs/guide.md", Some(b"# Guide\n")),
        ("docs/deep/b.txt", Some(b"below\n")),
        ("top.txt", Some(b"above\n")),
    ]);
    [
        ("tar.gz", "tgz", fixtures::gzip(&tar)),
        ("tar.zst", "tzst", packed("bundle.tar.zst")),
        ("tar.xz", "txz", packed("bundle.tar.xz")),
        ("tar.bz2", "tbz2", packed("bundle.tar.bz2")),
    ]
    .into_iter()
    .flat_map(|(long, short, bytes)| {
        [long, short].map(|ending| (format!("bundle.{ending}"), long, bytes.clone()))
    })
    .collect()
}

#[test]
fn named_file_entries_list_and_open_a_tar_under_every_packing() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let files = tars();
    let planted = planted(
        &fixture,
        &files
            .iter()
            .map(|(name, _, bytes)| (name.as_str(), bytes.clone()))
            .collect::<Vec<_>>(),
    );
    for (archive, (name, container, _)) in planted.iter().zip(&files) {
        let reply = archive.whole().open()["result"].clone();
        assert_eq!(reply["file"]["kind"], "archive", "{name}");
        assert_eq!(reply["listing"], "open", "{name}");
        assert_eq!(reply.get("single"), None, "{name}");
        let file = |name: &str, size: u64| json!({"name":name,"size":size,"modified_ms":TIME});
        assert_eq!(
            without_ids(archive.list(json!({}))),
            json!({"type":"pane_file_entries","container":container,"entries":[
                {"name":"docs","dir":true,"count":2}, file("top.txt", 6)
            ],"more":false}),
            "{name}"
        );
        let docs = archive.folder("docs");
        assert_eq!(names(&docs), ["deep", "guide.md"], "{name}");
        let deep = archive.at("docs/deep/b.txt");
        assert_eq!(deep.whole("pane.file.bytes"), b"below\n", "{name}");
        let guide = archive.at("docs/guide.md").open()["result"].clone();
        assert_eq!(guide["file"]["media_type"], "text/markdown", "{name}");
        assert_eq!(guide["text"]["content"], "# Guide\n", "{name}");
    }
}

#[test]
fn named_file_entries_of_a_file_named_as_a_tar_give_the_single_one_it_is() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let [log, data, words, table] = contents().map(|(name, _, bytes)| (packed(name), bytes));
    let cases = [
        ("a.tar.gz", "a.tar", "gz", &log),
        ("a.tgz", "a", "gz", &log),
        ("a.tar.zst", "a.tar", "zst", &data),
        ("a.tzst", "a", "zst", &data),
        ("a.tar.xz", "a.tar", "xz", &words),
        ("a.txz", "a", "xz", &words),
        ("a.tar.bz2", "a.tar", "bz2", &table),
        ("a.tbz2", "a", "bz2", &table),
        // The same answer where the open told it already.
        ("app.log.gz", "app.log", "gz", &log),
        ("words.txt.xz", "words.txt", "xz", &words),
    ];
    let archives = planted(
        &fixture,
        &cases.map(|(name, _, _, (bytes, _))| (name, bytes.clone())),
    );
    for (archive, (name, inside, container, (_, content))) in archives.iter().zip(cases) {
        let mut expected = json!({"name":inside});
        if container == "gz" {
            expected["modified_ms"] = TIME.into();
        }
        let reply = |entries: Value| {
            json!({
                "type":"pane_file_entries","container":container,"entries":entries,"more":false
            })
        };
        let top = archive.list(json!({}));
        assert_eq!(without_ids(top.clone()), reply(json!([expected])), "{name}");
        let file = archive.at(inside);
        assert_eq!(file.open()["result"]["file"]["kind"], "text", "{name}");
        assert_eq!(file.whole("pane.file.bytes"), *content, "{name}");
        let found = archive.list(json!({"query":inside}));
        assert_eq!(found["entries"][0]["id"], file.id, "{name}");
        assert_eq!(found["entries"][0]["path"], "", "{name}");
        let missed = archive.list(json!({"query":"elsewhere"}));
        assert_eq!(missed, reply(json!([])), "{name}");
        // No folder, so nothing to list below.
        assert_eq!(archive.refusal(json!({"dir":file.id})), "invalid_params");
    }
    let seen: Vec<_> = events(&fixture)
        .iter()
        .map(|event| event["container"].clone())
        .collect();
    assert_eq!(seen[0], "gz");
    assert_eq!(seen[seen.len() - 1], "xz");
}

#[test]
fn named_file_open_of_a_compressed_file_starts_no_helper() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let files = [
        ("zeros.zst", packed("zeros.zst")),
        ("zeros.xz", packed("zeros.xz")),
        ("zeros.tar.xz", packed("zeros.xz")),
        ("zeros.gz", fixtures::gzip(&vec![0; 33 * MIB])),
    ];
    for (archive, (name, _)) in planted(&fixture, &files).iter().zip(&files) {
        let ws_addr = fixture.server.as_ref().unwrap().ws_addr;
        // How often one was seen, and the reply.
        let ask = |method: &str, more: Value| {
            let mut params = json!({"pane_id":archive.pane,"file_id":archive.id});
            let more = more.as_object().unwrap().clone();
            params.as_object_mut().unwrap().extend(more);
            let mut seen = 0;
            thread::scope(|scope| {
                let request = scope.spawn(|| {
                    let mut ws = WsClient::connect(ws_addr, TEST_TOKEN);
                    let reply = raw_reply(&mut ws, method, params);
                    // Time for one that the request would leave behind.
                    thread::sleep(Duration::from_millis(200));
                    reply
                });
                while !request.is_finished() {
                    seen += helpers(&fixture).len();
                }
                let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
                (seen, reply["result"].clone())
            })
        };
        let open = json!({"preview":2,"accept":["entries"]});
        let (seen, reply) = ask("pane.file.open", open);
        assert_eq!((seen, &reply["file"]["kind"]), (0, &json!("archive")));
        if *name == "zeros.xz" {
            // Unpacking does start one, and that one is seen.
            let params = json!({"file_id":reply["single"]["id"]});
            assert_ne!(ask("pane.file.open", params).0, 0);
        }
        // A single file's own listing needs none either.
        if !name.contains("tar") {
            let list = json!({"version":archive.version});
            let (seen, reply) = ask("pane.file.entries", list);
            assert_eq!((seen, reply["entries"].as_array().unwrap().len()), (0, 1));
        }
    }
    assert_eq!(made(&fixture).len(), 1);
}

#[test]
fn named_file_in_a_compressed_one_uses_no_level_of_depth() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let log = packed("app.log.gz");
    let fourth = zip(&[("d.txt", Some(b"four"))]);
    let third = zip(&[
        ("c.txt", Some(b"three")),
        ("app.log.gz", Some(&log)),
        ("fourth.zip", Some(&fourth)),
        ("fourth.zip.gz", Some(&fixtures::gzip(&fourth))),
        ("fourth.tar.xz", Some(&packed("bundle.tar.xz"))),
    ]);
    let second = bzip2(&zip(&[("third.zip.zst", Some(&zstd(&third)))]));
    let first = zip(&[("second.zip.bz2", Some(&second))]);
    let archive = Archive::new(&fixture, "x.zip.gz", &fixtures::gzip(&first));
    let read = |file: &Opened<'_>| file.open()["result"]["text"]["content"].clone();

    let first = archive.single();
    assert_eq!(first.open()["result"]["listing"], "open");
    let second = first.archive().at("second.zip.bz2").archive().single();
    let third = second.archive().at("third.zip.zst").archive().single();
    let third = third.archive();
    let text = third.at("c.txt");
    assert_eq!(read(&text), "three");
    assert_eq!(
        text.open()["result"]["file"]["path"],
        "~/x.zip.gz \u{203a} x.zip \u{203a} second.zip.bz2 \u{203a} second.zip \u{203a} \
         third.zip.zst \u{203a} third.zip \u{203a} c.txt"
    );
    let inside = third.at("app.log.gz").archive().single();
    inside.open();
    assert_eq!(inside.whole("pane.file.bytes").len(), 11_890);
    let deep = third.at("fourth.zip.gz").archive().single();
    for deep in [&third.at("fourth.zip"), &deep, &third.at("fourth.tar.xz")] {
        assert_eq!(code(&deep.open()), "entry_too_deep");
        assert_eq!(deep.archive().refusal(json!({})), "entry_too_deep");
        let plain = deep.call("pane.file.open", json!({"preview":2}));
        assert_eq!(plain["result"]["type"], "pane_file", "{plain}");
    }

    // No level, but not without an end.
    let (mut name, mut bytes) = ("a.txt".to_owned(), b"abc".to_vec());
    for _ in 0..9 {
        name += ".gz";
        bytes = fixtures::gzip(&bytes);
    }
    let mut at = Archive::new(&fixture, &name, &bytes);
    for _ in 0..8 {
        at = at.single().archive();
    }
    assert_eq!(code(&at.whole().open()), "entry_too_deep");
    assert_eq!(at.refusal(json!({})), "entry_too_deep");
}

#[test]
fn named_file_that_inflates_past_the_limit_is_stopped_there() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let zeros = vec![0; 33 * MIB];
    let honest = fixtures::gzip(&zeros);
    let mut lying = honest.clone();
    let end = lying.len() - 4;
    lying[end..].copy_from_slice(&100_u32.to_le_bytes());
    let most = fixtures::gzip(&zeros[..32 * MIB]);
    let one_more = bzip2(&zeros[..32 * MIB + 1]);
    let files = [
        ("honest.gz", honest),
        ("lying.gz", lying),
        ("zeros.zst", packed("zeros.zst")),
        ("zeros.xz", packed("zeros.xz")),
        ("zeros.bz2", packed("zeros.bz2")),
        ("more.bz2", one_more),
        ("most.gz", most),
    ];
    for (archive, (name, _)) in planted(&fixture, &files).iter().zip(&files) {
        let (file, before) = (archive.single(), made(&fixture).len());
        let reply = file.bytes(32 * MIB - 1);
        if *name == "most.gz" {
            assert_eq!(reply["result"]["size"], 32 * MIB, "{name}: {reply}");
            continue;
        }
        assert_eq!(code(&reply), "entry_too_large", "{name}");
        let stopped = [(Value::Null, json!("entry_too_large"))];
        assert_eq!(made(&fixture)[before..], stopped, "{name}");
        let stat = file.call("pane.file.stat", json!({}))["result"].clone();
        assert_eq!(stat.get("size"), None, "{name}: {stat}");
    }
}

#[test]
fn named_file_of_several_streams_is_one_content() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let [log, data, words, table] = contents().map(|(name, _, bytes)| (packed(name), bytes));
    let twice = |(packed, content): &(Vec<u8>, Vec<u8>), between: &[u8], behind: &[u8]| {
        let bytes = [packed, between, packed, behind].concat();
        (bytes, content.repeat(2))
    };
    let whole = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    // The first stream ends inside the first file.
    let (start, end) = whole.split_at(514);
    let files = [
        ("a.gz", twice(&log, b"", b"")),
        ("b.gz", twice(&log, b"", b"behind the last")),
        ("c.gz", twice(&log, b"", &[0; 9000])),
        ("d.zst", twice(&data, b"", b"")),
        ("e.zst", twice(&data, &skipped(20_000), &skipped(3))),
        ("f.zst", (skipped(3), Vec::new())),
        ("g.xz", twice(&words, b"", b"")),
        ("h.xz", twice(&words, &[0; 8], &[0; 4])),
        ("i.bz2", twice(&table, b"", b"")),
        ("j.bz2", twice(&table, b"", &[0; 512])),
    ];
    let archives = planted(
        &fixture,
        &files
            .each_ref()
            .map(|(name, (bytes, _))| (*name, bytes.clone())),
    );
    for (archive, (name, (_, content))) in archives.iter().zip(&files) {
        let file = archive.single();
        file.open();
        assert_eq!(file.whole("pane.file.bytes"), *content, "{name}");
    }
    let tars = [
        ("tar.zst", [zstd(start), skipped(5), zstd(end)].concat()),
        ("tar.bz2", [bzip2(start), bzip2(end)].concat()),
    ];
    for (ending, bytes) in tars {
        let archive = Archive::new(&fixture, &format!("two.{ending}"), &bytes);
        let listing = archive.list(json!({}));
        assert_eq!(names(&listing), ["a.txt", "b.txt"], "{ending}");
        assert_eq!(listing.get("cut"), None, "{ending}");
        assert_eq!(archive.at("b.txt").whole("pane.file.bytes"), b"two");
    }
}

#[test]
fn named_file_tar_gz_reads_members_separated_by_zeros() {
    let whole = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    let (start, end) = whole.split_at(256);
    let bytes = [fixtures::gzip(start), vec![0; 512], fixtures::gzip(end)].concat();
    check_whole_tar_gz(&bytes);
}

#[test]
fn named_file_tar_gz_ignores_bytes_after_its_last_member() {
    let whole = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    let bytes = [fixtures::gzip(&whole).as_slice(), b"behind the last"].concat();
    check_whole_tar_gz(&bytes);
}

#[test]
fn named_file_tar_gz_with_trailing_zeros_is_whole() {
    let whole = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    let bytes = [fixtures::gzip(&whole).as_slice(), &[0; 4]].concat();
    check_whole_tar_gz(&bytes);
}

fn check_whole_tar_gz(bytes: &[u8]) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let archive = Archive::new(&fixture, "bundle.tar.gz", bytes);
    let file = archive.whole();
    let open = file.open();
    let listing = archive.ask(json!({}));
    let legacy = file.call("pane.file.open", json!({"preview":2}));
    let context = format!("open: {open}\nlisting: {listing}\nwithout accept: {legacy}");
    assert_eq!(open["result"]["file"]["kind"], "archive", "{context}");
    assert_eq!(open["result"]["listing"], "open", "{context}");
    assert_eq!(listing["result"]["container"], "tar.gz", "{context}");
    assert_eq!(names(&listing["result"]), ["a.txt", "b.txt"], "{context}");
    assert_eq!(listing["result"].get("cut"), None, "{context}");
    assert_eq!(legacy["result"]["file"]["kind"], "archive", "{context}");
    assert_eq!(legacy["result"].get("listing"), None, "{context}");
    assert_eq!(legacy["result"]["archive"]["format"], "tar.gz", "{context}");
    assert_eq!(names(&legacy["result"]["archive"]), ["a.txt", "b.txt"]);
    assert_eq!(legacy["result"]["archive"]["more"], false, "{context}");
    assert_eq!(archive.at("b.txt").whole("pane.file.bytes"), b"two");
}

#[test]
fn named_file_tar_gz_cut_inside_an_entry_lists_a_partial_archive() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let whole = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    // One header and padded payload, then the second header and one byte of its file.
    let cut = fixtures::gzip(&whole[..1537]);
    let archive = Archive::new(&fixture, "cut.tar.gz", &cut);
    let listing = archive.list(json!({}));
    assert_eq!(names(&listing).first(), Some(&"a.txt"), "{listing}");
    assert_eq!(listing["cut"], true, "{listing}");
    assert_eq!(archive.at("a.txt").whole("pane.file.bytes"), b"one");
    assert_eq!(code(&archive.at("b.txt").open()), "archive_malformed");
}

#[test]
fn named_file_that_asks_for_too_much_memory_to_unpack_is_too_large() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // The first frame of a file is checked like any other.
    let window = windowed(27);
    let second = [windowed(20), window.clone()].concat();
    let tar = tar(&[("a.txt", Some(b"one"))]);
    let files = [
        ("a.txt.xz", packed("dictionary.txt.xz")),
        ("b.txt.zst", window.clone()),
        ("c.txt.zst", second),
        ("a.tar.xz", packed("dictionary.tar.xz")),
        ("b.tar.zst", window.clone()),
        ("c.tar.zst", [zstd(&tar[..1024]), window].concat()),
    ];
    let archives = planted(&fixture, &files);
    for (archive, (name, _)) in archives.iter().zip(&files) {
        if name.contains("tar") {
            assert_eq!(archive.refusal(json!({})), "archive_too_large", "{name}");
        } else {
            let reply = archive.single().open();
            assert_eq!(code(&reply), "archive_too_large", "{name}");
        }
    }
    let archive = Archive::new(&fixture, "fits.zst", &windowed(26));
    let reply = archive.single().open();
    assert_eq!(reply["result"]["text"]["content"], "a", "{reply}");
}

#[test]
fn named_file_that_was_cut_or_damaged_is_never_passed_off_as_whole() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let mut state = 1_u32;
    let noise: Vec<u8> = (0..200_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let mut files = Vec::new();
    for (name, _, _) in contents() {
        let bytes = packed(name);
        files.push((format!("cut-{name}"), bytes[..bytes.len() - 10].to_vec()));
        let mut damaged = bytes;
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xff;
        damaged[middle + 1] ^= 0xff;
        files.push((format!("damaged-{name}"), damaged));
    }
    let files: Vec<_> = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.clone()))
        .collect();
    for (archive, (name, _)) in planted(&fixture, &files).iter().zip(&files) {
        let file = archive.single();
        assert_eq!(code(&file.open()), "archive_malformed", "{name}");
        assert_eq!(code(&file.bytes(0)), "archive_malformed", "{name}");
    }

    // A tar gives the entries that were unpacked until the end.
    let whole = tar(&[("first.txt", Some(b"abc")), ("last.bin", Some(&noise))]);
    let zst = zstd(&whole);
    let cut = Archive::new(&fixture, "cut.tar.zst", &zst[..zst.len() - 10_000]);
    let listing = cut.list(json!({}));
    assert_eq!(names(&listing), ["first.txt", "last.bin"]);
    assert_eq!(listing["cut"], true, "{listing}");
    assert_eq!(cut.at("first.txt").whole("pane.file.bytes"), b"abc");
    assert_eq!(code(&cut.at("last.bin").open()), "archive_malformed");
    // One that ended before its first block says nothing, not even that it is
    // no tar.
    for name in ["bundle.tar.zst", "bundle.tar.xz", "bundle.tar.bz2"] {
        let archive = Archive::new(&fixture, name, &packed(name)[..20]);
        assert_eq!(archive.refusal(json!({})), "archive_malformed", "{name}");
    }
}

#[test]
fn named_file_in_a_compressed_one_is_judged_by_its_own_name() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let log = packed("app.log.gz");
    let files = [("plans.txt.gz", log.clone()), ("free.txt.gz", log)];
    let [plans, free] = planted(&fixture, &files).try_into().ok().unwrap();
    let (locked, open) = (plans.single(), free.single());
    assert_eq!(locked.open()["result"]["type"], "pane_file");
    // This takes the name inside and leaves the one on disk.
    fixture.reload("extra_secrets = [\"plans.txt\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    while code_or_none(&locked.call("pane.file.stat", json!({}))) != Some("entry_refused") {
        assert!(Instant::now() < deadline, "the entry still answers");
        thread::sleep(Duration::from_millis(20));
    }
    for (method, more) in reads() {
        assert_eq!(
            code(&locked.call(method, more)),
            "entry_refused",
            "{method}"
        );
    }
    assert_eq!(open.open()["result"]["type"], "pane_file");
    let log = packed("app.log.gz");
    let files = [
        ("cert.pem.gz", log.clone()),
        // As the listing has it, a path that was packed with backslashes.
        ("app\\.ssh\\config.gz", log),
    ];
    let mut all = planted(&fixture, &files);
    all.push(plans);
    for (archive, inside) in all.iter().zip(["cert.pem", "", "plans.txt"]) {
        let reply = archive.whole().open()["result"].clone();
        assert_eq!(reply["file"]["kind"], "archive", "{reply}");
        assert_eq!(reply.get("single"), None, "{reply}");
        assert_eq!(reply["listing"], "open", "{reply}");
        let listing = archive.list(json!({}));
        let [entry] = &listing["entries"].as_array().unwrap()[..] else {
            panic!("{listing}");
        };
        assert_eq!(entry["secret"], true, "{listing}");
        assert_eq!(entry.get("id"), None, "{listing}");
        assert!(inside.is_empty() || entry["name"] == inside, "{listing}");
    }
}

#[test]
fn named_file_whose_frame_does_not_match_its_checksum_is_damaged() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // As `zstd` packs these few bytes: stored as they are, with their sum.
    let whole = [
        &b"\x28\xb5\x2f\xfd\x04\x58\x69\0\0"[..],
        b"{\"amount\":42}\x41\xe2\xd0\x64",
    ]
    .concat();
    let mut changed = whole.clone();
    let at = changed.len() - 7;
    assert_eq!(changed[at], b'4');
    changed[at] = b'5';
    // The second frame is checked like the first.
    let second = [&whole[..], &changed[..]].concat();
    let mut tar = packed("bundle.tar.zst");
    *tar.last_mut().unwrap() ^= 1;
    let files = [
        ("whole.json.zst", whole),
        ("changed.json.zst", changed),
        ("second.json.zst", second),
        ("bundle.tar.zst", tar),
    ];
    let archives = planted(&fixture, &files);
    let open = |n: usize| archives[n].single().open();
    assert_eq!(open(0)["result"]["text"]["content"], "{\"amount\":42}");
    assert_eq!(code(&open(1)), "archive_malformed");
    assert_eq!(code(&open(2)), "archive_malformed");
    // Like a tar whose gzip has the wrong sum.
    assert_eq!(archives[3].refusal(json!({})), "archive_malformed");
}

/// Two stored blocks, the first of which can say that it is the last.
fn stored_zstd_frame(bytes: &[u8], at: usize, early: bool, checksum: Option<[u8; 4]>) -> Vec<u8> {
    let (first, second) = bytes.split_at(at);
    let block = |bytes: &[u8], last: bool| {
        let head = (bytes.len() as u32) << 3 | u32::from(last);
        [&head.to_le_bytes()[..3], bytes].concat()
    };
    let mut frame = b"\x28\xb5\x2f\xfd\xa0".to_vec();
    frame.extend((bytes.len() as u32).to_le_bytes());
    let (mut first, mut second) = (block(first, early), block(second, true));
    if let Some(checksum) = checksum {
        frame[4] |= 4;
        let last = if early { &mut first } else { &mut second };
        last.extend(checksum);
    }
    [frame, first, second].concat()
}

#[test]
fn named_file_whose_frame_ends_before_its_stated_size_is_cut() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let log = b"log line\n".repeat(200);
    let tar = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    let files = [
        ("whole.log.zst", stored_zstd_frame(&log, 900, false, None)),
        ("early.log.zst", stored_zstd_frame(&log, 900, true, None)),
        ("whole.tar.zst", stored_zstd_frame(&tar, 1024, false, None)),
        ("early.tar.zst", stored_zstd_frame(&tar, 1024, true, None)),
    ];
    let [whole, early, tar, early_tar] = planted(&fixture, &files).try_into().ok().unwrap();
    let whole = whole.single();
    whole.open();
    assert_eq!(whole.whole("pane.file.bytes"), log);
    assert_eq!(code(&early.single().open()), "archive_malformed");
    let listing = tar.list(json!({}));
    assert_eq!(names(&listing), ["a.txt", "b.txt"]);
    assert_eq!(listing.get("cut"), None, "{listing}");
    let listing = early_tar.list(json!({}));
    assert_eq!(names(&listing), ["a.txt"]);
    assert_eq!(listing["cut"], true, "{listing}");
}

#[test]
fn named_file_whose_checksummed_frame_ends_before_its_stated_size_is_cut() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let tar = tar(&[("a.txt", Some(b"one")), ("b.txt", Some(b"two"))]);
    // Use a checksum that disagrees with the bytes in the early last block.
    let cut = stored_zstd_frame(&tar, 1024, true, Some([0; 4]));
    let archive = Archive::new(&fixture, "cut.tar.zst", &cut);
    let listing = archive.list(json!({}));
    assert_eq!(names(&listing), ["a.txt"], "{listing}");
    assert_eq!(listing["cut"], true, "{listing}");
}

#[test]
fn named_file_in_a_gzip_has_its_time_whatever_else_the_header_says() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let log = packed("app.log.gz");
    // A comment longer than what an open reads, put before the file's name.
    let mut long = log[..10].to_vec();
    long[3] = 0x10;
    long.extend([b'c'; 8300]);
    long.push(0);
    let name = log[10..].iter().position(|&byte| byte == 0).unwrap();
    long.extend(&log[10 + name + 1..]);
    let archive = Archive::new(&fixture, "long.log.gz", &long);
    let reply = archive.single().open();
    assert_eq!(reply["result"]["file"]["size"], 11_890, "{reply}");
    assert_eq!(reply["result"]["file"]["modified_ms"], TIME, "{reply}");
}

#[test]
fn named_file_found_to_be_a_single_one_counts_like_any_other() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let wrapped = |layers: usize| {
        let (mut name, mut bytes) = ("a.tzst".to_owned(), zstd(b"words"));
        for _ in 0..layers {
            name += ".gz";
            bytes = fixtures::gzip(&bytes);
        }
        let mut at = Archive::new(&fixture, &name, &bytes);
        for _ in 0..layers {
            at = at.single().archive();
        }
        at
    };
    let last = wrapped(7).at("a").open();
    assert_eq!(last["result"]["text"]["content"], "words", "{last}");
    assert_eq!(wrapped(8).refusal(json!({})), "entry_too_deep");
}

#[test]
fn named_file_with_other_bytes_behind_its_last_stream_opens() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // They start as another stream does, and are none.
    let behind: [&[u8]; 4] = [b"\x1f and more", b"PLUS", b"\xfd7zip", b"Behind"];
    for ((name, _, content), behind) in contents().into_iter().zip(behind) {
        let bytes = [&packed(name), behind].concat();
        let file = Archive::new(&fixture, name, &bytes).single();
        file.open();
        assert_eq!(file.whole("pane.file.bytes"), content, "{name}");
    }
    // Wherever a block that is read ends, the next stream is still found.
    let frame = zstd(b"next");
    let start = zstd(b"first").len() + 8;
    for len in 8192 - start - 7..=8192 - start {
        let bytes = [zstd(b"first"), skipped(len), frame.clone()].concat();
        let file = Archive::new(&fixture, "edge.txt.zst", &bytes).single();
        assert_eq!(file.open()["result"]["text"]["content"], "firstnext");
    }
}
