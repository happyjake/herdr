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

fn adam7_png([width, height]: [u32; 2], frame_control: bool) -> Vec<u8> {
    // A 2x2 RGB image uses Adam7 passes 1, 6 and 7. Each row starts
    // with a zero filter byte. Put those rows in a stored DEFLATE block.
    let rows = [
        0, 32, 32, 32, 0, 96, 96, 96, 0, 160, 160, 160, 224, 224, 224,
    ];
    let len = rows.len() as u16;
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend(len.to_le_bytes());
    zlib.extend((!len).to_le_bytes());
    zlib.extend(rows);
    let (a, b) = rows.into_iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + u32::from(byte)) % 65521;
        (a, (b + a) % 65521)
    });
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut bytes = Vec::new();
    let mut info = png::Info::with_size(width, height);
    info.color_type = png::ColorType::Rgb;
    info.interlaced = true;
    let mut writer = png::Encoder::with_info(&mut bytes, info)
        .unwrap()
        .write_header()
        .unwrap();
    if frame_control {
        let mut control = [0; 26];
        control[4..8].copy_from_slice(&2u32.to_be_bytes());
        control[8..12].copy_from_slice(&2u32.to_be_bytes());
        writer.write_chunk(png::chunk::fcTL, &control).unwrap();
    }
    writer.write_chunk(png::chunk::IDAT, &zlib).unwrap();
    writer.finish().unwrap();
    bytes
}

fn jpeg(width: u16, height: u16, pixels: &[u8]) -> Vec<u8> {
    configured_jpeg(width, height, pixels, |_| {})
}

fn configured_jpeg(
    width: u16,
    height: u16,
    pixels: &[u8],
    configure: impl FnOnce(&mut jpeg_encoder::Encoder<&mut Vec<u8>>),
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 85);
    configure(&mut encoder);
    encoder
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
fn opening_picture_ignores_a_source_path_when_inline_data_is_unreadable() {
    let fixture = FixtureHome::new();
    let image = fixture.path().join("source-picture-probe.png");
    std::fs::write(&image, solid(5, 3)).unwrap();
    let path = record(
        &fixture,
        &[
            prompt("first", [inline("image/png", b"unreadable")]),
            json!({
                "type": "user", "isMeta": true, "parentUuid": "first",
                "message": {"role": "user", "content": [
                    {"type": "text", "text": format!("[Image: source: {}]", image.display())}
                ]},
            }),
        ],
    );
    #[cfg(target_os = "linux")]
    let mut opens = watch_file_opens(&image);

    let trail = pictured(&path, PromptTrailAgent::Claude);
    assert_eq!(trail.count, 1);
    assert_eq!(trail.opening.unwrap().head, "Compare the samples.");
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        let mut events = [0; 256];
        assert_eq!(
            opens.read(&mut events).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "opening the trail also opened the named picture"
        );
        // Verify that the watch can see an ordinary open of the fixture.
        let _file = std::fs::File::open(&image).unwrap();
        assert!(opens.read(&mut events).unwrap() > 0);
    }
    assert_eq!(trail.pictures, Some(vec![]));
}

#[cfg(target_os = "linux")]
fn watch_file_opens(path: &Path) -> std::fs::File {
    use std::os::fd::{AsRawFd, FromRawFd};

    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // The watch owns its descriptor and monitors open events for one fixture.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    let watch = unsafe { std::fs::File::from_raw_fd(fd) };
    let rc = unsafe { libc::inotify_add_watch(watch.as_raw_fd(), path.as_ptr(), libc::IN_OPEN) };
    assert!(rc >= 0, "{}", std::io::Error::last_os_error());
    watch
}

#[test]
fn opening_pictures_use_byte_signatures_with_any_media_label() {
    let fixture = FixtureHome::new();
    let mut unlabelled = inline("image/jpeg", jpeg(6, 1, &[100; 18]));
    unlabelled["source"]
        .as_object_mut()
        .unwrap()
        .remove("media_type");
    // A 1x1 GIF with a two-entry palette and a single LZW-compressed pixel.
    let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
    for (blocks, widths) in [
        (
            [
                inline("image/jpeg", solid(4, 1)),
                inline("image/jpg", jpeg(5, 1, &[100; 15])),
            ],
            &[4, 5][..],
        ),
        ([unlabelled, inline("image/png", gif)], &[6][..]),
    ] {
        let path = record(&fixture, &[prompt("first", blocks)]);
        let pictures = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
        assert_eq!(pictures.iter().map(|p| p.width).collect::<Vec<_>>(), widths);
        for picture in pictures {
            decoded(&picture);
        }
    }
}

const CORNERS: [[u8; 3]; 4] = [[220, 20, 20], [20, 200, 20], [20, 20, 220], [220, 200, 20]];
const CORNER_SIZE: [u16; 2] = [41, 23];

fn corner_pixels() -> Vec<u8> {
    let [width, height] = CORNER_SIZE;
    (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                CORNERS[usize::from(y >= height / 2) * 2 + usize::from(x >= width / 2)]
            })
        })
        .collect()
}

fn assert_corners(picture: &crate::api::schema::TrailPicture, expected: [usize; 4]) {
    let pixels = decoded(picture);
    let (width, height) = (picture.width as usize, picture.height as usize);
    for (offset, corner) in [0, width - 1, (height - 1) * width, height * width - 1]
        .into_iter()
        .zip(expected)
    {
        let actual = &pixels[offset * 3..offset * 3 + 3];
        assert!(
            actual
                .iter()
                .zip(CORNERS[corner])
                .all(|(a, b)| a.abs_diff(b) <= 12),
            "expected corner colour {:?}, got {actual:?}",
            CORNERS[corner],
        );
    }
}

fn exif_segment(orientation: u16, big_endian: bool) -> Vec<u8> {
    let short = |n: u16| {
        if big_endian {
            n.to_be_bytes()
        } else {
            n.to_le_bytes()
        }
    };
    let long = |n: u32| {
        if big_endian {
            n.to_be_bytes()
        } else {
            n.to_le_bytes()
        }
    };
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend(if big_endian { *b"MM" } else { *b"II" });
    app1.extend(short(42));
    app1.extend(long(8)); // Offset of the first TIFF directory.
    app1.extend(short(1)); // One entry.
    app1.extend(short(0x0112)); // Orientation.
    app1.extend(short(3)); // SHORT value.
    app1.extend(long(1)); // One value, held inline.
    app1.extend(short(orientation));
    app1.extend([0, 0]);
    app1.extend(long(0)); // No next directory.
    app1
}

#[test]
fn opening_picture_applies_all_eight_jpeg_orientations_to_its_displayed_corners() {
    let fixture = FixtureHome::new();
    let [width, height] = CORNER_SIZE;
    let pixels = corner_pixels();
    for (index, expected) in [
        [0, 1, 2, 3],
        [1, 0, 3, 2],
        [3, 2, 1, 0],
        [2, 3, 0, 1],
        [0, 2, 1, 3],
        [2, 0, 3, 1],
        [3, 1, 2, 0],
        [1, 3, 0, 2],
    ]
    .into_iter()
    .enumerate()
    {
        let orientation = index as u16 + 1;
        let exif = exif_segment(orientation, orientation.is_multiple_of(2));
        let jpeg = configured_jpeg(width, height, &pixels, |encoder| {
            encoder.add_app_segment(1, &exif).unwrap();
        });
        let path = record(&fixture, &[prompt("first", [inline("image/jpeg", jpeg)])]);
        let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
        assert_eq!(copies.len(), 1, "orientation {orientation}");
        let expected_size = if orientation >= 5 { [23, 41] } else { [41, 23] };
        assert_eq!(
            [copies[0].width, copies[0].height],
            expected_size,
            "orientation {orientation}"
        );
        assert_corners(&copies[0], expected);
    }
}

#[test]
fn opening_picture_keeps_jpeg_orientation_with_an_invalid_directory_link() {
    let fixture = FixtureHome::new();
    let [width, height] = CORNER_SIZE;
    let mut exif = exif_segment(6, false);
    let link = exif.len() - 4;
    exif[link..].copy_from_slice(&u32::MAX.to_le_bytes());
    let jpeg = configured_jpeg(width, height, &corner_pixels(), |encoder| {
        encoder.add_app_segment(1, &exif).unwrap();
    });
    let path = record(&fixture, &[prompt("first", [inline("image/jpeg", jpeg)])]);
    let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!(
        [copies[0].width, copies[0].height],
        [height, width].map(u32::from)
    );
    assert_corners(&copies[0], [2, 0, 3, 1]);
}

#[test]
fn opening_picture_ignores_malformed_and_out_of_range_jpeg_orientation() {
    let fixture = FixtureHome::new();
    let [width, height] = CORNER_SIZE;
    let pixels = corner_pixels();
    let mut malformed = exif_segment(6, false);
    malformed.truncate(20);
    for exif in [malformed, exif_segment(9, true)] {
        let jpeg = configured_jpeg(width, height, &pixels, |encoder| {
            encoder.add_app_segment(1, &exif).unwrap();
        });
        let path = record(&fixture, &[prompt("first", [inline("image/jpeg", jpeg)])]);
        let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!([copies[0].width, copies[0].height], [41, 23]);
        assert_corners(&copies[0], [0, 1, 2, 3]);
    }
}

#[test]
fn opening_picture_omits_sequential_jpeg_with_separate_component_scans() {
    let fixture = FixtureHome::new();
    let [width, height] = CORNER_SIZE;
    let pixels = corner_pixels();
    // The encoder's optimized Huffman tables use one full sequential scan
    // per component. The other two cases use interleaved baseline and
    // progressive scans of the same pixels.
    let split = configured_jpeg(width, height, &pixels, |encoder| {
        encoder.set_optimized_huffman_tables(true);
    });
    let (baseline, sos) = ([0xff, 0xc0], [0xff, 0xda]);
    assert!(split.windows(2).any(|bytes| bytes == baseline));
    let scan = split.windows(2).position(|bytes| bytes == sos).unwrap();
    assert_eq!(split[scan + 4], 1);

    let path = record(&fixture, &[prompt("first", [inline("image/jpeg", split)])]);
    pictures::PIXEL_DECODES.with(|count| count.set(0));
    let trail = pictured(&path, PromptTrailAgent::Claude);
    assert!(trail.pictures.unwrap().is_empty());
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 0));

    for progressive in [false, true] {
        let jpeg = configured_jpeg(width, height, &pixels, |encoder| {
            encoder.set_progressive(progressive);
        });
        let path = record(&fixture, &[prompt("first", [inline("image/jpeg", jpeg)])]);
        let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
        assert_eq!(copies.len(), 1, "progressive {progressive}");
        assert_corners(&copies[0], [0, 1, 2, 3]);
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
fn opening_picture_omits_png_with_frame_control_without_animation() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [
                inline("image/png", adam7_png([10, 10], true)),
                inline("image/png", adam7_png([2, 2], true)),
            ],
        )],
    );
    let trail = pictured(&path, PromptTrailAgent::Claude);
    assert!(trail.pictures.unwrap().is_empty());
}

#[test]
fn opening_picture_keeps_the_pixels_of_a_regular_interlaced_png() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [inline("image/png", adam7_png([2, 2], false))],
        )],
    );
    let copies = pictured(&path, PromptTrailAgent::Claude).pictures.unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!([copies[0].width, copies[0].height], [2, 2]);
    let pixels = decoded(&copies[0]);
    assert_eq!(pixels.len(), 12);
    for (pixel, shade) in pixels.chunks_exact(3).zip([32, 96, 160, 224]) {
        assert!(pixel.iter().all(|channel| channel.abs_diff(shade) <= 8));
    }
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
fn opening_pictures_are_not_decoded_by_a_text_only_request() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[prompt(
            "first",
            [
                inline("image/png", solid(2, 1)),
                inline("image/png", solid(5, 3)),
            ],
        )],
    );
    pictures::PIXEL_DECODES.with(|count| count.set(0));
    let text = read(&path, PromptTrailAgent::Claude).unwrap();
    assert_eq!(
        serde_json::to_value(&text).unwrap().get("pictures"),
        Some(&Value::Null)
    );
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 0));

    let mut with_images = pictured(&path, PromptTrailAgent::Claude);
    let images = with_images.pictures.take().unwrap();
    assert_eq!(images.len(), 2);
    assert_eq!(text, with_images);
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 2));
}

fn codex_prompt_row(text: &str, images: impl IntoIterator<Item = Value>) -> Value {
    let mut content = Vec::new();
    for (index, image) in images.into_iter().enumerate() {
        content.extend([
            json!({"type": "input_text", "text": format!("<image {}>", index + 1)}),
            image,
            json!({"type": "input_text", "text": "</image>"}),
        ]);
    }
    content.push(json!({"type": "input_text", "text": text}));
    json!({"type": "response_item", "payload": {
        "type": "message", "role": "user", "content": content
    }})
}

fn codex_image(media_type: &str, data: &str) -> Value {
    json!({"type": "input_image", "detail": "high", "image_url": format!("data:{media_type};base64,{data}")})
}

#[test]
fn codex_opening_picture_comes_from_the_user_message() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[codex_prompt_row(
            "Compare the sample.",
            [codex_image("image/png", &STANDARD.encode(solid(3, 2)))],
        )],
    );
    let trail = pictured(&path, PromptTrailAgent::Codex);
    assert_eq!(trail.opening.unwrap().head, "[image] Compare the sample.");
    let copies = trail.pictures.unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!([copies[0].width, copies[0].height], [3, 2]);
    decoded(&copies[0]);
}

fn pi_prompt_row(text: &str, images: impl IntoIterator<Item = Value>) -> Value {
    let content: Vec<_> = [json!({"type": "text", "text": text})]
        .into_iter()
        .chain(images)
        .collect();
    json!({"type": "message", "id": "00000001", "parentId": null, "message": {
        "role": "user", "content": content
    }})
}

fn pi_image(media_type: &str, data: &str) -> Value {
    json!({"type": "image", "mimeType": media_type, "data": data})
}

#[test]
fn pi_opening_picture_comes_from_the_user_message() {
    let fixture = FixtureHome::new();
    let path = record(
        &fixture,
        &[pi_prompt_row(
            "Compare the sample.",
            [pi_image("image/png", &STANDARD.encode(solid(3, 2)))],
        )],
    );
    let trail = pictured(&path, PromptTrailAgent::Pi);
    assert_eq!(trail.opening.unwrap().head, "Compare the sample.");
    let copies = trail.pictures.unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!([copies[0].width, copies[0].height], [3, 2]);
    decoded(&copies[0]);
}

const INLINE_HARNESSES: [PromptTrailAgent; 2] = [PromptTrailAgent::Codex, PromptTrailAgent::Pi];

fn inline_prompt_row(agent: PromptTrailAgent, text: &str, images: &[(&str, &str)]) -> Value {
    match agent {
        PromptTrailAgent::Codex => codex_prompt_row(
            text,
            images.iter().map(|&(media, data)| codex_image(media, data)),
        ),
        PromptTrailAgent::Pi => pi_prompt_row(
            text,
            images.iter().map(|&(media, data)| pi_image(media, data)),
        ),
        _ => unreachable!("no inline fixture for {agent:?}"),
    }
}

#[test]
fn inline_harnesses_return_empty_pictures_for_a_text_only_opening() {
    let fixture = FixtureHome::new();
    for agent in INLINE_HARNESSES {
        let path = record(&fixture, &[inline_prompt_row(agent, "Start here.", &[])]);
        let trail = pictured(&path, agent);
        assert_eq!(trail.opening.unwrap().head, "Start here.");
        assert_eq!(trail.pictures, Some(vec![]), "{agent:?}");
    }
}

#[test]
fn inline_harnesses_serve_the_first_two_pictures_in_prompt_order() {
    let fixture = FixtureHome::new();
    let first = STANDARD.encode(solid(3, 1));
    let second = STANDARD.encode(jpeg(5, 1, &[100; 15]));
    let third = STANDARD.encode(solid(7, 1));
    for agent in INLINE_HARNESSES {
        let path = record(
            &fixture,
            &[inline_prompt_row(
                agent,
                "Compare these samples.",
                &[
                    // The copy pipeline identifies the image by its bytes.
                    ("image/jpeg", &first),
                    ("image/png", &second),
                    ("image/png", &third),
                ],
            )],
        );
        let copies = pictured(&path, agent).pictures.unwrap();
        assert_eq!(
            copies.iter().map(|copy| copy.width).collect::<Vec<_>>(),
            [3, 5],
            "{agent:?}"
        );
        for copy in &copies {
            decoded(copy);
        }
    }
}

#[test]
fn inline_harnesses_keep_the_trail_and_the_other_picture_when_data_is_broken() {
    let fixture = FixtureHome::new();
    let second = STANDARD.encode(solid(5, 2));
    let third = STANDARD.encode(solid(7, 1));
    for agent in INLINE_HARNESSES {
        let path = record(
            &fixture,
            &[inline_prompt_row(
                agent,
                "Compare these samples.",
                &[
                    ("image/png", "bad!"),
                    ("image/png", &second),
                    ("image/png", &third),
                ],
            )],
        );
        let mut trail = pictured(&path, agent);
        let copies = trail.pictures.take().unwrap();
        assert_eq!(copies.len(), 1, "{agent:?}");
        assert_eq!([copies[0].width, copies[0].height], [5, 2]);
        assert_eq!(trail, read(&path, agent).unwrap());
    }
}

#[test]
fn inline_harnesses_ignore_pictures_from_later_prompts() {
    let fixture = FixtureHome::new();
    let data = STANDARD.encode(solid(3, 2));
    for agent in INLINE_HARNESSES {
        let mut later = inline_prompt_row(agent, "Compare this sample.", &[("image/png", &data)]);
        if agent == PromptTrailAgent::Pi {
            later["id"] = json!("00000002");
            later["parentId"] = json!("00000001");
        }
        let path = record(
            &fixture,
            &[inline_prompt_row(agent, "Start here.", &[]), later],
        );
        let trail = pictured(&path, agent);
        assert_eq!(trail.count, 2);
        assert_eq!(trail.opening.unwrap().head, "Start here.");
        assert_eq!(trail.pictures, Some(vec![]), "{agent:?}");
    }
}

fn pictured_without_opening_path(
    path: &Path,
    agent: PromptTrailAgent,
    image: &Path,
) -> PromptTrail {
    assert!(image.is_file());
    #[cfg(target_os = "linux")]
    let mut opens = watch_file_opens(image);
    let trail = pictured(path, agent);
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        let mut events = [0; 256];
        assert_eq!(
            opens.read(&mut events).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "opening a {agent:?} trail also opened the named picture"
        );
        let _file = std::fs::File::open(image).unwrap();
        assert!(opens.read(&mut events).unwrap() > 0);
    }
    trail
}

#[test]
fn codex_opening_pictures_ignore_paths_in_markers_and_events() {
    let fixture = FixtureHome::new();
    let image = fixture.path().join("named-picture.png");
    std::fs::write(&image, solid(5, 3)).unwrap();
    let path = record(
        &fixture,
        &[
            codex_prompt_row(
                &format!("Compare <image 1>{}</image>.", image.display()),
                [],
            ),
            json!({"type": "event_msg", "payload": {
                "type": "user_message", "message": "Compare the sample.",
                "images": [], "local_images": [image], "text_elements": []
            }}),
        ],
    );
    let trail = pictured_without_opening_path(&path, PromptTrailAgent::Codex, &image);
    assert_eq!(trail.opening.unwrap().head, "Compare [image].");
    assert_eq!(trail.pictures, Some(vec![]));
}

#[test]
fn pi_opening_pictures_use_inline_data_beside_a_named_path() {
    let fixture = FixtureHome::new();
    let image = fixture.path().join("named-picture.png");
    std::fs::write(&image, solid(5, 3)).unwrap();
    let path = record(
        &fixture,
        &[pi_prompt_row(
            &format!("Compare the sample with {}.", image.display()),
            [
                pi_image("image/png", &image.to_string_lossy()),
                pi_image("image/png", &STANDARD.encode(solid(3, 2))),
            ],
        )],
    );
    let copies = pictured_without_opening_path(&path, PromptTrailAgent::Pi, &image)
        .pictures
        .unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!([copies[0].width, copies[0].height], [3, 2]);
}

fn assert_inline_pictures_are_not_decoded_by_text_only_read(agent: PromptTrailAgent) {
    let fixture = FixtureHome::new();
    let data = STANDARD.encode(solid(3, 2));
    let path = record(
        &fixture,
        &[inline_prompt_row(
            agent,
            "Compare the sample.",
            &[("image/png", &data)],
        )],
    );
    pictures::PIXEL_DECODES.with(|count| count.set(0));
    let text = read(&path, agent).unwrap();
    assert_eq!(
        serde_json::to_value(&text).unwrap().get("pictures"),
        Some(&Value::Null)
    );
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 0));

    let mut with_picture = pictured(&path, agent);
    assert_eq!(with_picture.pictures.take().unwrap().len(), 1);
    pictures::PIXEL_DECODES.with(|count| assert_eq!(count.get(), 1));
    assert_eq!(text, with_picture);
}

#[test]
fn codex_text_only_trails_decode_no_pictures() {
    assert_inline_pictures_are_not_decoded_by_text_only_read(PromptTrailAgent::Codex);
}

#[test]
fn pi_text_only_trails_decode_no_pictures() {
    assert_inline_pictures_are_not_decoded_by_text_only_read(PromptTrailAgent::Pi);
}

struct AgyPictureRecord {
    home: FixtureHome,
    uploads: PathBuf,
}

impl AgyPictureRecord {
    const CONVERSATION: &str = ".gemini/antigravity-cli/brain/picture-session";

    fn new() -> Self {
        let home = FixtureHome::new();
        let uploads = home
            .path()
            .canonicalize()
            .unwrap()
            .join(Self::CONVERSATION)
            .join(".user_uploaded");
        std::fs::create_dir_all(&uploads).unwrap();
        Self { home, uploads }
    }

    fn write(&self, rows: &[Value]) -> PathBuf {
        let jsonl = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        self.home.write(
            &format!(
                "{}/.system_generated/logs/transcript_full.jsonl",
                Self::CONVERSATION
            ),
            &jsonl,
        );
        agy_record(self.home.path(), "picture-session").unwrap()
    }

    fn image(&self, name: &str, width: u32) -> PathBuf {
        let path = self.uploads.join(name);
        std::fs::write(&path, solid(width, 3)).unwrap();
        path
    }
}

fn agy_picture_row(text: &str, uris: &[&Path]) -> Value {
    let media: Vec<_> = uris
        .iter()
        .map(|uri| json!({"mime_type":"image/png","uri":uri}))
        .collect();
    json!({
        "type": "USER_INPUT", "source": "USER_EXPLICIT", "step_index": 0, "status": "DONE",
        "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>"),
        "media": media
    })
}

fn agy_picture_widths(trail: PromptTrail) -> Vec<u32> {
    trail
        .pictures
        .unwrap()
        .iter()
        .map(|picture| picture.width)
        .collect()
}

#[test]
fn agy_opening_pictures_ignore_media_paths() {
    let fixture = AgyPictureRecord::new();
    let image = fixture
        .home
        .path()
        .canonicalize()
        .unwrap()
        .join("named-picture.png");
    std::fs::write(&image, solid(5, 3)).unwrap();
    // A picture with the same name inside this conversation must not stand in
    // for the outside attachment.
    fixture.image("named-picture.png", 9);
    let control = fixture.image("control.png", 7);
    let mut row = agy_picture_row("Compare the sample.", &[&image, &control]);
    row["content"] = json!(format!(
        "<USER_REQUEST>\nCompare the sample.\n</USER_REQUEST>\n\
        <ADDITIONAL_METADATA>\nAttached image:\n- {}\n</ADDITIONAL_METADATA>",
        image.display()
    ));
    let path = fixture.write(&[row]);
    let trail = pictured_without_opening_path(&path, PromptTrailAgent::Agy, &image);
    assert_eq!(trail.opening.as_ref().unwrap().head, "Compare the sample.");
    assert_eq!(agy_picture_widths(trail), [7]);
}

#[cfg(unix)]
#[test]
fn agy_opening_pictures_refuse_symlinks() {
    use std::os::unix::fs::symlink;

    let fixture = AgyPictureRecord::new();
    let control = fixture.image("control.png", 7);
    let link = fixture.uploads.join("alias.png");
    symlink(&control, &link).unwrap();
    let path = fixture.write(&[agy_picture_row("Compare the sample.", &[&link, &control])]);
    assert_eq!(
        agy_picture_widths(pictured(&path, PromptTrailAgent::Agy)),
        [7]
    );

    let moved = fixture.uploads.with_file_name("moved-uploads");
    std::fs::rename(&fixture.uploads, &moved).unwrap();
    symlink(&moved, &fixture.uploads).unwrap();
    assert_eq!(
        pictured(&path, PromptTrailAgent::Agy).pictures,
        Some(vec![])
    );
}

#[test]
fn agy_opening_pictures_omit_files_that_vanish_before_copying() {
    let fixture = AgyPictureRecord::new();
    let missing = fixture.image("vanishing.png", 5);
    let control = fixture.image("control.png", 7);
    let path = fixture.write(&[agy_picture_row(
        "Compare the sample.",
        &[&missing, &control],
    )]);
    let pending = read_for_pictures(&path, PromptTrailAgent::Agy).unwrap();
    std::fs::remove_file(missing).unwrap();
    assert_eq!(pending.trail.opening.unwrap().head, "Compare the sample.");
    let widths: Vec<_> = pending
        .sources
        .copies()
        .map(|picture| picture.width)
        .collect();
    assert_eq!(widths, [7]);
}

#[test]
fn agy_opening_pictures_refuse_oversized_files() {
    let fixture = AgyPictureRecord::new();
    let oversized = fixture.image("oversized.png", 5);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&oversized)
        .unwrap()
        .set_len(20_000_001)
        .unwrap();
    let control = fixture.image("control.png", 7);
    let path = fixture.write(&[agy_picture_row(
        "Compare the sample.",
        &[&oversized, &control],
    )]);
    assert_eq!(
        agy_picture_widths(pictured(&path, PromptTrailAgent::Agy)),
        [7]
    );
}

#[test]
fn agy_opening_pictures_ignore_attachments_on_later_prompts() {
    let fixture = AgyPictureRecord::new();
    fixture.image("opening.png", 7);
    let later = fixture.image("later.png", 5);
    let mut later = agy_picture_row("Compare this one too.", &[&later]);
    later["step_index"] = json!(1);
    let path = fixture.write(&[
        agy_picture_row("Compare the sample.", &[Path::new("opening.png")]),
        later,
    ]);
    let trail = pictured(&path, PromptTrailAgent::Agy);
    assert_eq!(trail.count, 2);
    assert_eq!(agy_picture_widths(trail), [7]);
}

#[test]
fn agy_picture_only_opening_keeps_later_pictures_out() {
    let fixture = AgyPictureRecord::new();
    let opening = fixture.image("opening.png", 7);
    let later = fixture.image("later.png", 5);
    let mut later = agy_picture_row("Compare this one too.", &[&later]);
    later["step_index"] = json!(1);
    let path = fixture.write(&[agy_picture_row("", &[&opening]), later]);

    let mut trail = pictured(&path, PromptTrailAgent::Agy);
    let pictures = trail.pictures.take().unwrap();
    assert_eq!(pictures.len(), 1);
    assert_eq!(pictures[0].width, 7);
    assert_eq!(trail.count, 2);
    assert_eq!(trail.opening.as_ref().unwrap().head, "");
    assert_eq!(trail.recent[1].text, "Compare this one too.");
    assert_eq!(read(&path, PromptTrailAgent::Agy).unwrap(), trail);

    std::fs::remove_file(opening).unwrap();
    assert_eq!(
        pictured(&path, PromptTrailAgent::Agy).pictures,
        Some(vec![])
    );
}

#[test]
fn agy_opening_pictures_skip_non_image_media_before_taking_two() {
    let fixture = AgyPictureRecord::new();
    let pdf = fixture.image("attachment.pdf", 5);
    let first = fixture.image("first.png", 7);
    let second = fixture.image("second.png", 11);
    let mut row = agy_picture_row("Compare the samples.", &[&pdf, &first, &second]);
    row["media"][0]["mime_type"] = json!("application/pdf");
    row["media"][2].as_object_mut().unwrap().remove("mime_type");
    let path = fixture.write(&[row]);

    let trail = pictured_without_opening_path(&path, PromptTrailAgent::Agy, &pdf);
    assert_eq!(agy_picture_widths(trail), [7, 11]);
}
