use super::tests::FixtureHome;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use zune_jpeg::{zune_core::bytestream::ZCursor, JpegDecoder};

fn png_bytes(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(color);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(pixels)
        .unwrap();
    bytes
}

fn inline(media: &str, data: impl AsRef<[u8]>) -> Value {
    json!({"type": "image", "source": {
        "type": "base64", "media_type": media, "data": STANDARD.encode(data)
    }})
}

fn solid(width: u32, height: u32) -> Vec<u8> {
    png_bytes(
        width,
        height,
        png::ColorType::Rgb,
        &[21, 98, 193].repeat((width * height) as usize),
    )
}

fn jpeg(width: u16, height: u16, pixels: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 85)
        .encode(pixels, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    bytes
}

fn decoded(picture: &crate::api::schema::TrailPicture) -> Vec<u8> {
    let bytes = STANDARD.decode(&picture.data).unwrap();
    let mut decoder = JpegDecoder::new(ZCursor::new(&bytes));
    let decoded = decoder.decode().unwrap();
    assert_eq!(
        decoder.dimensions(),
        Some((picture.width as usize, picture.height as usize))
    );
    decoded
}

fn prompt(id: &str, pictures: impl IntoIterator<Item = Value>) -> Value {
    let content: Vec<_> = [json!({"type": "text", "text": "Compare the samples."})]
        .into_iter()
        .chain(pictures)
        .collect();
    json!({"uuid": id, "type": "user", "message": {"role": "user", "content": content}})
}

fn record(fixture: &FixtureHome, entries: &[Value]) -> PathBuf {
    let jsonl = entries
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fixture.write("record.jsonl", &jsonl)
}

fn file_picture(fixture: &FixtureHome, name: &str, picture: &[u8]) -> PathBuf {
    let path = fixture.path().join(name);
    std::fs::write(&path, picture).unwrap();
    path
}

fn file_sources(parent: &str, paths: &[&Path]) -> Value {
    let content: Vec<_> = paths
        .iter()
        .map(|path| json!({"type": "text", "text": format!("[Image: source: {}]", path.display())}))
        .collect();
    json!({
        "type": "user", "isMeta": true, "parentUuid": parent,
        "message": {"role": "user", "content": content},
    })
}

fn pictured(path: &Path, agent: PromptTrailAgent) -> PromptTrail {
    let mut read = read_for_pictures(path, agent).unwrap();
    read.trail.pictures = Some(read.sources.copies().collect());
    read.trail
}

#[test]
fn opening_picture_is_served_as_a_small_jpeg_beside_unchanged_text() {
    let fixture = FixtureHome::new();
    let png = png_bytes(2, 1, png::ColorType::Rgb, &[255, 0, 0, 255, 0, 0]);
    let path = record(&fixture, &[prompt("first", [inline("image/png", png)])]);
    let mut trail = pictured(&path, PromptTrailAgent::Claude);
    let pictures = trail.pictures.take().unwrap();
    assert_eq!(pictures.len(), 1);
    let picture = serde_json::to_value(&pictures[0]).unwrap();
    assert_eq!(picture["media_type"], "image/jpeg");
    assert_eq!(picture["width"], 2);
    assert_eq!(picture["height"], 1);
    let data = picture["data"].as_str().unwrap();
    let jpeg = STANDARD.decode(data).unwrap();
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    assert_eq!(trail, read(&path, PromptTrailAgent::Claude).unwrap());
}

#[test]
fn opening_pictures_ignore_a_later_prompts_picture() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[
            prompt("first", []),
            prompt("second", [inline("image/png", solid(3, 2))]),
        ],
    );
    let trail = pictured(&path, PromptTrailAgent::Claude);
    assert_eq!(trail.count, 2);
    assert_eq!(trail.pictures, Some(vec![]));
}

#[test]
fn opening_pictures_keep_the_first_two_in_order_from_the_first_real_prompt() {
    let fixture = FixtureHome::new();
    let mut meta = prompt("meta", [inline("image/png", solid(1, 1))]);
    meta["isMeta"] = json!(true);
    let path = record(
        &fixture,
        &[
            meta,
            prompt(
                "first",
                [
                    inline("image/png", solid(3, 1)),
                    inline("image/jpeg", jpeg(5, 1, &[200; 15])),
                    inline("image/png", solid(7, 1)),
                ],
            ),
        ],
    );
    let trail = pictured(&path, PromptTrailAgent::Claude);
    let copies = trail.pictures.unwrap();
    assert_eq!(
        copies.iter().map(|copy| copy.width).collect::<Vec<_>>(),
        [3, 5]
    );
    for copy in copies {
        decoded(&copy);
    }
}

#[test]
fn opening_picture_can_belong_to_a_queued_human_prompt() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[json!({
            "type": "attachment", "uuid": "queued",
            "attachment": {
                "type": "queued_command", "commandMode": "prompt", "origin": {"kind": "human"},
                "prompt": [{"type": "text", "text": "Check the sample"}, inline("image/png", solid(4, 1))]
            }
        })],
    );
    let trail = pictured(&path, PromptTrailAgent::Claude);
    assert_eq!(trail.opening.unwrap().head, "Check the sample");
    let pictures = trail.pictures.unwrap();
    assert_eq!(pictures.len(), 1);
    assert_eq!(pictures[0].width, 4);
}

#[test]
fn opening_picture_follows_claudes_source_annotation_for_that_prompt() {
    let fixture = FixtureHome::new();
    let image = file_picture(&fixture, "attached.png", &solid(5, 3));
    let unrelated = file_picture(&fixture, "unrelated.png", &solid(9, 3));
    let path = record(
        &fixture,
        &[
            prompt("first", []),
            file_sources("unrelated", &[&unrelated]),
            json!({"type": "attachment", "parentUuid": "first", "uuid": "link"}),
            file_sources("link", &[&image]),
            prompt("later", []),
            file_sources("later", &[&unrelated]),
        ],
    );
    let trail = pictured(&path, PromptTrailAgent::Claude);
    assert_eq!(trail.count, 2);
    let pictures = trail.pictures.unwrap();
    assert_eq!(pictures.len(), 1);
    assert_eq!([pictures[0].width, pictures[0].height], [5, 3]);
    decoded(&pictures[0]);
}

#[test]
fn opening_pictures_skip_unusable_paths_individually() {
    let fixture = FixtureHome::new();
    let image = file_picture(&fixture, "good.png", &solid(5, 1));
    let large = file_picture(&fixture, "large.png", &solid(3, 1));
    std::fs::OpenOptions::new()
        .write(true)
        .open(&large)
        .unwrap()
        .set_len(20_000_001)
        .unwrap();
    let invalid = file_picture(&fixture, "invalid.png", b"sample text");
    let missing = fixture.path().join("missing.png");
    for bad in [&missing, fixture.path(), &large, &invalid] {
        let path = record(
            &fixture,
            &[prompt("first", []), file_sources("first", &[bad, &image])],
        );
        let trail = pictured(&path, PromptTrailAgent::Claude);
        assert_eq!(trail.count, 1);
        assert_eq!(trail.opening.unwrap().head, "Compare the samples.");
        let pictures = trail.pictures.unwrap();
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].width, 5);
    }
}

#[test]
fn opening_pictures_keep_the_other_copy_if_base64_is_broken() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [
                json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "bad!"}}),
                inline("image/png", solid(5, 1)),
                inline("image/png", solid(6, 1)),
            ],
        )],
    );
    let trail = pictured(&path, PromptTrailAgent::Claude);
    let pictures = trail.pictures.unwrap();
    assert_eq!(pictures.len(), 1);
    assert_eq!(pictures[0].width, 5);
}

#[test]
fn opening_pictures_flatten_transparency_onto_white() {
    let fixture = FixtureHome::new();
    let transparent = png_bytes(4, 4, png::ColorType::Rgba, &[0, 70, 255, 0].repeat(16));
    let translucent = png_bytes(4, 4, png::ColorType::Rgba, &[0, 0, 0, 128].repeat(16));
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [
                inline("image/png", transparent),
                inline("image/png", translucent),
            ],
        )],
    );
    let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
    assert_eq!(&decoded(&copies[0])[..3], &[255, 255, 255]);
    assert_eq!(&decoded(&copies[1])[..3], &[127, 127, 127]);
}

#[test]
fn opening_pictures_scale_both_axes_proportionally_by_averaging() {
    let fixture = FixtureHome::new();
    let stripes = (0..1536 * 192)
        .flat_map(|index| [if index % 2 == 0 { 0 } else { 255 }; 3])
        .collect::<Vec<_>>();
    let wide = png_bytes(1536, 192, png::ColorType::Rgb, &stripes);
    let tall = solid(192, 1536);
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [inline("image/png", wide), inline("image/png", tall)],
        )],
    );
    let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
    assert_eq!([copies[0].width, copies[0].height], [768, 96]);
    assert_eq!([copies[1].width, copies[1].height], [96, 768]);
    assert_eq!(&decoded(&copies[0])[..3], &[128, 128, 128]);
    decoded(&copies[1]);
}

#[test]
fn opening_picture_lowers_jpeg_quality_to_fit_the_data_bound() {
    let fixture = FixtureHome::new();
    let mut state = 929_u32;
    let pixels: Vec<_> = (0..768 * 768 * 3)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let baseline = STANDARD.encode(jpeg(768, 768, &pixels)).len();
    assert!(
        baseline > 400_000,
        "fixture must exceed the bound at initial quality"
    );
    let noisy = png_bytes(768, 768, png::ColorType::Rgb, &pixels);
    let screen_pixels: Vec<_> = (0..864)
        .flat_map(|y| {
            (0..1536).flat_map(move |x| {
                let row = y / 28;
                let word = x / 80;
                let ink = y % 28 < 16
                    && x % 80 < (word * 23 + row * 19) % 70
                    && (x % 8 < 3 || y % 10 < 3);
                if ink {
                    [39, 49, 69]
                } else {
                    [239, 242, 245]
                }
            })
        })
        .collect();
    let screen = png_bytes(1536, 864, png::ColorType::Rgb, &screen_pixels);
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [inline("image/png", noisy), inline("image/png", screen)],
        )],
    );
    let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
    assert_eq!(copies.len(), 2);
    assert_eq!([copies[0].width, copies[0].height], [768, 768]);
    assert_eq!([copies[1].width, copies[1].height], [768, 432]);
    decoded(&copies[0]);
    let len = copies[0].data.len();
    eprintln!(
        "Base64 characters: high entropy at initial and served quality {baseline}, {len}; screenshot pattern {}",
        copies[1].data.len(),
    );
    assert!(copies.iter().all(|copy| copy.data.len() <= 400_000));
}

#[test]
fn opening_picture_refuses_oversized_png_and_jpeg_before_pixel_decoding() {
    let fixture = FixtureHome::new();
    let mut huge_png = Vec::new();
    let mut encoder = png::Encoder::new(&mut huge_png, 8000, 8001);
    encoder.set_color(png::ColorType::Rgb);
    drop(encoder.write_header().unwrap());
    // Keep the generated oversized header and give it an IDAT chunk. The
    // decoder can reach pixel data, though we never generate 64M pixels.
    const PNG_HEADER_BYTES: usize = 33;
    huge_png.truncate(PNG_HEADER_BYTES);
    huge_png.extend_from_slice(&solid(1, 1)[PNG_HEADER_BYTES..]);
    let reader = png::Decoder::new(huge_png.as_slice()).read_info().unwrap();
    assert_eq!(reader.info().size(), (8000, 8001));
    let mut huge_jpeg = jpeg(1, 1, &[0, 0, 0]);
    let sof = huge_jpeg
        .windows(2)
        .position(|bytes| bytes == [0xff, 0xc0])
        .unwrap();
    huge_jpeg[sof + 5..sof + 7].copy_from_slice(&8001_u16.to_be_bytes());
    huge_jpeg[sof + 7..sof + 9].copy_from_slice(&8000_u16.to_be_bytes());
    let mut decoder = JpegDecoder::new(ZCursor::new(&huge_jpeg));
    decoder.decode_headers().unwrap();
    assert_eq!(decoder.dimensions(), Some((8000, 8001)));
    for image in [
        inline("image/png", huge_png),
        inline("image/jpeg", huge_jpeg),
    ] {
        pictures::PIXEL_DECODES.with(|count| count.set(0));
        let file = record(
            &fixture,
            &[prompt("first", [image, inline("image/png", solid(2, 1))])],
        );
        let copies = pictured(&file, PromptTrailAgent::Claude).pictures.unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].width, 2);
        pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 1));
    }
}

#[test]
fn opening_pictures_are_neither_read_nor_decoded_by_a_text_only_request() {
    let fixture = FixtureHome::new();
    let image = file_picture(&fixture, "attached.png", &solid(5, 3));
    let path = record(
        &fixture,
        &[
            prompt("first", [inline("image/png", solid(2, 1))]),
            file_sources("first", &[&fixture.path().join("missing.png"), &image]),
        ],
    );
    pictures::FILE_ACCESSES.with(|count| count.set(0));
    pictures::PIXEL_DECODES.with(|count| count.set(0));
    let text = read(&path, PromptTrailAgent::Claude).unwrap();
    assert_eq!(
        serde_json::to_value(&text).unwrap().get("pictures"),
        Some(&Value::Null)
    );
    pictures::FILE_ACCESSES.with(|count| assert_eq!(count.get(), 0));
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 0));

    let mut with_images = pictured(&path, PromptTrailAgent::Claude);
    let images = with_images.pictures.take().unwrap();
    assert_eq!(images.len(), 2);
    assert_eq!(text, with_images);
    pictures::FILE_ACCESSES.with(|count| assert_eq!(count.get(), 1));
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 2));
}

#[test]
fn opening_pictures_are_empty_for_unimplemented_harnesses() {
    let fixture = FixtureHome::new();
    let image = inline("image/png", solid(2, 1));
    let cases = [
        (
            PromptTrailAgent::Codex,
            json!({
                "type": "response_item",
                "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "Read the sample"}, image]}
            }),
        ),
        (
            PromptTrailAgent::Pi,
            json!({
                "type": "message",
                "message": {"role": "user", "content": [{"type": "text", "text": "Read the sample"}, image]}
            }),
        ),
        (
            PromptTrailAgent::Agy,
            json!({
                "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "Read the sample",
                "images": [image]
            }),
        ),
    ];
    for (agent, line) in cases {
        let path = record(&fixture, &[line]);
        let trail = pictured(&path, agent);
        assert_eq!(trail.opening.unwrap().head, "Read the sample");
        assert_eq!(trail.pictures, Some(vec![]));
    }
}
