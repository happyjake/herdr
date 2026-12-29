use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::*;

#[path = "../../support/named_file_archives.rs"]
pub(in super::super) mod fixtures;

fn preview(client: &mut Client<'_>, pane: &str, id: &str) -> Value {
    client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2}),
    )
}

#[test]
fn named_file_preview_capabilities_include_the_probe_and_byte_places() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pong = fixture.request("ping", json!({}));
    assert_eq!(
        pong["result"]["capabilities"]["named_files"],
        json!({
            "chunk_bytes":783360,"max_bytes":67108864,"preview":2,"ticket_ttl_ms":600000,
            "files":true,"changes":true,"change_marks":true,"file_search":true,"checkouts":true,"work":true,"reach":true,"work_search":true,"named_commits":true,"prompt_pictures":true,"written":true,"tree":true,"history":true,"find_name":true,"stat":true,"byte_places":true,"file_links":true,"bytes":65536,"info":true,"info_tree_text":true,
            "entries":{"folder":500,"max_bytes":33554432,"depth":3}
        })
    );
}

#[test]
fn named_file_preview_classifies_ascii_pdf_before_text() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();

    let stream = "BT /F1 12 Tf 10 40 Td (Hello) Tj ET";
    let content = format!(
        "<< /Length {} >>\nstream\n{stream}\nendstream",
        stream.len()
    );
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 144 72] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>",
        &content,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    let size = offsets.len() + 1;
    writeln!(pdf, "xref\n0 {size}\n0000000000 65535 f ").unwrap();
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    assert!(pdf.is_ascii() && !pdf.contains(&0));

    let notes = "Notes about PDFs\nThey start with %PDF-1.4\n";
    let files = [
        ("document.pdf", pdf.as_slice()),
        ("header.txt", b"%PDF-1.4\n"),
    ];
    for (name, bytes) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    fs::write(fixture.home.join("notes.txt"), notes).unwrap();
    let marks = listed(
        &fixture,
        &pane,
        &["document.pdf", "header.txt", "notes.txt"],
    );
    let mut client = Client::new(&fixture);
    let reply = preview(&mut client, &pane, &marks["notes.txt"]);
    assert_eq!(result(&reply)["file"]["kind"], "text");
    assert_eq!(result(&reply)["text"]["content"], notes);

    for (name, bytes) in files {
        let id = &marks[name];
        let reply = preview(&mut client, &pane, id);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "pdf", "{name}");
        assert_eq!(opened["file"]["media_type"], "application/pdf", "{name}");
        for field in ["text", "image", "head_b64"] {
            assert!(opened.get(field).is_none(), "{name} includes {field}");
        }
        let chunk = client.both(
            "pane.file.chunk",
            json!({"pane_id":pane,"file_id":id,"version":opened["file"]["version"],"offset":0}),
        );
        assert_eq!(
            chunk["result"],
            json!({"type":"pane_file_chunk","offset":0,"bytes_b64":STANDARD.encode(bytes),"eof":true}),
            "{name}"
        );
    }
}

#[test]
fn named_file_preview_ignores_places_on_non_text_kinds() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        (
            "index.zip",
            fixtures::zip(&[b"entry"], 0),
            "archive",
            "archive",
        ),
        ("still.png", images::png(8, 4, [0; 3]), "image", "original"),
        ("moving.gif", images::gif(2), "image", "original"),
        (
            "binary.bin",
            (0..=255).cycle().take(512).collect(),
            "other",
            "head_b64",
        ),
    ];
    for (name, bytes, ..) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &files.each_ref().map(|case| case.0));
    let mut client = Client::new(&fixture);
    for (name, _, kind, field) in files {
        for level in [1, 2] {
            let mut params = json!({"pane_id":pane,"file_id":marks[name],"preview":level});
            let without = client.both("pane.file.open", params.clone());
            let opened = result(&without);
            assert!(opened.get("text").is_none(), "{name} at level {level}");
            assert_eq!(
                opened.get(field).is_some(),
                level == 2,
                "{name} at level {level}"
            );
            if level == 2 {
                assert_eq!(opened["file"]["kind"], kind, "{name}");
                if name == "moving.gif" {
                    assert_eq!(opened["original"]["animated"], true);
                }
            }
            for place in [
                json!({"line":12}),
                json!({"from_byte":5}),
                json!({"before_byte":5}),
            ] {
                params["place"] = place;
                assert_eq!(
                    client.both("pane.file.open", params.clone()),
                    without,
                    "{name} at level {level}"
                );
            }
            params["place"] = json!({"line":12,"from_byte":5});
            assert_eq!(
                client.both("pane.file.open", params)["error"]["code"],
                "invalid_params",
                "{name} at level {level}"
            );
        }
    }
}

#[test]
fn named_file_preview_other_windows_keep_the_file_prefix() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let places = 20_000;
    let mut late_nul = vec![b'a'; places];
    late_nul.extend(b"different bytes\0after the NUL");
    let mut invalid_boundary = vec![b'b'; places];
    invalid_boundary.extend([0x80; 16]);
    invalid_boundary.extend(b"valid tail");
    let files = [
        ("nul.txt", late_nul, places),
        ("invalid.txt", invalid_boundary, places + 7),
    ];
    for (name, bytes, _) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &files.each_ref().map(|case| case.0));
    let mut client = Client::new(&fixture);
    for (name, bytes, at) in files {
        let places = if name == "nul.txt" {
            vec![json!({"from_byte": at}), json!("start")]
        } else {
            vec![json!({"from_byte": at}), json!({"before_byte": at})]
        };
        for place in places {
            let reply = client.both(
                "pane.file.open",
                json!({"pane_id":pane,"file_id":marks[name],"preview":2,"place":place}),
            );
            let opened = result(&reply);
            assert_eq!(opened["file"]["kind"], "other", "{name} at {place}");
            assert!(opened.get("text").is_none(), "{name} at {place}");
            assert_eq!(
                opened["head_b64"],
                STANDARD.encode(&bytes[..256]),
                "{name} at {place}"
            );
        }
    }
}

#[test]
fn named_file_preview_head_is_opt_in_and_limited_to_256_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let bytes: Vec<u8> = (0..=255).cycle().take(400).collect();
    let cases: &[(&str, &[u8], usize)] =
        &[("long.bin", &bytes, 256), ("short.bin", b"\xf0\0\x01", 3)];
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

fn avif_with_profile(profile_len: usize, free_len: usize) -> Vec<u8> {
    fn iso_box(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = ((data.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend(name);
        bytes.extend(data);
        bytes
    }
    let mut bytes = iso_box(b"ftyp", b"avif\0\0\0\0avif");
    if free_len != 0 {
        bytes.extend(iso_box(b"free", &vec![0; free_len]));
    }
    let mut colour = b"prof".to_vec();
    colour.extend((profile_len as u32).to_be_bytes());
    colour.resize(profile_len + 4, 0);
    colour[40..44].copy_from_slice(b"acsp");
    let mut properties = iso_box(b"colr", &colour);
    properties.extend(iso_box(b"ispe", b"\0\0\0\0\0\0\0\x07\0\0\0\x05"));
    let ispe = iso_box(b"ispe", b"\0\0\0\0\0\0\0\x17\0\0\0\x13");
    properties.extend(ispe);
    let mut iprp = iso_box(b"ipco", &properties);
    iprp.extend(iso_box(
        b"ipma",
        b"\0\0\0\0\0\0\0\x02\0\x01\x01\x02\0\x04\x02\x01\x83",
    ));
    let mut meta = vec![0; 4];
    meta.extend(iso_box(b"pitm", b"\0\0\0\0\0\x04"));
    meta.extend(iso_box(b"iprp", &iprp));
    bytes.extend(iso_box(b"meta", &meta));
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
        (
            "lossy.webp",
            b"RIFF\x16\0\0\0WEBPVP8 \x0a\0\0\0\0\0\0\x9d\x01\x2a\x07\0\x05\0".to_vec(),
            "image/webp",
            [7, 5],
            false,
        ),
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
        peer.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let mut peer = std::io::BufReader::new(peer);
        let mut response = Vec::new();
        PeerReader::new(&mut peer, Instant::now() + PEER_DRAIN_TIMEOUT)
            .drain(&mut response)
            .ended("original image response");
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
fn named_file_preview_avif_reports_the_primary_canvas() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let cases = [
        (
            "tiled.avif",
            include_bytes!("fixtures/tiled.avif").to_vec(),
            Some([1024, 768]),
        ),
        (
            "large-canvas.avif",
            include_bytes!("fixtures/large-canvas.avif").to_vec(),
            Some([9000, 9000]),
        ),
        (
            "profile.avif",
            avif_with_profile(9 * 1024, 0),
            Some([23, 19]),
        ),
        (
            "late-meta.avif",
            avif_with_profile(128, 9 * 1024),
            Some([23, 19]),
        ),
        (
            "oversized-meta.avif",
            avif_with_profile(1024 * 1024, 0),
            None,
        ),
    ];
    for (name, bytes, _) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &cases.each_ref().map(|case| case.0));
    let mut client = Client::new(&fixture);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (name, bytes, px) in cases {
        let id = &marks[name];
        let reply = preview(&mut client, &pane, id);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "image", "{name}");
        assert!(opened.get("image").is_none(), "{name}");
        observed.push((name, opened["original"].clone()));
        let mut original = json!({"media_type":"image/avif","size":bytes.len()});
        if let Some(px) = px {
            original["px"] = json!(px);
        }
        expected.push((name, original));
        let issued = fixture.request(
            "pane.file.ticket",
            json!({"pane_id":pane,"file_id":id,"version":opened["file"]["version"]}),
        );
        assert_eq!(issued["result"]["type"], "pane_file_ticket", "{name}");
    }
    assert_eq!(observed, expected);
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
fn named_file_preview_and_ticket_share_the_kind_decision() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let tar = |name: &[u8]| {
        let mut bytes = Vec::new();
        fixtures::tar_entry(&mut bytes, name, b'0', b"abc");
        bytes.extend([0; 1024]);
        bytes
    };
    let mp3 = &include_bytes!("fixtures/frame.mp3")[..2 * 72];
    let aac = include_bytes!("fixtures/audio.aac");

    // Both tar headers also contain a pair of matching MPEG headers.
    let mut id3_tar = tar(b"ID3\x04");
    for offset in [0, 72] {
        id3_tar[10 + offset..14 + offset].copy_from_slice(&mp3[offset..offset + 4]);
    }
    fixtures::tar_checksum(id3_tar.first_chunk_mut().unwrap());
    let mut mpeg_tar = tar(b"\xff\xfb\x90\x64-notes.txt");
    mpeg_tar[417..421].copy_from_slice(b"\xff\xfb\x90\x64");
    fixtures::tar_checksum(mpeg_tar.first_chunk_mut().unwrap());
    let mut weak_tar = mpeg_tar.clone();
    weak_tar[153] = if weak_tar[153] == b'0' { b'1' } else { b'0' };

    // The weak tar magic is inside an ID3 tag. Frame two starts past the sniff prefix.
    let mut tagged_audio = vec![0; 8160];
    tagged_audio[..10].copy_from_slice(b"ID3\x04\0\0\0\0\x3f\x56");
    tagged_audio[257..262].copy_from_slice(b"ustar");
    tagged_audio.extend(mp3);
    let incidental = format!("{}custard", " ".repeat(256));
    let cases = [
        (
            "id3-name.tar",
            id3_tar,
            "archive",
            "application/x-tar",
            "ticket_refused",
        ),
        (
            "mpeg-name.tar",
            mpeg_tar,
            "archive",
            "application/x-tar",
            "ticket_refused",
        ),
        (
            "image-name.tar",
            tar(b"GIF89a-notes.txt"),
            "archive",
            "application/x-tar",
            "ticket_refused",
        ),
        (
            "gif.txt",
            b"GIF89a1234567".to_vec(),
            "text",
            "text/plain",
            "ticket_refused",
        ),
        (
            "words.txt",
            incidental.as_bytes().to_vec(),
            "text",
            "text/plain",
            "ticket_refused",
        ),
        (
            "empty.md",
            Vec::new(),
            "text",
            "text/markdown",
            "ticket_refused",
        ),
        (
            "layer-two.bin",
            b"\xff\xfd\x10\0".to_vec(),
            "other",
            "application/octet-stream",
            "ticket_refused",
        ),
        (
            "single-adts.bin",
            b"\xff\xf9\xd0\x80\x01\x1f\xfc\0".to_vec(),
            "other",
            "application/octet-stream",
            "ticket_refused",
        ),
        (
            "utf16.txt",
            b"\xff\xfeH\0e\0l\0l\0o\0\n\0".to_vec(),
            "other",
            "application/octet-stream",
            "ticket_refused",
        ),
        (
            "weak-mpeg.tar",
            weak_tar,
            "audio",
            "audio/mpeg",
            "pane_file_ticket",
        ),
        (
            "tagged.mp3",
            tagged_audio,
            "audio",
            "audio/mpeg",
            "pane_file_ticket",
        ),
        (
            "frames.mp3",
            mp3.to_vec(),
            "audio",
            "audio/mpeg",
            "pane_file_ticket",
        ),
        (
            "frames.aac",
            aac.to_vec(),
            "audio",
            "audio/aac",
            "pane_file_ticket",
        ),
    ];
    for (name, bytes, ..) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &cases.each_ref().map(|case| case.0));
    let mut client = Client::new(&fixture);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (name, _, kind, media_type, ticket) in &cases {
        let id = &marks[*name];
        let reply = preview(&mut client, &pane, id);
        let opened = result(&reply);
        let issued = fixture.request(
            "pane.file.ticket",
            json!({"pane_id":pane,"file_id":id,"version":opened["file"]["version"]}),
        );
        let answer = issued["error"]
            .get("code")
            .unwrap_or(&issued["result"]["type"]);
        observed.push(json!([
            name,
            opened["file"]["kind"],
            opened["file"]["media_type"],
            answer
        ]));
        expected.push(json!([name, kind, media_type, ticket]));
    }
    assert_eq!(observed, expected);

    let words = preview(&mut client, &pane, &marks["words.txt"]);
    assert_eq!(result(&words)["text"]["content"], incidental);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let empty = json!({"pane_id":pane,"file_id":marks["empty.md"]});
    let legacy = raw_reply(&mut ws, "pane.file.open", empty.clone());
    let mut level_two = empty;
    level_two["preview"] = 2.into();
    assert_eq!(legacy, raw_reply(&mut ws, "pane.file.open", level_two));
    let legacy: Value = serde_json::from_str(&legacy).unwrap();
    assert_eq!(result(&legacy)["text"]["content"], "");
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
