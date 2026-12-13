use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::*;

#[path = "../../support/named_file_archives.rs"]
mod fixtures;

fn preview(client: &mut Client<'_>, pane: &str, id: &str) -> Value {
    client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2}),
    )
}

#[test]
fn named_file_preview_head_is_opt_in_and_limited_to_256_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let bytes: Vec<u8> = (0..=255).cycle().take(400).collect();
    let cases: &[(&str, &[u8], usize)] = &[
        ("long.bin", &bytes, 256),
        ("short.bin", b"\xf0\0\x01", 3),
        ("empty.bin", b"", 0),
    ];
    let names = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    for (name, bytes, _) in cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &names);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut client = Client::new(&fixture);
    for (name, bytes, head_len) in cases {
        let params = json!({"pane_id":pane,"file_id":marks[*name]});
        let legacy = raw_reply(&mut ws, "pane.file.open", params.clone());
        let old: Value = serde_json::from_str(&legacy).unwrap();
        assert!(result(&old).get("head_b64").is_none(), "{legacy}");
        let mut level_one = params.clone();
        level_one["preview"] = 1.into();
        assert_eq!(legacy, raw_reply(&mut ws, "pane.file.open", level_one));

        let mut level_two = params;
        level_two["preview"] = 2.into();
        let reply = client.both("pane.file.open", level_two);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "other", "{name}");
        assert_eq!(opened["head_b64"], STANDARD.encode(&bytes[..*head_len]));
        assert!(opened.get("text").is_none(), "{opened}");
    }
}

fn animated_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_animated(2, 0).unwrap();
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&[255; 6]).unwrap();
    writer.write_image_data(&[0; 6]).unwrap();
    writer.finish().unwrap();
    bytes
}

#[test]
fn named_file_preview_images_report_original_dimensions_and_animation() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let cases = [
        (
            "still.png",
            images::png(4, 3, [0; 3]),
            "image/png",
            [4, 3],
            false,
        ),
        ("still.jpg", images::jpeg(5, 4), "image/jpeg", [5, 4], false),
        ("still.gif", images::gif(1), "image/gif", [8, 8], false),
        ("moving.gif", images::gif(2), "image/gif", [8, 8], true),
        ("moving.png", animated_png(), "image/png", [2, 1], true),
    ];
    for (name, bytes, ..) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, bytes, ty, px, animated) in cases {
        let id = &marks[name];
        let legacy = client.open(&pane, id, Value::Null);
        assert!(result(&legacy).get("original").is_none());
        assert!(result(&legacy)["image"].get("animated").is_none());
        let reply = preview(&mut client, &pane, id);
        let opened = result(&reply);
        assert_eq!(opened["file"], result(&legacy)["file"], "{name}");
        let mut original = json!({"media_type":ty,"size":bytes.len(),"px":px});
        if animated {
            original["animated"] = true.into();
        }
        assert_eq!(opened["original"], original, "{name}");
        assert_eq!(opened["image"], result(&legacy)["image"], "{name}");
    }
}

fn webp(animated: bool) -> Vec<u8> {
    fn chunk(name: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
        out.extend(name);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if !data.len().is_multiple_of(2) {
            out.push(0);
        }
    }

    let mut body = b"WEBP".to_vec();
    let lossless = [0x2f, 6, 0, 1, 0];
    if animated {
        chunk(b"VP8X", &[2, 0, 0, 0, 6, 0, 0, 4, 0, 0], &mut body);
        chunk(b"ANIM", &[0; 6], &mut body);
        let mut frame = vec![0; 16];
        frame[6] = 6;
        frame[9] = 4;
        chunk(b"VP8L", &lossless, &mut frame);
        chunk(b"ANMF", &frame, &mut body);
        chunk(b"ANMF", &frame, &mut body);
    } else {
        chunk(b"VP8L", &lossless, &mut body);
    }
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((body.len() as u32).to_le_bytes());
    bytes.extend(body);
    bytes
}

fn avif() -> Vec<u8> {
    fn iso_box(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = ((data.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend(name);
        bytes.extend(data);
        bytes
    }
    let mut bytes = iso_box(b"ftyp", b"avif\0\0\0\0avif");
    let ispe = iso_box(b"ispe", b"\0\0\0\0\0\0\0\x17\0\0\0\x13");
    let properties = iso_box(b"iprp", &iso_box(b"ipco", &ispe));
    bytes.extend(iso_box(b"meta", &[&[0; 4][..], &properties].concat()));
    bytes
}

#[test]
fn named_file_preview_original_only_images_stream_the_exact_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut huge = images::jpeg(3, 2);
    let sof = huge
        .windows(2)
        .position(|bytes| bytes == [0xff, 0xc0])
        .unwrap();
    huge[sof + 5..sof + 9].copy_from_slice(&[0xea, 0x60, 0xea, 0x60]);
    let mut huge_gif = images::gif(2);
    huge_gif[6..10].copy_from_slice(&[0x60, 0xea, 0x60, 0xea]);
    let cases = [
        ("moving.webp", webp(true), "image/webp", [7, 5], true),
        ("still.webp", webp(false), "image/webp", [7, 5], false),
        ("original.avif", avif(), "image/avif", [23, 19], false),
        ("oversized.jpg", huge, "image/jpeg", [60_000, 60_000], false),
        (
            "oversized.gif",
            huge_gif,
            "image/gif",
            [60_000, 60_000],
            true,
        ),
    ];
    for (name, bytes, ..) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, bytes, ty, px, animated) in cases {
        let id = &marks[name];
        let legacy = client.open(&pane, id, Value::Null);
        assert_eq!(result(&legacy)["file"]["kind"], "other", "{name}");
        assert!(result(&legacy).get("original").is_none());
        let reply = preview(&mut client, &pane, id);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "image", "{name}");
        assert_eq!(opened["file"]["media_type"], ty);
        assert!(opened.get("image").is_none(), "{name}");
        let mut original = json!({"media_type":ty,"size":bytes.len(),"px":px});
        if animated {
            original["animated"] = true.into();
        }
        assert_eq!(opened["original"], original, "{name}");
        let issued = fixture.request(
            "pane.file.ticket",
            json!({"pane_id":pane,"file_id":id,"version":opened["file"]["version"]}),
        );
        let path = issued["result"]["path"].as_str().expect("image ticket");
        let mut peer = TcpStream::connect(fixture.server.as_ref().unwrap().ws_addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let mut response = Vec::new();
        peer.read_to_end(&mut response).unwrap();
        let end = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&response[..end])
            .unwrap()
            .to_ascii_lowercase();
        assert!(headers.starts_with("http/1.1 200 "), "{headers}");
        assert!(headers
            .lines()
            .any(|line| line == format!("content-type: {ty}")));
        assert_eq!(&response[end + 4..], bytes);
    }
}

#[test]
fn named_file_preview_archive_names_are_verbatim_display_text() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let traversal = "../../.ssh/id_ed25519";
    fs::create_dir_all(fixture.home.join("nested/subdir")).unwrap();
    fs::create_dir(fixture.home.join(".ssh")).unwrap();
    fs::write(fixture.home.join(".ssh/id_ed25519"), b"synthetic sentinel").unwrap();
    let zip = fixtures::zip_with_metadata(
        &[
            (traversal.as_bytes(), 0, &[]),
            (b"z-folder/", 0, &[]),
            (b"a\xff\n\x1b", 1 << 11, &[]),
        ],
        0,
    );
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, traversal.as_bytes(), b'0', b"abc");
    fixtures::tar_entry(&mut tar, b"z-folder/", b'5', b"");
    fixtures::tar_entry(&mut tar, b"a\xff\n\x1b", b'0', b"abc");
    tar.extend([0; 1024]);
    let tgz = fixtures::gzip(&tar);
    let cases = [
        (
            "nested/subdir/items.zip",
            zip.as_slice(),
            "zip",
            315_532_800_000_i64,
        ),
        ("nested/subdir/items.tar", &tar, "tar", 1_700_000_000_000),
        (
            "nested/subdir/items.tar.gz",
            &tgz,
            "tar.gz",
            1_700_000_000_000,
        ),
        ("nested/subdir/items.tgz", &tgz, "tar.gz", 1_700_000_000_000),
    ];
    for (name, bytes, ..) in cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, _, format, stamp) in cases {
        let id = &marks[name];
        let old = client.open(&pane, id, Value::Null);
        assert_eq!(result(&old)["file"]["kind"], "other");
        assert!(result(&old).get("archive").is_none());
        let reply = preview(&mut client, &pane, id);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "archive", "{name}");
        assert_eq!(
            opened["archive"],
            json!({"format":format,"more":false,"entries":[
                {"name":traversal,"size":3,"modified_ms":stamp,"dir":false},
                {"name":"z-folder/","size":0,"modified_ms":stamp,"dir":true},
                {"name":"a���","size":3,"modified_ms":stamp,"dir":false}
            ]}),
            "{name}"
        );
        assert!(opened.get("head_b64").is_none(), "{opened}");
    }
}

#[test]
fn named_file_preview_interrupted_tar_keeps_the_headers_read() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, b"first", b'0', b"abc");
    tar.extend(fixtures::tar_header(b"last", 4096, b'0'));
    tar.extend(b"partial payload");
    let gzip = fixtures::gzip(&tar);
    let cases = [
        ("interrupted.tar", tar, "tar"),
        ("interrupted.tgz", gzip, "tar.gz"),
    ];
    for (name, bytes, _) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = cases.each_ref().map(|case| case.0);
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, _, format) in &cases {
        let reply = preview(&mut client, &pane, &marks[*name]);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "archive", "{name}");
        assert_eq!(
            opened["archive"],
            json!({"format":format,"more":true,"entries":[
                {"name":"first","size":3,"modified_ms":1700000000000_i64,"dir":false},
                {"name":"last","size":4096,"modified_ms":1700000000000_i64,"dir":false}
            ]}),
            "{name}"
        );
    }
}

#[test]
fn named_file_preview_packages_and_damaged_archives_are_other() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let zip = fixtures::zip(&[b"file"], 0);
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, b"file", b'0', b"abc");
    let mut gzip = fixtures::gzip(&tar);
    gzip.pop();
    let cases: &[(&str, &[u8])] = &[
        ("office.docx", &zip),
        ("office.xlsx", &zip),
        ("slides.PPTX", &zip),
        ("application.jar", &zip),
        ("application.apk", &zip),
        ("application.ipa", &zip),
        ("book.epub", &zip),
        ("truncated.zip", &zip[..zip.len() - 1]),
        ("truncated.tar", &tar),
        ("truncated.tgz", &gzip),
        ("compressed.gz", &fixtures::gzip(&tar)),
    ];
    for (name, bytes) in cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, bytes) in cases {
        let reply = preview(&mut client, &pane, &marks[*name]);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "other", "{name}");
        assert!(opened.get("archive").is_none(), "{name}");
        assert_eq!(
            opened["head_b64"],
            STANDARD.encode(&bytes[..bytes.len().min(256)]),
            "{name}"
        );
    }
}

#[test]
fn named_file_preview_tar_checksum_disambiguates_an_overlapping_media_signature() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, b"ID3-notes.txt", b'0', b"abc");
    tar.extend([0; 1024]);
    fs::write(fixture.home.join("notes.tar"), &tar).unwrap();
    let mut audio = [0; 512];
    audio[..3].copy_from_slice(b"ID3");
    audio[257..262].copy_from_slice(b"ustar");
    fs::write(fixture.home.join("track.mp3"), audio).unwrap();
    let marks = listed(&fixture, &pane, &["notes.tar", "track.mp3"]);
    let mut client = Client::new(&fixture);
    let tar = preview(&mut client, &pane, &marks["notes.tar"]);
    assert_eq!(
        result(&tar)["archive"]["entries"][0]["name"],
        "ID3-notes.txt"
    );
    let audio = preview(&mut client, &pane, &marks["track.mp3"]);
    assert_eq!(result(&audio)["file"]["kind"], "audio");
    assert_eq!(result(&audio)["file"]["media_type"], "audio/mpeg");
}

#[test]
fn named_file_preview_archive_count_read_and_reply_budgets_return_partial_indexes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let long_names = b"\"".repeat(2048);
    let cases = [
        (
            "many.zip",
            fixtures::zip(&[b"file".as_slice(); 1001], 0),
            1000,
        ),
        (
            "large-index.zip",
            fixtures::zip(&[b"file".as_slice(); 300], u16::MAX),
            254,
        ),
        (
            "long-names.zip",
            fixtures::zip(&vec![long_names.as_slice(); 1000], 0),
            373,
        ),
    ];
    for (name, bytes, _) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names = cases.iter().map(|case| case.0).collect::<Vec<_>>();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, _, count) in cases {
        let reply = preview(&mut client, &pane, &marks[name]);
        let archive = &result(&reply)["archive"];
        assert_eq!(archive["format"], "zip", "{name}");
        assert_eq!(archive["more"], true, "{name}");
        let entries = archive["entries"].as_array().unwrap();
        assert_eq!(entries.len(), count, "{name}");
        if name == "long-names.zip" {
            assert_eq!(entries[0]["name"].as_str().unwrap().len(), 1024);
        }
    }
}
