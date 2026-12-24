//! Archives that list their names and open no entry: 7z, rar, pkg and deb.
//!
//! The files in `fixtures/archives` were made by `7z`, `pkgbuild` with
//! `productbuild`, and the compressors the names of the deb files say. A rar
//! is written here, header by header.

use super::*;

fn fixture_bytes(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archives");
    fs::read(folder.join(name)).unwrap()
}

/// 2024-01-02 03:04:05, the time of every entry that has one.
const TIME: i64 = 1_704_164_645;

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn vint(mut number: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while number > 127 {
        bytes.push(number as u8 | 128);
        number >>= 7;
    }
    bytes.push(number as u8);
    bytes
}

/// A RAR 5 block: its header, then the content it packs.
fn block5(kind: u64, fields: &[u8], data: &[u8]) -> Vec<u8> {
    let flags = if data.is_empty() { 0 } else { 2 };
    let mut header = [vint(kind), vint(flags)].concat();
    if flags != 0 {
        header.extend(vint(data.len() as u64));
    }
    header.extend(fields);
    let header = [vint(header.len() as u64), header].concat();
    [&crc(&header).to_le_bytes(), &header[..], data].concat()
}

fn file5(name: &[u8], content: Option<&[u8]>) -> Vec<u8> {
    let data = content.unwrap_or_default();
    let mut fields = vint(if content.is_some() { 2 } else { 3 });
    fields.extend(vint(data.len() as u64));
    fields.extend(vint(0o644));
    fields.extend((TIME as u32).to_le_bytes());
    // Stored, by a Unix system.
    fields.extend([0, 1]);
    fields.extend(vint(name.len() as u64));
    fields.extend(name);
    block5(2, &fields, data)
}

fn rar5(blocks: &[Vec<u8>]) -> Vec<u8> {
    let start = [&b"Rar!\x1a\x07\x01\0"[..], &block5(1, &[0], b"")].concat();
    [start, blocks.concat(), block5(5, &[0], b"")].concat()
}

fn block4(kind: u8, flags: u16, fields: &[u8]) -> Vec<u8> {
    let mut header = vec![kind];
    header.extend(flags.to_le_bytes());
    header.extend((fields.len() as u16 + 7).to_le_bytes());
    header.extend(fields);
    [&(crc(&header) as u16).to_le_bytes(), &header[..]].concat()
}

fn file4(name: &[u8], flags: u16, content: Option<&[u8]>) -> Vec<u8> {
    let data = content.unwrap_or_default();
    let mut fields = Vec::new();
    fields.extend((data.len() as u32).to_le_bytes());
    fields.extend((data.len() as u32).to_le_bytes());
    fields.push(3);
    fields.extend(crc(data).to_le_bytes());
    // 2024-01-02 03:04:04, in steps of two seconds.
    fields.extend([0x82, 0x18, 0x22, 0x58, 29, 0x30]);
    fields.extend((name.len() as u16).to_le_bytes());
    fields.extend(0o644_u32.to_le_bytes());
    fields.extend(name);
    let dir = if content.is_none() { 0xe0 } else { 0 };
    let mut block = block4(0x74, 0x8000 | flags | dir, &fields);
    block.extend(data);
    block
}

fn rar4(blocks: &[Vec<u8>]) -> Vec<u8> {
    let start = [&b"Rar!\x1a\x07\0"[..], &block4(0x73, 0, &[0; 6])].concat();
    [start, blocks.concat(), block4(0x7b, 0x4000, b"")].concat()
}

/// The entries of `plain.7z`, as a rar of either version.
fn rars() -> [Vec<u8>; 2] {
    let contents: [Content<'_>; 7] = [
        ("empty", None),
        (".ssh/config", Some(b"key\n")),
        ("bin/tool", Some(b"tool\n")),
        ("docs/guide/deep/other.md", Some(b"two\n")),
        ("docs/guide/deep/page.md", Some(b"deep\n")),
        ("docs/none.txt", Some(b"")),
        ("notes.txt", Some(b"notes\n")),
    ];
    let four = contents.map(|(name, content)| {
        // This version joins a path with backslashes on every system.
        file4(name.replace('/', "\\").as_bytes(), 0, content)
    });
    let five = contents.map(|(name, content)| file5(name.as_bytes(), content));
    [
        rar4(&[&four[..], &[file4("été.txt".as_bytes(), 0x200, Some(b"e"))]].concat()),
        rar5(&[&five[..], &[file5("été.txt".as_bytes(), Some(b"e"))]].concat()),
    ]
}

fn ar(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    for (name, content) in members {
        let size = content.len();
        writeln!(bytes, "{name:<16}{TIME:<12}0     0     100644  {size:<10}`").unwrap();
        bytes.extend(*content);
        bytes.resize(bytes.len().next_multiple_of(2), b'\n');
    }
    bytes
}

fn deb(control: &[Content<'_>], data: &[Content<'_>]) -> Vec<u8> {
    ar(&[
        ("debian-binary", b"2.0\n"),
        ("control.tar.gz", &fixtures::gzip(&tar(control))),
        ("data.tar", &tar(data)),
    ])
}

/// A flat package: its table of contents, then its parts. `size` is what the
/// table's own size is said to be.
fn xar(toc: &str, size: Option<u64>, heap: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
    encoder.write_all(toc.as_bytes()).unwrap();
    let packed = encoder.finish().unwrap();
    let mut bytes = b"xar!\0\x1c\0\x01".to_vec();
    bytes.extend((packed.len() as u64).to_be_bytes());
    bytes.extend(size.unwrap_or(toc.len() as u64).to_be_bytes());
    bytes.extend([0; 4]);
    bytes.extend(packed);
    bytes.extend(heap);
    bytes
}

/// A package of parts that are stored as they are.
fn pkg(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let (mut toc, mut heap) = ("<xar><toc>".to_owned(), Vec::new());
    for (name, content) in parts {
        let (at, size) = (heap.len(), content.len());
        toc += &format!(
            "<file><name>{name}</name><type>file</type><data><offset>{at}</offset>\
             <length>{size}</length><size>{size}</size>\
             <encoding style=\"application/octet-stream\"/></data></file>"
        );
        heap.extend(*content);
    }
    xar(&(toc + "</toc></xar>"), None, &heap)
}

fn cpio(contents: &[Content<'_>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (name, content) in contents.iter().chain([&("TRAILER!!!", Some(&b""[..]))]) {
        let mode = if content.is_some() {
            0o100644
        } else {
            0o040755
        };
        let content = content.unwrap_or_default();
        let (name_size, size) = (name.len() + 1, content.len());
        write!(
            bytes,
            "070707{0:06o}{0:06o}{mode:06o}{0:06o}{0:06o}{0:06o}{0:06o}{TIME:011o}{name_size:06o}{size:011o}{name}\0",
            0
        )
        .unwrap();
        bytes.extend(content);
    }
    bytes
}

/// A header alone, for a 7z whose own header would be at this place.
fn seven_start(at: u64, len: u64) -> Vec<u8> {
    let place = [at.to_le_bytes(), len.to_le_bytes(), [0; 8]].concat();
    [b"7z\xbc\xaf\x27\x1c\0\x04\0\0\0\0", &place[..20]].concat()
}

/// The files of `xz.deb`, packed so that unpacking them asks for this much
/// memory: 28 is 64 MiB, and 34 is 512 MiB.
fn xz_with_window(window: u8) -> Vec<u8> {
    let deb = fixture_bytes("xz.deb");
    let start = deb.windows(6).rposition(|at| at == b"\xfd7zXZ\0").unwrap();
    let mut xz = deb[start..].to_vec();
    // The block's header: its length, its flags, then the one filter.
    let len = (usize::from(xz[12]) + 1) * 4;
    let filter = xz[12..12 + len - 4]
        .windows(2)
        .position(|at| at == b"\x21\x01")
        .unwrap();
    xz[12 + filter + 2] = window;
    let sum = crc(&xz[12..12 + len - 4]).to_le_bytes();
    xz[12 + len - 4..12 + len].copy_from_slice(&sum);
    xz
}

/// The rows of a listing in short: a folder ends in a slash, a locked entry
/// in an exclamation mark. Checks that only a folder has an id.
fn rows(listing: &Value) -> Vec<String> {
    let entries = listing["entries"].as_array().unwrap();
    entries
        .iter()
        .map(|entry| {
            let (dir, secret) = (entry["dir"] == true, entry["secret"] == true);
            assert_eq!(entry["id"].is_string(), dir && !secret, "{entry}");
            assert_eq!(entry["count"].is_u64(), dir, "{entry}");
            let name = entry["name"].as_str().unwrap();
            let slash = if dir { "/" } else { "" };
            let lock = if secret { "!" } else { "" };
            format!("{name}{slash}{lock}")
        })
        .collect()
}

fn open(archive: &Archive<'_>, accept: Value) -> Value {
    let mut params = json!({"pane_id":archive.pane,"file_id":archive.id,"preview":2});
    if !accept.is_null() {
        params["accept"] = accept;
    }
    archive.fixture.request("pane.file.open", params)["result"].clone()
}

#[test]
fn named_file_open_offers_only_the_names_of_some_archives() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let seven = fixture_bytes("plain.7z");
    let package = fixture_bytes("product.pkg");
    let [rar4, rar5] = rars();
    let deb = fixture_bytes("xz.deb");
    let library = ar(&[("part.o", b"\0\x01\x02")]);
    // A package's first member has one name, which some writers end in a slash.
    let [slash, object, longer] = ["debian-binary/", "debian-binary.o", "debian-binary2"]
        .map(|first| ar(&[(first, b"2.0\n"), ("data.tar", &tar(&[]))]));
    let deb_type = Some("application/vnd.debian.binary-package");
    let cases: [(&str, &[u8], Option<&str>); 13] = [
        ("slash.deb", &slash, deb_type),
        ("object.a", &object, None),
        ("longer.deb", &longer, None),
        ("a.7z", &seven, Some("application/x-7z-compressed")),
        ("b.rar", &rar4, Some("application/vnd.rar")),
        ("c.cbr", &rar5, Some("application/vnd.rar")),
        ("d.pkg", &package, Some("application/x-xar")),
        ("e.deb", &deb, Some("application/vnd.debian.binary-package")),
        // Its header is at the end, which is missing.
        ("torn.7z", &seven[..seven.len() - 1], None),
        // The same bytes can be another program's archive.
        ("f.xar", &package, None),
        ("g.a", &library, None),
        ("h.rar", b"Rar!\x1a\x07\x02\0", None),
        ("i.deb", b"!<arch>\n\0", None),
    ];
    for (name, bytes, _) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let archives = Archive::all(&fixture, &cases.map(|case| case.0));
    for (archive, (name, _, media_type)) in archives.iter().zip(cases) {
        let plain = open(archive, Value::Null);
        assert_eq!(plain["file"]["kind"], "other", "{name}");
        assert_eq!(
            plain["file"]["media_type"], "application/octet-stream",
            "{name}"
        );
        assert!(plain["head_b64"].is_string(), "{name}");
        assert_eq!(open(archive, json!(["info"])), plain, "{name}");
        let asked = open(archive, json!(["entries"]));
        let Some(media_type) = media_type else {
            assert_eq!(asked, plain, "{name}");
            assert_eq!(archive.refusal(json!({})), "archive_malformed", "{name}");
            continue;
        };
        let mut file = plain["file"].clone();
        file["kind"] = "archive".into();
        file["media_type"] = media_type.into();
        assert_eq!(
            asked,
            json!({"type":"pane_file","file":file,"listing":"names"}),
            "{name}"
        );
    }
}

#[test]
fn named_file_entries_list_the_names_of_a_7z_and_a_rar() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let [rar4, rar5] = rars();
    let cases = [
        ("plain.7z", "7z", fixture_bytes("plain.7z"), TIME, false),
        // Only the contents of this one are encrypted.
        ("locked.7z", "7z", fixture_bytes("locked.7z"), TIME, false),
        ("four.rar", "rar", rar4, TIME - 1, true),
        ("five.rar", "rar", rar5, TIME, true),
    ];
    for (name, container, bytes, time, packed) in cases {
        let archive = Archive::new(&fixture, name, &bytes);
        let top = archive.list(json!({}));
        assert_eq!(
            rows(&top),
            [".ssh/!", "bin/", "docs/", "empty/", "notes.txt", "été.txt"],
            "{name}"
        );
        assert_eq!(top["container"], container);
        assert_eq!(top["more"], false);
        assert!(top.get("cut").is_none(), "{name}");
        let total = (container == "7z").then_some(13);
        assert_eq!(top["total"].as_u64(), total, "{name}");
        assert_eq!(entry(&top, "docs")["count"], 2);

        let deep = archive.folder("docs/guide/deep");
        assert_eq!(rows(&deep), ["other.md", "page.md"], "{name}");
        let mut page = json!({"name":"page.md","size":5,"modified_ms":time * 1000});
        if packed {
            page["packed"] = 5.into();
        }
        assert_eq!(entry(&deep, "page.md"), &page, "{name}");
        assert_eq!(rows(&archive.folder("empty")), [""; 0]);
        let none = archive.folder("docs");
        assert_eq!(entry(&none, "none.txt")["size"], 0, "{name}");

        let found = archive.list(json!({"query":"o"}));
        assert_eq!(
            rows(&found),
            [
                "docs/",
                "config!",
                "none.txt",
                "notes.txt",
                "other.md",
                "tool"
            ],
            "{name}"
        );
        assert_eq!(entry(&found, "other.md")["path"], "docs/guide/deep");
        assert!(found.get("total").is_none());

        // A folder's id is no file's, whatever reads it.
        let id = entry(&top, "docs")["id"].clone();
        for method in ["pane.file.open", "pane.file.bytes", "pane.file.stat"] {
            let reply = fixture.request(
                method,
                json!({"pane_id":archive.pane,"file_id":id,"version":archive.version,"offset":0}),
            );
            assert_eq!(reply["error"]["code"], "invalid_params", "{method} {reply}");
        }
    }
}

#[test]
fn named_file_entries_tell_apart_names_that_show_the_same_in_a_names_only_archive() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let names = [&b"a\xfe/one.txt"[..], b"a\xff/two.txt"];
    // The packed writing of a version 4 name can hold half of a pair.
    let halves = [
        &b"??one.txt\0\0\xac\x00\xd8\x5c\x00\x05"[..],
        b"??two.txt\0\0\xac\x01\xd8\x5c\x00\x05",
    ];
    let tar: Vec<_> = names
        .iter()
        .flat_map(|name| {
            let mut entry = Vec::new();
            fixtures::tar_entry(&mut entry, name, b'0', b"abc");
            entry
        })
        .collect();
    let start = ("debian-binary", &b"2.0\n"[..]);
    let cases = [
        (
            "five.rar",
            rar5(&names.map(|name| file5(name, Some(b"abc")))),
        ),
        (
            "four.rar",
            rar4(&halves.map(|name| file4(name, 0x200, Some(b"abc")))),
        ),
        ("a.deb", ar(&[start, ("data.tar", &tar)])),
    ];
    for (name, bytes) in cases {
        let archive = Archive::new(&fixture, name, &bytes);
        let top = archive.list(json!({}));
        let folders = top["entries"].as_array().unwrap();
        assert_eq!(folders.len(), 2, "{name}: {top}");
        assert_eq!(folders[0]["name"], folders[1]["name"], "{name}");
        let held = [0, 1].map(|at| rows(&archive.list(json!({"dir":folders[at]["id"]}))));
        assert_eq!(held, [["one.txt"], ["two.txt"]], "{name}");
    }
}

#[test]
fn named_file_entries_list_what_a_package_installs() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let names = ["xz.deb", "zst.deb", "bz2.deb", "lzma.deb"];
    for name in names {
        let archive = Archive::new(&fixture, name, &fixture_bytes(name));
        let top = archive.list(json!({}));
        assert_eq!(rows(&top), ["DEBIAN/", "usr/"], "{name}");
        assert_eq!(top["container"], "deb");
        assert!(top.get("total").is_none() && top.get("cut").is_none());
        assert_eq!(rows(&archive.folder("DEBIAN")), ["control", "postinst"]);
        let deep = archive.folder("usr/share/doc/tool/deep");
        assert_eq!(
            entry(&deep, "page.md"),
            &json!({"name":"page.md","size":5,"modified_ms":TIME * 1000}),
            "{name}"
        );
        assert_eq!(
            rows(&archive.folder("usr/share/doc/tool")),
            ["deep/", ".env!"]
        );
        assert_eq!(
            rows(&archive.list(json!({"query":"tool"}))),
            ["tool/", "tool"]
        );
    }

    let product = Archive::new(&fixture, "product.pkg", &fixture_bytes("product.pkg"));
    let top = product.list(json!({}));
    assert_eq!(rows(&top), ["comp.pkg/", "Distribution"]);
    assert_eq!(top["container"], "pkg");
    assert!(top.get("total").is_none() && top.get("cut").is_none());
    let part = product.folder("comp.pkg");
    assert_eq!(rows(&part), ["Payload/", "Scripts/", "Bom", "PackageInfo"]);
    assert_eq!(entry(&part, "PackageInfo")["size"], 550);
    let deep = product.folder("comp.pkg/Payload/usr/local/share/docs/guide/deep");
    assert_eq!(rows(&deep), ["other.md", "page.md"]);
    assert_eq!(entry(&deep, "page.md")["size"], 5);
    assert_eq!(rows(&product.folder("comp.pkg/Scripts")), ["postinstall"]);
    let found = product.list(json!({"query":"tool"}));
    assert_eq!(rows(&found), ["tool"]);
    assert_eq!(found["entries"][0]["path"], "comp.pkg/Payload/usr/local");

    let name = "xz-payload.pkg";
    let latest = Archive::new(&fixture, name, &fixture_bytes(name));
    assert_eq!(
        rows(&latest.list(json!({}))),
        ["Payload/", "Bom", "PackageInfo"]
    );
    assert_eq!(
        rows(&latest.folder("Payload/usr/local")),
        ["share/", "tool"]
    );
}

#[test]
fn named_file_entries_show_a_payload_that_does_not_read_as_a_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let payload = cpio(&[(".", None), ("./bin/tool", Some(b"abc"))]);
    let gzip = fixtures::gzip(&payload);
    let info: (&str, &[u8]) = ("PackageInfo", b"<pkg-info/>");
    let cases: [(&str, &[u8], &[&str]); 4] = [
        ("stored.pkg", &payload, &["Payload/", "PackageInfo"]),
        ("gzip.pkg", &gzip, &["Payload/", "PackageInfo"]),
        ("other.pkg", b"another packing", &["PackageInfo", "Payload"]),
        ("tiny.pkg", b"?", &["PackageInfo", "Payload"]),
    ];
    for (name, payload, expected) in cases {
        let archive = Archive::new(&fixture, name, &pkg(&[info, ("Payload", payload)]));
        let top = archive.list(json!({}));
        assert_eq!(rows(&top), expected, "{name}");
        assert!(top.get("cut").is_none(), "{name}");
        if expected[0] == "Payload/" {
            assert_eq!(rows(&archive.folder("Payload/bin")), ["tool"]);
        } else {
            assert_eq!(entry(&top, "Payload")["size"], payload.len());
        }
    }
}

#[test]
fn named_file_entries_show_a_payload_without_files_as_an_empty_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let info: (&str, &[u8]) = ("PackageInfo", b"<pkg-info/>");
    let nothing = cpio(&[]);
    let cases = [
        ("nothing.pkg", nothing.clone()),
        ("gzip.pkg", fixtures::gzip(&nothing)),
        ("top.pkg", cpio(&[(".", None)])),
    ];
    for (name, payload) in cases {
        let parts = [info, ("Payload", &payload), ("Scripts", &payload)];
        let archive = Archive::new(&fixture, name, &pkg(&parts));
        let top = archive.list(json!({}));
        assert_eq!(
            rows(&top),
            ["Payload/", "Scripts/", "PackageInfo"],
            "{name}"
        );
        assert!(top.get("cut").is_none(), "{name}");
        for part in ["Payload", "Scripts"] {
            let mut shown = entry(&top, part).clone();
            shown.as_object_mut().unwrap().remove("id");
            assert_eq!(shown, json!({"name":part,"dir":true,"count":0}), "{name}");
            assert!(rows(&archive.folder(part)).is_empty(), "{name}");
        }
    }
}

#[test]
fn named_file_entries_say_when_the_names_are_behind_a_password() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let hidden4 = [
        &b"Rar!\x1a\x07\0"[..],
        &block4(0x73, 0x80, &[0; 6]),
        &[0x5a; 64],
    ]
    .concat();
    let hidden5 = [
        &b"Rar!\x1a\x07\x01\0"[..],
        &block5(4, &[0; 19], b""),
        &[0x5a; 64],
    ]
    .concat();
    let open4 = rar4(&[file4(b"a.txt", 4, Some(b"0123456789abcdef"))]);
    for (name, bytes) in [
        ("hidden.7z", fixture_bytes("hidden.7z")),
        ("four.rar", hidden4),
        ("five.rar", hidden5),
    ] {
        let archive = Archive::new(&fixture, name, &bytes);
        assert_eq!(open(&archive, json!(["entries"]))["listing"], "names");
        assert_eq!(archive.refusal(json!({})), "archive_encrypted", "{name}");
        let refusal = archive.refusal(json!({"query":"a"}));
        assert_eq!(refusal, "archive_encrypted", "{name}");
    }
    assert!(events(&fixture)
        .iter()
        .all(|event| event["outcome"] == "archive_encrypted" && event["container"].is_string()));
    let archive = Archive::new(&fixture, "open.rar", &open4);
    assert_eq!(rows(&archive.list(json!({}))), ["a.txt"]);
}

#[test]
fn named_file_entries_list_the_names_an_interrupted_archive_holds() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // Content that does not pack.
    let mut state = 1_u32;
    let noise: Vec<u8> = (0..3000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let contents: [Content<'_>; 2] = [("first.txt", Some(b"abc")), ("last.bin", Some(&noise))];
    let four = rar4(&contents.map(|(name, content)| file4(name.as_bytes(), 0, content)));
    let five = rar5(&contents.map(|(name, content)| file5(name.as_bytes(), content)));
    let part = rar4(&[file4(b"last.bin", 2, Some(b"abc"))]);
    let deb = deb(&[("control", Some(b"abc"))], &contents);
    // Inside the checksum of the control files.
    let control = deb.windows(8).position(|at| at == b"data.tar").unwrap() - 8;
    let payload = fixtures::gzip(&cpio(&contents));
    let pkg = pkg(&[("Bom", b"abc"), ("Payload", &payload)]);
    let short = |bytes: &[u8]| bytes[..bytes.len() - 1000].to_vec();
    let end = five.len() - block5(5, &[0], b"").len();
    let both = ["first.txt", "last.bin"];
    let cases: [(&str, Vec<u8>, &str, &[&str]); 9] = [
        ("content.rar", short(&four), "", &both),
        ("content5.rar", short(&five), "", &both),
        ("no-end5.rar", five[..end].to_vec(), "", &both),
        ("volume.rar", part, "", &both[1..]),
        (
            "content.deb",
            short(&deb),
            "",
            &["DEBIAN/", both[0], both[1]],
        ),
        (
            "control.deb",
            deb[..control].to_vec(),
            "DEBIAN",
            &["control"],
        ),
        ("content.pkg", short(&pkg), "Payload", &both),
        (
            "no-payload.pkg",
            pkg[..pkg.len() - payload.len()].to_vec(),
            "",
            &["Bom", "Payload"],
        ),
        ("bare.rar", b"Rar!\x1a\x07\0".to_vec(), "", &[]),
    ];
    for (name, bytes, folder, expected) in cases {
        let archive = Archive::new(&fixture, name, &bytes);
        let listing = if folder.is_empty() {
            archive.list(json!({}))
        } else {
            archive.folder(folder)
        };
        assert_eq!(rows(&listing), expected, "{name}");
        // Older versions end a rar with its last entry.
        let cut = name != "bare.rar";
        assert_eq!(listing.get("cut").is_some(), cut, "{name}");
        assert!(listing.get("total").is_none(), "{name}");
    }
}

#[test]
fn named_file_entries_refuse_damaged_names() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let files4 = [file4(b"a", 0, Some(b"abc")), file4(b"b", 0, Some(b"abc"))];
    let files5 = [file5(b"a", Some(b"abc")), file5(b"b", Some(b"abc"))];
    // The type of the second file's block, then a name past its header.
    let mut kind4 = rar4(&files4);
    let second = 7 + 13 + files4[0].len();
    kind4[second + 2] = 1;
    let mut name4 = rar4(&files4);
    name4[second + 26] = 200;
    let mut name5 = rar5(&files5);
    let at = name5.windows(2).rposition(|at| at == b"\x01b").unwrap();
    name5[at] = 100;
    let data = tar(&[("first", Some(b"abc")), ("last", Some(b"abc"))]);
    let mut damaged = data.clone();
    damaged[1024] ^= 1;
    let start = ("debian-binary", &b"2.0\n"[..]);
    let mut payload = cpio(&[("a", Some(b"abc")), ("b", Some(b"abc"))]);
    payload[76 + 2 + 3] = b'X';
    let mut seven = fixture_bytes("plain.7z");
    let header = seven.len() - 34;
    assert_eq!(seven[header], 0x17);
    seven[header] = 0x16;
    let nameless = "<xar><toc><file><type>file</type></file></toc></xar>";
    // More than a table may hold, whatever it says of itself.
    let padding = " ".repeat(16 * 1024 * 1024);
    let larger = format!("<xar><toc><file><name>a</name></file>{padding}</toc></xar>");
    let cases = [
        ("kind4.rar", kind4),
        ("name4.rar", name4),
        ("name5.rar", name5),
        ("damaged.deb", ar(&[start, ("data.tar", &damaged)])),
        ("packing.deb", ar(&[start, ("data.tar.new", &data)])),
        ("no-files.deb", ar(&[start, ("other", b"\0")])),
        ("payload.pkg", pkg(&[("Payload", &payload)])),
        ("nameless.pkg", xar(nameless, None, b"")),
        ("larger.pkg", xar(&larger, Some(100), b"")),
        ("open.pkg", xar("<xar><toc><file>", None, b"")),
        ("header.7z", seven),
    ];
    for (name, bytes) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let archives = Archive::all(&fixture, &cases.each_ref().map(|case| case.0));
    for (archive, (name, _)) in archives.iter().zip(&cases) {
        assert_eq!(
            open(archive, json!(["entries"]))["listing"],
            "names",
            "{name}"
        );
        assert_eq!(archive.refusal(json!({})), "archive_malformed", "{name}");
    }
}

#[test]
fn named_file_entries_of_a_package_come_from_every_frame_of_its_files() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let data = tar(&[("one.txt", Some(b"one")), ("two.txt", Some(b"two"))]);
    let frame = |bytes: &[u8]| {
        use ruzstd::encoding::{compress_to_vec, CompressionLevel};
        compress_to_vec(bytes, CompressionLevel::Fastest)
    };
    // Some writers put a frame between that a decoder skips.
    let skipped = b"\x50\x2a\x4d\x18\x03\0\0\0abc";
    let (start, end) = data.split_at(1024);
    let packed = [&frame(start), &skipped[..], &frame(end)].concat();
    // Bytes behind the last one that start no other are not content.
    let behind = [&packed[..], b"PLUS"].concat();
    let start = ("debian-binary", &b"2.0\n"[..]);
    for (name, packed) in [("frames.deb", packed), ("behind.deb", behind)] {
        let deb = ar(&[start, ("data.tar.zst", &packed)]);
        let archive = Archive::new(&fixture, name, &deb);
        let listing = archive.list(json!({}));
        assert_eq!(names(&listing), ["one.txt", "two.txt"], "{name}");
        assert_eq!(listing.get("cut"), None, "{name}");
    }
}

#[test]
fn named_file_entries_past_the_limits_of_a_names_only_archive_are_refused() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let long = "x".repeat(4097);
    let start = ("debian-binary", &b"2.0\n"[..]);
    // Elements that name nothing, so that only their depth counts.
    let deep = "<x>".repeat(200) + &"</x>".repeat(200);
    let piece = [
        &b"pbzx\0\0\0\0\x01\0\0\0"[..],
        &(1_u64 << 24).to_be_bytes(),
        &(32_u64 * 1024 * 1024 + 1).to_be_bytes(),
    ]
    .concat();
    let cases = [
        (
            "name4.rar",
            rar4(&[file4(long.as_bytes(), 0, Some(b"abc"))]),
        ),
        ("name5.rar", rar5(&[file5(long.as_bytes(), Some(b"abc"))])),
        ("name.pkg", pkg(&[(&long, b"abc")])),
        ("toc.pkg", xar("<xar/>", Some(16 * 1024 * 1024 + 1), b"")),
        (
            "deep.pkg",
            xar(&format!("<xar><toc>{deep}</toc></xar>"), None, b""),
        ),
        (
            "payload.pkg",
            pkg(&[("Payload", &cpio(&[(&long, Some(b"abc"))]))]),
        ),
        ("piece.pkg", pkg(&[("Payload", &piece)])),
        (
            "window.deb",
            ar(&[start, ("data.tar.xz", &xz_with_window(34))]),
        ),
        // A frame that asks for 128 MiB, and its last block, which is empty.
        (
            "window-zst.deb",
            ar(&[start, ("data.tar.zst", b"\x28\xb5\x2f\xfd\0\x88\x01\0\0")]),
        ),
    ];
    // The largest window the usual presets ask for is within the limit.
    let preset = ar(&[start, ("data.tar.xz", &xz_with_window(28))]);
    let preset = Archive::new(&fixture, "preset.deb", &preset);
    assert_eq!(rows(&preset.list(json!({}))), ["usr/"]);
    for (name, bytes) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    // A header one byte past the limit, all holes.
    let limit = 32 * 1024 * 1024;
    let seven = fs::File::create(fixture.home.join("header.7z")).unwrap();
    (&seven).write_all(&seven_start(0, limit + 1)).unwrap();
    seven.set_len(32 + limit + 1).unwrap();
    // 40 MB that inflate to 40 GB.
    let mut head = Vec::new();
    fixtures::tar_entry(&mut head, b"first", b'0', b"abc");
    head.extend(fixtures::tar_header(b"zeros", 7 << 30, b'0'));
    let member = fixtures::gzip(&vec![0; 16 * 1024 * 1024]);
    let data = [fixtures::gzip(&head), member.repeat(2560)].concat();
    fs::write(
        fixture.home.join("slow.deb"),
        ar(&[start, ("data.tar.gz", &data)]),
    )
    .unwrap();

    let names: Vec<_> = cases
        .iter()
        .map(|case| case.0)
        .chain(["header.7z", "slow.deb"])
        .collect();
    for (archive, name) in Archive::all(&fixture, &names).iter().zip(names) {
        assert_eq!(archive.refusal(json!({})), "archive_too_large", "{name}");
    }
}
