use std::io::Cursor;

use crate::api::schema::InfoPart;

use super::*;

fn atom(tag: &[u8; 4], bytes: &[u8]) -> Vec<u8> {
    [
        (8 + bytes.len() as u32).to_be_bytes().as_slice(),
        tag,
        bytes,
    ]
    .concat()
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

fn packet_table(runs: &[(u32, u32)], offset: u32) -> Vec<u8> {
    let count = runs.iter().map(|(n, _)| n).sum::<u32>();
    let decode: Vec<_> = [0, runs.len() as u32]
        .into_iter()
        .chain(runs.iter().flat_map(|&(count, delta)| [count, delta]))
        .collect();
    [
        atom(b"stts", &words(&decode)),
        atom(b"stsz", &words(&[0, 1, count])),
        atom(b"stco", &words(&[0, 1, offset])),
        atom(b"stsc", &words(&[0, 1, 1, count, 1])),
    ]
    .concat()
}

fn track(id: u32, handler: &[u8; 4], length: u32, tables: &[u8], extras: &[u8]) -> Vec<u8> {
    let mut tkhd = words(&[0, 0, 0, id, 0, length]);
    tkhd.resize(84, 0);
    let mdia = [
        atom(b"mdhd", &words(&[0, 0, 0, 1000, length])),
        atom(b"hdlr", &[b"\0\0\0\0\0\0\0\0", handler.as_slice()].concat()),
        atom(b"minf", &atom(b"stbl", tables)),
    ]
    .concat();
    atom(
        b"trak",
        &[atom(b"tkhd", &tkhd), atom(b"mdia", &mdia), extras.to_vec()].concat(),
    )
}

fn movie(brand: &[u8; 4], length: u32, tracks: &[u8], payload: Option<usize>) -> Vec<u8> {
    let mut boxes = [
        atom(
            b"ftyp",
            &[brand.as_slice(), b"\0\0\0\0", brand.as_slice()].concat(),
        ),
        atom(
            b"moov",
            &[
                atom(b"mvhd", &words(&[0, 0, 0, 1000, length])),
                tracks.to_vec(),
            ]
            .concat(),
        ),
    ]
    .concat();
    if let Some(payload) = payload {
        boxes.extend(atom(b"mdat", &vec![0; payload]));
    }
    boxes
}

fn info(bytes: Vec<u8>) -> FormatInfo {
    read(&mut Source::new(Cursor::new(bytes)).unwrap()).unwrap()
}

fn has_cut(info: &FormatInfo) -> bool {
    info.parts.iter().any(|part| match part {
        InfoPart::Rows { title, rows } if title.as_deref() == Some("Problems") => {
            rows.iter().any(|row| row.label == "Cut short")
        }
        _ => false,
    })
}

#[test]
fn a_complete_index_without_data_is_cut_short() {
    let video = track(1, b"vide", 300, &packet_table(&[(3, 100)], 0), &[]);
    let found = info(movie(b"isom", 300, &video, None));
    assert!(has_cut(&found));
    assert_eq!(found.media.unwrap().frames, None);
}

#[test]
fn a_chunk_can_start_inside_the_file_but_name_bytes_past_the_end() {
    let video = |offset| track(1, b"vide", 300, &packet_table(&[(3, 100)], offset), &[]);
    let size = movie(b"isom", 300, &video(0), Some(3)).len() as u32;
    let whole = info(movie(b"isom", 300, &video(size - 3), Some(3)));
    assert!(!has_cut(&whole));
    assert_eq!(whole.media.unwrap().frames, Some(3));
    let short = info(movie(b"isom", 300, &video(size - 2), Some(3)));
    assert!(has_cut(&short));
    assert_eq!(short.media.unwrap().frames, None);
}

#[test]
fn only_the_referenced_text_track_is_a_chapter_track() {
    // The reference can come after the text tracks it names.
    let tracks = [
        track(2, b"text", 1000, &[], &[]),
        track(3, b"text", 1000, &[], &[]),
        track(
            1,
            b"vide",
            1000,
            &[],
            &atom(b"tref", &atom(b"chap", &words(&[2]))),
        ),
    ]
    .concat();
    let found = info(movie(b"isom", 1000, &tracks, None));
    let rows = found
        .parts
        .iter()
        .find_map(|part| match part {
            InfoPart::Table { title, rows, .. } if title.as_deref() == Some("Tracks") => Some(rows),
            _ => None,
        })
        .unwrap();
    let kinds: Vec<_> = rows.iter().map(|row| row.first().unwrap()).collect();
    use crate::api::schema::InfoCell;
    assert_eq!(
        kinds,
        [
            &Some(InfoCell::Text("chapters".into())),
            &Some(InfoCell::Text("subtitles".into())),
            &Some(InfoCell::Text("picture".into())),
        ]
    );
}

#[test]
fn a_quicktime_file_with_only_sound_says_so() {
    let audio = track(1, b"soun", 1000, &[], &[]);
    let found = info(movie(b"qt  ", 1000, &audio, None));
    assert_eq!(found.title, "QuickTime sound");
}

fn picture_with_length(
    clock: u32,
    declared: u32,
    runs: &[(u32, u32)],
    offsets: &[u8],
    edits: &[u8],
) -> FormatInfo {
    let samples: u32 = runs.iter().map(|&(count, _)| count).sum();
    let decoded = runs.iter().map(|&(count, step)| count * step).sum();
    let video = |at| {
        let tables = [packet_table(runs, at), offsets.to_vec()].concat();
        track(1, b"vide", decoded, &tables, edits)
    };
    let offset = movie(b"isom", declared, &video(0), None).len() as u32 + 8;
    let mut bytes = movie(b"isom", declared, &video(offset), Some(samples as usize));
    for tag in [b"mvhd", b"mdhd"] {
        let at = bytes.windows(4).position(|word| word == tag).unwrap();
        bytes[at + 16..at + 20].copy_from_slice(&clock.to_be_bytes());
    }
    info(bytes)
}

#[test]
fn the_declared_length_can_hold_the_last_picture() {
    let edits = atom(b"edts", &atom(b"elst", &words(&[0, 1, 5465, 0, 1 << 16])));
    let found = picture_with_length(600, 5465, &[(263, 20), (1, 10)], &[], &edits);
    assert_eq!(found.media.unwrap().duration_ms, Some(9108));

    let found = picture_with_length(1000, 1534, &[(42, 34), (2, 36), (1, 16)], &[], &[]);
    let wire = found.media.unwrap();
    assert_eq!(wire.frames, Some(45));
    assert_eq!(wire.duration_ms, Some(1534));
}

#[test]
fn a_short_declared_length_reaches_the_end_of_the_last_picture() {
    let offsets = atom(
        b"ctts",
        &words(&[0, 6, 1, 200, 1, 600, 2, 100, 1, 700, 1, 100, 1, 200]),
    );
    for declared in [1000, 1100] {
        let found = picture_with_length(
            1000,
            declared,
            &[(4, 100), (1, 300), (2, 100)],
            &offsets,
            &[],
        );
        let wire = found.media.unwrap();
        assert_eq!(wire.frame_times_us.last(), Some(&1_100_000));
        assert_eq!(wire.duration_ms, Some(1200));
        assert_eq!(wire.frame_rate, Some([7, 1]));
    }
}

#[test]
fn the_wire_includes_exactly_five_thousand_uneven_times() {
    for count in [5000, 5001] {
        let runs = [(2500, 20), (count - 2500, 21)];
        let duration = runs.iter().map(|(count, step)| count * step).sum();
        let video = |offset| track(1, b"vide", duration, &packet_table(&runs, offset), &[]);
        let offset = movie(b"isom", duration, &video(0), None).len() as u32 + 8;
        let wire = info(movie(
            b"isom",
            duration,
            &video(offset),
            Some(count as usize),
        ))
        .media
        .unwrap();
        assert_eq!(wire.frames, Some(u64::from(count)));
        assert!(wire.uneven);
        assert_eq!(
            wire.frame_times_us.len(),
            if count == 5000 { 5000 } else { 0 }
        );
    }
}

#[test]
fn a_delayed_steady_track_says_its_first_frame_on_the_wire() {
    let edits = atom(
        b"edts",
        &atom(
            b"elst",
            &words(&[0, 2, 400, u32::MAX, 1 << 16, 300, 0, 1 << 16]),
        ),
    );
    let video = |offset| track(1, b"vide", 300, &packet_table(&[(3, 100)], offset), &edits);
    let offset = movie(b"isom", 700, &video(0), None).len() as u32 + 8;
    let wire = info(movie(b"isom", 700, &video(offset), Some(3)))
        .media
        .unwrap();
    assert_eq!(wire.frames, Some(3));
    assert_eq!(wire.frame_rate, Some([10, 1]));
    assert_eq!(wire.first_frame_us, Some(400_000));
    assert!(wire.frame_times_us.is_empty());
}

#[test]
fn fragments_use_the_decode_origin_default_duration_and_signed_offsets() {
    let video = track(1, b"vide", 0, &packet_table(&[], 0), &[]);
    let mvex = atom(b"mvex", &atom(b"trex", &words(&[0, 1, 1, 100, 1, 0])));
    let mut file = movie(b"isom", 0, &[video, mvex].concat(), None);
    let traf = [
        atom(b"tfhd", &words(&[0x020000, 1])),
        atom(b"tfdt", &words(&[0, 400])),
        atom(b"trun", &words(&[0x01000800, 3, 100, (-100_i32) as u32, 0])),
    ];
    file.extend(atom(b"moof", &atom(b"traf", &traf.concat())));
    file.extend(atom(b"mdat", &[0; 3]));
    let wire = info(file).media.unwrap();
    assert_eq!(wire.duration_ms, Some(700));
    assert_eq!(wire.frames, Some(3));
    assert_eq!(wire.first_frame_us, Some(400_000));
    assert_eq!(wire.frame_rate, Some([10, 1]));
}

fn simple_fragment(start: u32, edits: &[u8]) -> FormatInfo {
    let video = track(1, b"vide", 0, &packet_table(&[], 0), edits);
    let mvex = atom(b"mvex", &atom(b"trex", &words(&[0, 1, 1, 100, 100, 0])));
    let mut file = movie(b"isom", 0, &[video, mvex].concat(), None);
    let traf = [
        atom(b"tfhd", &words(&[0x020000, 1])),
        atom(b"tfdt", &words(&[0, start])),
        atom(b"trun", &words(&[0, 10])),
    ];
    file.extend(atom(b"moof", &atom(b"traf", &traf.concat())));
    file.extend(atom(b"mdat", &[0; 1000]));
    info(file)
}

fn picture_row<'a>(info: &'a FormatInfo, label: &str) -> Option<&'a str> {
    info.parts.iter().find_map(|part| match part {
        InfoPart::Rows { title, rows } if title.as_deref() == Some("Picture") => rows
            .iter()
            .find(|row| row.label == label)
            .map(|row| row.value.as_str()),
        _ => None,
    })
}

#[test]
fn an_open_fragment_edit_extends_past_the_short_leading_edit() {
    let edits = atom(
        b"edts",
        &atom(
            b"elst",
            &words(&[0, 2, 80, u32::MAX, 1 << 16, 0, 0, 1 << 16]),
        ),
    );
    let found = simple_fragment(0, &edits);
    assert_eq!(picture_row(&found, "Bit rate"), Some("8 kbit/s"));
    let wire = found.media.unwrap();
    assert_eq!(wire.duration_ms, Some(1080));
    assert_eq!(wire.first_frame_us, Some(80_000));
    assert_eq!(wire.frames, Some(10));
}

#[test]
fn a_late_fragment_has_a_timeline_end_and_an_independent_coded_bitrate() {
    let open = atom(b"edts", &atom(b"elst", &words(&[0, 1, 0, 0, 1 << 16])));
    for edits in [b"".as_slice(), open.as_slice()] {
        let found = simple_fragment(1000, edits);
        assert_eq!(picture_row(&found, "Bit rate"), Some("8 kbit/s"));
        let wire = found.media.unwrap();
        assert_eq!(wire.duration_ms, Some(2000));
        assert_eq!(wire.first_frame_us, Some(1_000_000));
        assert_eq!(wire.frames, Some(10));
    }
}

#[test]
fn hevc_pixel_warning_distinguishes_main_10_from_high_chroma() {
    for (chroma, depth, warned) in [(1, 0, false), (1, 2, false), (2, 0, true), (3, 2, true)] {
        let mut config = [0; 23];
        config[0] = 1;
        config[1] = if chroma > 1 {
            4
        } else if depth > 0 {
            2
        } else {
            1
        };
        config[12] = 30;
        config[16] = chroma;
        config[17] = depth;
        config[18] = depth;
        let entry = atom(b"hvc1", &[vec![0; 78], atom(b"hvcC", &config)].concat());
        let table = atom(b"stsd", &[words(&[0, 1]), entry].concat());
        let video = track(1, b"vide", 1000, &table, &[]);
        let found = info(movie(b"isom", 1000, &video, None));
        let warning = found.parts.iter().find_map(|part| match part {
            InfoPart::Rows { title, rows } if title.as_deref() == Some("Problems") => {
                rows.iter().find(|row| row.label.ends_with(" pixels"))
            }
            _ => None,
        });
        assert_eq!(warning.is_some(), warned, "chroma {chroma}, depth {depth}");
        if let Some(warning) = warning {
            assert!(warning.value.contains("8 or 10 bits"));
        }
    }
}

#[test]
fn copy_repairs_follow_the_major_brand_and_keep_mov_data_tracks() {
    let entry = atom(b"hev1", &[vec![0; 78], atom(b"hvcC", &[])].concat());
    let table = atom(b"stsd", &[words(&[0, 1]), entry].concat());
    let video = track(1, b"vide", 1000, &table, &[]);
    for (brand, extension) in [
        (Some(b"qt  "), "mov"),
        (None, "mov"),
        (Some(b"isom"), "mp4"),
    ] {
        let bytes = movie(brand.unwrap_or(b"qt  "), 1000, &video, None);
        let index = u32_at(&bytes, 0).unwrap() as usize;
        let prefix = if brand.is_some() {
            &bytes[..index]
        } else {
            &[]
        };
        let file = [prefix, &atom(b"mdat", &[0]), &bytes[index..]].concat();
        let found = info(file);
        let problems = found
            .parts
            .iter()
            .find_map(|part| match part {
                InfoPart::Rows { title, rows } if title.as_deref() == Some("Problems") => {
                    Some(rows)
                }
                _ => None,
            })
            .unwrap();
        for label in ["Index at the end", "Tagged hev1"] {
            let row = problems.iter().find(|row| row.label == label).unwrap();
            let command = row.value.lines().nth(1).unwrap();
            assert!(
                command.starts_with(&format!("ffmpeg -i in.{extension} ")),
                "{command}"
            );
            assert!(command.ends_with(&format!(" out.{extension}")), "{command}");
            assert_eq!(command.contains(r#"-map "0:d?""#), extension == "mov");
        }
    }
}
