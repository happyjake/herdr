use super::*;

const CORNERS: [[u8; 3]; 4] = [[230, 30, 50], [20, 210, 60], [25, 50, 220], [230, 210, 30]];
const UPRIGHT: [u32; 2] = [128, 96];
const SCALED: [u32; 2] = [64, 48];

fn jpeg([width, height]: [u32; 2], stored_corners: [usize; 4]) -> Vec<u8> {
    let pixels: Vec<_> = (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                CORNERS
                    [stored_corners[usize::from(y >= height / 2) * 2 + usize::from(x >= width / 2)]]
            })
        })
        .collect();
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 95)
        .encode(
            &pixels,
            width as u16,
            height as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
    jpeg
}

fn exif(orientation: u16, big_endian: bool) -> Vec<u8> {
    let short = if big_endian {
        u16::to_be_bytes
    } else {
        u16::to_le_bytes
    };
    let long = if big_endian {
        u32::to_be_bytes
    } else {
        u32::to_le_bytes
    };
    let mut data = b"Exif\0\0".to_vec();
    data.extend(if big_endian { *b"MM" } else { *b"II" });
    data.extend(short(42));
    data.extend(long(8));
    data.extend(short(1));
    data.extend(short(0x0112));
    data.extend(short(3));
    data.extend(long(1));
    data.extend(short(orientation));
    data.extend([0; 6]);
    data
}

fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xff, marker];
    bytes.extend(u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
    bytes.extend(payload);
    bytes
}

fn open_image(client: &mut Client<'_>, pane: &str, id: &str, level: u8) -> Value {
    client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"width_px":64,"preview":level}),
    )
}

fn assert_upright(reply: &Value, fixture: &str) {
    let pixels = images::check_image(reply, SCALED, UPRIGHT);
    let [width, height] = SCALED.map(|edge| edge as usize);
    for (index, expected) in [0, width - 1, (height - 1) * width, width * height - 1]
        .into_iter()
        .zip(CORNERS)
    {
        let actual = &pixels[index * 4..index * 4 + 3];
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 20),
            "{fixture} corner {index}: expected {expected:?}, got {actual:?}"
        );
    }
}

#[test]
fn named_file_jpeg_orients_every_scaled_copy_and_pixel_size() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    // Store an inverse transform of the same upright picture for each tag.
    let permutations = [
        [0, 1, 2, 3],
        [1, 0, 3, 2],
        [3, 2, 1, 0],
        [2, 3, 0, 1],
        [0, 2, 1, 3],
        [1, 3, 0, 2],
        [3, 1, 2, 0],
        [2, 0, 3, 1],
    ];
    let names = [
        "one.jpg",
        "two.jpg",
        "three.jpg",
        "four.jpg",
        "five.jpg",
        "six.jpg",
        "seven.jpg",
        "eight.jpg",
    ];
    for (index, name) in names.iter().enumerate() {
        let orientation = index as u16 + 1;
        let [w, h] = UPRIGHT;
        let mut bytes = jpeg(
            if orientation >= 5 { [h, w] } else { [w, h] },
            permutations[index],
        );
        bytes.splice(
            2..2,
            segment(0xe1, &exif(orientation, orientation.is_multiple_of(2))),
        );
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for name in names {
        for level in [1, 2] {
            let reply = open_image(&mut client, &pane, &marks[name], level);
            assert_upright(&reply, name);
            if level == 2 {
                assert_eq!(result(&reply)["original"]["px"], json!(UPRIGHT), "{name}");
            }
        }
    }
}

#[test]
fn named_file_jpeg_ignores_hostile_exif_and_orients_oversized_originals() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut offset = exif(6, false);
    offset[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut early_offset = exif(6, false);
    early_offset[10..14].copy_from_slice(&4u32.to_le_bytes());
    let mut count = exif(6, true);
    count[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
    let mut missing_link = exif(6, false);
    missing_link.pop();
    let mut wrong_type = exif(6, false);
    wrong_type[18..20].copy_from_slice(&4u16.to_le_bytes());
    let mut wrong_count = exif(6, true);
    wrong_count[20..24].copy_from_slice(&2u32.to_be_bytes());
    let truncated = exif(6, false)[..17].to_vec();
    let malformed = [
        ("offset.jpg", offset),
        ("early-offset.jpg", early_offset),
        ("count.jpg", count),
        ("missing-link.jpg", missing_link),
        ("zero.jpg", exif(0, false)),
        ("nine.jpg", exif(9, true)),
        ("wrong-type.jpg", wrong_type),
        ("wrong-count.jpg", wrong_count),
        ("truncated.jpg", truncated),
    ];
    let source = jpeg(UPRIGHT, [0, 1, 2, 3]);
    for (name, data) in &malformed {
        let mut bytes = source.clone();
        bytes.splice(2..2, segment(0xe1, data));
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let mut late = source.strip_suffix(b"\xff\xd9").unwrap().to_vec();
    late.extend(segment(0xe1, &exif(6, false)));
    late.extend(b"\xff\xd9");
    fs::write(fixture.home.join("after-scan.jpg"), late).unwrap();

    // The first directory holds the orientation. Its link value is ignored.
    let mut self_link = exif(6, false);
    let link = self_link.len() - 4;
    self_link[link..].copy_from_slice(&8u32.to_le_bytes());
    let mut loop_link = exif(6, false);
    loop_link[link..].copy_from_slice(&26u32.to_le_bytes());
    loop_link.extend(b"\0\0\x08\0\0\0"); // Empty second directory linking back to the first.
    let linked = [
        ("self-link.jpg", "huge-self-link.jpg", self_link),
        ("loop-link.jpg", "huge-loop-link.jpg", loop_link),
    ];
    let stored_sideways = jpeg([UPRIGHT[1], UPRIGHT[0]], [1, 3, 0, 2]);
    for (name, huge_name, data) in &linked {
        let app1 = segment(0xe1, data);
        let mut bytes = stored_sideways.clone();
        bytes.splice(2..2, app1.iter().copied());
        fs::write(fixture.home.join(name), bytes).unwrap();
        fs::write(fixture.home.join(huge_name), oversized_jpeg(&source, app1)).unwrap();
    }
    let mut overlong = segment(0xe1, &exif(6, true));
    overlong[2..4].copy_from_slice(&u16::MAX.to_be_bytes());
    fs::write(
        fixture.home.join("overlong.jpg"),
        oversized_jpeg(&source, overlong),
    )
    .unwrap();
    let names: Vec<_> = malformed
        .iter()
        .map(|(name, _)| *name)
        .chain(["after-scan.jpg", "overlong.jpg"])
        .chain(linked.iter().flat_map(|(name, huge, _)| [*name, *huge]))
        .collect();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for name in malformed
        .iter()
        .map(|(name, _)| *name)
        .chain(["after-scan.jpg"])
    {
        let reply = open_image(&mut client, &pane, &marks[name], 2);
        assert_upright(&reply, name);
        assert_eq!(result(&reply)["original"]["px"], json!(UPRIGHT), "{name}");
    }
    for (name, _, _) in &linked {
        let reply = open_image(&mut client, &pane, &marks[*name], 2);
        assert_eq!(result(&reply)["original"]["px"], json!(UPRIGHT), "{name}");
        assert_upright(&reply, name);
    }
    for (name, expected) in linked
        .iter()
        .map(|(_, name, _)| (*name, [50_000, 60_000]))
        .chain([("overlong.jpg", [60_000, 50_000])])
    {
        let reply = open_image(&mut client, &pane, &marks[name], 2);
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], "image", "{name}");
        assert!(opened.get("image").is_none(), "{name}");
        assert_eq!(opened["original"]["px"], json!(expected), "{name}");
    }
}

fn oversized_jpeg(source: &[u8], app1: Vec<u8>) -> Vec<u8> {
    let mut bytes = source.to_vec();
    let sof = bytes
        .windows(2)
        .position(|bytes| bytes == [0xff, 0xc0])
        .unwrap();
    bytes[sof + 5..sof + 7].copy_from_slice(&50_000u16.to_be_bytes());
    bytes[sof + 7..sof + 9].copy_from_slice(&60_000u16.to_be_bytes());
    // Keep the EXIF metadata past the initial sniff and after the frame header.
    let after_sof = sof + 2 + usize::from(u16::from_be_bytes([bytes[sof + 2], bytes[sof + 3]]));
    bytes.splice(after_sof..after_sof, app1);
    bytes.splice(2..2, segment(0xe2, &vec![0; 9000]));
    bytes
}
