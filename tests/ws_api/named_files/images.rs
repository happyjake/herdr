use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::borrow::Cow;
use std::io::Cursor;
use zune_jpeg::{zune_core::bytestream::ZCursor, JpegDecoder};

use super::*;

pub(super) fn png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut encoder = encoder.write_header().unwrap();
    let mut writer = encoder.stream_writer().unwrap();
    let row = color.repeat(width as usize);
    for _ in 0..height {
        writer.write_all(&row).unwrap();
    }
    writer.finish().unwrap();
    encoder.finish().unwrap();
    out
}

pub(super) fn jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut data = Vec::new();
    jpeg_encoder::Encoder::new(&mut data, 85)
        .encode(
            &[220, 40, 50].repeat(width as usize * height as usize),
            width,
            height,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
    data
}

pub(super) fn gif(frames: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut bytes, 8, 8, &[255, 0, 0, 0, 0, 255]).unwrap();
        let red = [0; 64];
        let blue = [1; 64];
        for index in 0..frames {
            encoder
                .write_frame(&gif::Frame {
                    width: 8,
                    height: 8,
                    delay: 10,
                    buffer: Cow::Borrowed(if index == 0 { &red } else { &blue }),
                    ..gif::Frame::default()
                })
                .unwrap();
        }
    }
    bytes
}

fn open_image(client: &mut Client<'_>, pane: &str, id: &str, width: u32) -> Value {
    client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"width_px":width}),
    )
}

pub(super) fn check_image(reply: &Value, px: [u32; 2], source_px: [u32; 2]) -> Vec<u8> {
    let opened = result(reply);
    assert_eq!(opened["file"]["kind"], "image", "{opened}");
    assert!(opened.get("text").is_none());
    let image = &opened["image"];
    assert_eq!(image["px"], json!(px));
    assert_eq!(image["source_px"], json!(source_px));
    let bytes = STANDARD
        .decode(image["data_b64"].as_str().unwrap())
        .unwrap();
    match image["media_type"].as_str().unwrap() {
        "image/jpeg" => {
            let mut jpeg = JpegDecoder::new(ZCursor::new(&bytes));
            let rgb = jpeg.decode().unwrap();
            assert_eq!(jpeg.dimensions(), Some((px[0] as usize, px[1] as usize)));
            rgb.chunks_exact(3)
                .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
                .collect()
        }
        "image/png" => {
            let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
            let mut rgba = vec![0; reader.output_buffer_size()];
            let info = reader.next_frame(&mut rgba).unwrap();
            assert_eq!([info.width, info.height], px);
            assert_eq!(info.color_type, png::ColorType::Rgba);
            rgba
        }
        other => panic!("unexpected encoded image type {other}"),
    }
}

pub(super) fn assert_red(pixels: &[u8], alpha: u8) {
    for index in [0, 19, 63] {
        let [r, g, b, a] = pixels[index * 4..(index + 1) * 4].try_into().unwrap();
        assert!(
            r > 233 && g < 18 && b < 18 && u8::abs_diff(a, alpha) <= 1,
            "{r},{g},{b},{a}"
        );
    }
}

#[test]
fn named_file_images_scale_like_pane_pictures_and_never_enlarge() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    for (name, bytes) in [
        ("wide.txt", png(192, 96, [220, 40, 50])),
        ("jpeg.png", jpeg(192, 96)),
        ("one.png", png(1, 1, [220, 40, 50])),
        ("tall.png", png(1, 20_000, [220, 40, 50])),
    ] {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(
        &fixture,
        &pane,
        &["wide.txt", "jpeg.png", "one.png", "tall.png"],
    );
    let mut client = Client::new(&fixture);
    for (name, source_type) in [("wide.txt", "image/png"), ("jpeg.png", "image/jpeg")] {
        let reply = open_image(&mut client, &pane, &marks[name], 65);
        assert_eq!(result(&reply)["file"]["media_type"], source_type);
        assert_eq!(
            check_image(&reply, [128, 64], [192, 96]).len(),
            128 * 64 * 4
        );
    }
    check_image(
        &open_image(&mut client, &pane, &marks["one.png"], 4000),
        [1, 1],
        [1, 1],
    );
    check_image(
        &open_image(&mut client, &pane, &marks["tall.png"], 1024),
        [1, 2500],
        [1, 20_000],
    );
}

#[test]
fn named_file_images_decode_first_frames_and_cope_with_hostile_inputs() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let many = gif(320);
    let mut damaged_tail = gif(1);
    damaged_tail.pop().unwrap();
    damaged_tail.extend_from_slice(b"\x2c\x00");
    let mut large_text_chunk = Vec::new();
    let mut encoder = png::Encoder::new(&mut large_text_chunk, 8, 8);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .add_text_chunk("Comment".into(), "x".repeat(2 * 1024 * 1024))
        .unwrap();
    {
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[255, 0, 0].repeat(64)).unwrap();
    }
    let mut oversized = Vec::new();
    // Only the dimensions are large; there is no expanded pixel fixture.
    {
        let mut encoder = png::Encoder::new(&mut oversized, 8001, 8000);
        encoder.set_color(png::ColorType::Rgb);
        drop(encoder.write_header().unwrap());
    }
    let mut truncated = png(8, 8, [255, 0, 0]);
    truncated.truncate(40);
    let inputs: &[(&str, &[u8], Option<u8>)] = &[
        ("many.gif", &many, Some(255)),
        ("damaged-tail.gif", &damaged_tail, Some(255)),
        (
            "interlaced.png",
            include_bytes!("fixtures/interlaced.png"),
            Some(255),
        ),
        ("cmyk.jpg", include_bytes!("fixtures/cmyk.jpg"), Some(255)),
        (
            "progressive.jpg",
            include_bytes!("fixtures/progressive.jpg"),
            Some(255),
        ),
        ("large-text.png", &large_text_chunk, Some(255)),
        ("oversized.png", &oversized, None),
        ("truncated.png", &truncated, None),
    ];
    for (name, bytes, _) in inputs {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = inputs.iter().map(|row| row.0).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, _, alpha) in inputs {
        let reply = open_image(&mut client, &pane, &marks[*name], 64);
        if let Some(alpha) = alpha {
            assert_red(&check_image(&reply, [8, 8], [8, 8]), *alpha);
        } else {
            let opened = result(&reply);
            assert_eq!(opened["file"]["kind"], "other");
            assert_eq!(opened["file"]["media_type"], "image/png");
            assert!(opened.get("image").is_none());
        }
        assert_eq!(fixture.request("ping", json!({}))["result"]["type"], "pong");
    }
}

#[test]
fn named_file_svg_sends_the_whole_document_if_it_fits() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let svg = "\u{feff}<?xml version='1.0'?>\n<!-- header -->\n<!DOCTYPE svg [<!ENTITY a '>'>]><svg><script>keep text</script></svg>";
    let mentioned = "An example of an SVG root is <svg/>.";
    // The source is smaller than 1 MiB, but JSON string escaping pushes
    // this SVG beyond the response budget.
    let oversize = format!("<svg>{}</svg>", "\"\"".repeat(300_000));
    for (name, source) in [
        ("drawing.txt", svg),
        ("mentions.svg", mentioned),
        ("long.svg", &oversize),
    ] {
        fs::write(fixture.home.join(name), source).unwrap();
    }
    let marks = listed(
        &fixture,
        &pane,
        &["drawing.txt", "mentions.svg", "long.svg"],
    );
    let mut client = Client::new(&fixture);
    let reply = client.open(&pane, &marks["drawing.txt"], json!("end"));
    let opened = result(&reply);
    assert_eq!(opened["file"]["kind"], "svg");
    assert_eq!(opened["file"]["media_type"], "image/svg+xml");
    assert_eq!(
        opened["text"],
        json!({
            "content": svg, "start_byte": 0, "end_byte": svg.len(), "first_line": 1,
            "more_before": false, "more_after": false,
        })
    );
    assert!(opened.get("image").is_none());
    assert_eq!(
        result(&client.open(&pane, &marks["mentions.svg"], Value::Null))["file"]["kind"],
        "text"
    );
    let reply = client.open(&pane, &marks["long.svg"], json!("start"));
    let opened = result(&reply);
    assert_eq!(opened["file"]["kind"], "text");
    let end = opened["text"]["end_byte"].as_u64().unwrap() as usize;
    assert_eq!(opened["text"]["content"], &oversize[..end]);
    assert_eq!(opened["text"]["more_after"], true);
}

#[test]
fn named_file_svg_finds_the_root_after_a_long_prolog() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let long_comment = format!("<!-- {} --><svg/>", "x".repeat(8_240));
    let instructions = "<?xml-stylesheet href='drawing.css'?><?display drawing?><svg/>";
    let inputs = [
        ("comment.svg", long_comment.as_str(), "svg", "image/svg+xml"),
        ("instructions.svg", instructions, "svg", "image/svg+xml"),
        (
            "nested.html",
            "<?display drawing?><html><svg/></html>",
            "text",
            "text/html",
        ),
        (
            "qualified.svg",
            "<v:svg xmlns:v='http://www.w3.org/2000/svg'/>",
            "text",
            "text/plain",
        ),
    ];
    for (name, source, _, _) in inputs {
        fs::write(fixture.home.join(name), source).unwrap();
    }
    let marks = listed(&fixture, &pane, &inputs.map(|(name, ..)| name));
    let mut client = Client::new(&fixture);
    for (name, source, kind, media_type) in inputs {
        let reply = client.open(&pane, &marks[name], Value::Null);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], kind, "{name}");
        assert_eq!(opened["file"]["media_type"], media_type, "{name}");
        assert_eq!(opened["text"]["content"], source, "{name}");
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "manual 48-megapixel timing and memory sample"]
fn named_file_images_measure_48_megapixels() {
    fn footprint(pid: u32) -> (u64, u64) {
        // Darwin reports both the current physical footprint and its lifetime maximum.
        let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::proc_pid_rusage(
                pid as libc::c_int,
                libc::RUSAGE_INFO_V4,
                std::ptr::addr_of_mut!(usage).cast(),
            )
        };
        assert_eq!(result, 0);
        (
            usage.ri_phys_footprint,
            usage.ri_lifetime_max_phys_footprint,
        )
    }

    let _lock = test_lock();
    for (name, bytes) in [
        ("large.png", png(8000, 6000, [220, 40, 50])),
        ("large.jpg", jpeg(8000, 6000)),
    ] {
        let fixture = NamedFileServer::start();
        fs::write(fixture.home.join(name), &bytes).unwrap();
        let pane = fixture.pane();
        let marks = listed(&fixture, &pane, &[name]);
        let mut client = Client::new(&fixture);
        let pid = fixture
            .server
            .as_ref()
            .unwrap()
            .child
            .child
            .process_id()
            .unwrap();
        let (before, _) = footprint(pid);
        let request = request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks[name],"width_px":1024}),
        );
        let started = Instant::now();
        client.ws.send(&request);
        let raw = client.ws.read_raw(Duration::from_secs(20));
        let elapsed = started.elapsed();
        let (_, peak) = footprint(pid);
        let reply = serde_json::from_str(&raw).unwrap();
        assert_eq!(result(&reply)["image"]["source_px"], json!([8000, 6000]));
        assert_eq!(result(&reply)["image"]["px"], json!([1024, 768]));
        println!(
            "{name}: {:.1} ms, peak {:.1} MiB, baseline {:.1} MiB, input {} bytes, reply {} bytes",
            elapsed.as_secs_f64() * 1000.0,
            peak as f64 / 1_048_576.0,
            before as f64 / 1_048_576.0,
            bytes.len(),
            raw.len()
        );
    }
}

#[test]
fn named_file_png_animation_uses_the_first_frame_on_its_canvas() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("animation.png");
    let mut encoder = png::Encoder::new(fs::File::create(path).unwrap(), 8, 8);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_animated(2, 0).unwrap();
    encoder.set_sep_def_img(true).unwrap();
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&[0, 255, 0].repeat(64)).unwrap();
    writer.set_frame_dimension(4, 4).unwrap();
    writer.set_frame_position(2, 2).unwrap();
    writer.write_image_data(&[255, 0, 0].repeat(16)).unwrap();
    writer.write_image_data(&[0, 0, 255].repeat(16)).unwrap();
    writer.finish().unwrap();

    let marks = listed(&fixture, &pane, &["animation.png"]);
    let mut client = Client::new(&fixture);
    let image = open_image(&mut client, &pane, &marks["animation.png"], 64);
    let pixels = check_image(&image, [8, 8], [8, 8]);
    assert_eq!(&pixels[..4], &[0, 0, 0, 0]);
    for index in [18, 19, 45] {
        assert_eq!(&pixels[index * 4..index * 4 + 4], &[255, 0, 0, 255]);
    }
}

#[test]
fn named_file_webp_fixtures_open_as_exportable_file_facts() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let fixtures: &[(&str, &[u8])] = &[
        ("lossy.webp", include_bytes!("fixtures/lossy.webp")),
        ("lossless.webp", include_bytes!("fixtures/lossless.webp")),
        ("alpha.webp", include_bytes!("fixtures/alpha.webp")),
        ("animation.webp", include_bytes!("fixtures/animation.webp")),
    ];
    for (name, bytes) in fixtures {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = fixtures.iter().map(|(name, _)| *name).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, bytes) in fixtures {
        let id = &marks[*name];
        let reply = open_image(&mut client, &pane, id, 64);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "other", "{name}");
        assert_eq!(opened["file"]["media_type"], "image/webp", "{name}");
        assert_eq!(opened["file"]["name"], *name);
        assert_eq!(opened["file"]["size"], bytes.len());
        assert_eq!(opened["file"]["exportable"], true);
        assert!(opened.get("image").is_none());
        assert!(opened.get("text").is_none());
        let chunk = client.both(
            "pane.file.chunk",
            json!({"pane_id":pane,"file_id":id,"version":opened["file"]["version"],"offset":0}),
        );
        assert_eq!(chunk["result"]["type"], "pane_file_chunk");
        assert_eq!(chunk["result"]["offset"], 0);
        assert_eq!(chunk["result"]["eof"], true);
        assert_eq!(
            STANDARD
                .decode(chunk["result"]["bytes_b64"].as_str().unwrap())
                .unwrap(),
            *bytes,
            "{name}"
        );
    }
}
