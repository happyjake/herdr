use std::io::{Cursor, Read, Seek, SeekFrom};

use super::*;
use crate::api::named_files::archive_fixtures as fixtures;

struct Meter<'a> {
    bytes: Cursor<&'a [u8]>,
    read: &'a mut u64,
}

impl Read for Meter<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.bytes.read(buf)?;
        *self.read += count as u64;
        assert!(*self.read <= READ_BYTES, "archive read past 16 MiB");
        Ok(count)
    }
}

impl Seek for Meter<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let at = self.bytes.seek(pos)?;
        assert!(
            at <= self.bytes.get_ref().len() as u64,
            "seek outside the archive"
        );
        Ok(at)
    }
}

fn read_index(bytes: &[u8], format: Format) -> (Option<PaneFileArchive>, u64) {
    let prefix = &bytes[..bytes.len().min(8192)];
    let mut read = prefix.len() as u64;
    let source = Meter {
        bytes: Cursor::new(bytes),
        read: &mut read,
    };
    let archive = index(
        source,
        prefix,
        bytes.len() as u64,
        format,
        ENTRY_JSON_BYTES,
        false,
    );
    (archive, read)
}

#[test]
fn named_archive_zip_rejects_invalid_directory_offsets_and_counts() {
    let zip = fixtures::zip(&[b"file", b"dir/"], 0);
    assert_eq!(read_index(&zip, Format::Zip).0.unwrap().entries.len(), 2);
    let end = zip.len() - 22;
    for offset in [end as u32, zip.len() as u32 + 1, u32::MAX] {
        let mut damaged = zip.clone();
        damaged[end + 16..end + 20].copy_from_slice(&offset.to_le_bytes());
        assert!(read_index(&damaged, Format::Zip).0.is_none());
    }
    for (local, total) in [(1u16, 2u16), (1, 1), (3, 3)] {
        let mut damaged = zip.clone();
        damaged[end + 8..end + 10].copy_from_slice(&local.to_le_bytes());
        damaged[end + 10..end + 12].copy_from_slice(&total.to_le_bytes());
        assert!(read_index(&damaged, Format::Zip).0.is_none());
    }
    let directory = u32::from_le_bytes(zip[end + 16..end + 20].try_into().unwrap()) as usize;
    let mut damaged = zip;
    damaged[directory + 42..directory + 46].copy_from_slice(&(directory as u32).to_le_bytes());
    assert!(read_index(&damaged, Format::Zip).0.is_none());
}

fn zip64(count: u64) -> Vec<u8> {
    let mut zip = fixtures::zip(&[b"large"], 0);
    let at = zip.len() - 22;
    let end = zip.split_off(at);
    zip.extend(b"PK\x06\x06");
    zip.extend(44u64.to_le_bytes());
    zip.extend([45, 0, 45, 0]);
    zip.extend([0; 8]);
    zip.extend(count.to_le_bytes());
    zip.extend(count.to_le_bytes());
    zip.extend(end[12..16].iter());
    zip.extend([0; 4]);
    zip.extend(end[16..20].iter());
    zip.extend([0; 4]);
    zip.extend(b"PK\x06\x07\0\0\0\0");
    zip.extend((at as u64).to_le_bytes());
    zip.extend(1u32.to_le_bytes());
    zip.extend(&end[..8]);
    zip.extend([0xff; 12]);
    zip.extend([0; 2]);
    zip
}

#[test]
fn named_archive_zip64_rejects_unbounded_counts_and_accepts_real_records() {
    assert!(read_index(&zip64(u64::MAX), Format::Zip).0.is_none());
    let zip = zip64(1);
    let archive = read_index(&zip, Format::Zip).0.unwrap();
    assert_eq!(archive.entries[0].name, "large");
    assert!(!archive.more);
    for len in 0..zip.len() {
        assert!(
            read_index(&zip[..len], Format::Zip).0.is_none(),
            "cut at {len}"
        );
    }
    let mut zip = zip;
    let classic = fixtures::zip(&[b"large"], 0);
    let end = zip.len() - 22;
    zip[end..].copy_from_slice(&classic[classic.len() - 22..]);
    assert_eq!(read_index(&zip, Format::Zip).0.unwrap().entries.len(), 1);
}

#[test]
fn named_archive_zip64_uses_authoritative_disk_numbers() {
    let mut zip = zip64(1);
    let end = zip.len() - 22;
    zip[end + 4..end + 8].fill(0xff);
    let archive = read_index(&zip, Format::Zip).0.unwrap();
    assert_eq!(archive.entries[0].name, "large");
    assert!(!archive.more);

    let zip64_end = end - 20 - 56;
    for disk in [16, 20] {
        let mut split = zip.clone();
        split[zip64_end + disk] = 1;
        assert!(read_index(&split, Format::Zip).0.is_none());
    }
    let mut classic = fixtures::zip(&[b"file"], 0);
    let end = classic.len() - 22;
    classic[end + 4..end + 8].fill(0xff);
    assert!(read_index(&classic, Format::Zip).0.is_none());
}

#[test]
fn named_archive_zip_prefers_the_directory_outside_a_comment() {
    let mut zip = fixtures::zip(&[b"file"], 0);
    let comment_len = zip.len() - 2;
    zip[comment_len..].copy_from_slice(&26u16.to_le_bytes());
    zip.extend(b"note");
    let fake_end_at = zip.len() as u32;
    let mut fake = fixtures::zip(&[], 0);
    fake[16..20].copy_from_slice(&fake_end_at.to_le_bytes());
    zip.extend(fake);
    let archive = read_index(&zip, Format::Zip).0.unwrap();
    assert_eq!(archive.entries[0].name, "file");
    assert!(!archive.more);
}

#[test]
fn named_archive_zip_decodes_each_name_from_its_metadata() {
    fn unicode_path(version: u8, crc: u32, path: &[u8]) -> Vec<u8> {
        let mut extra = 0x7075u16.to_le_bytes().to_vec();
        extra.extend((path.len() as u16 + 5).to_le_bytes());
        extra.push(version);
        extra.extend(crc.to_le_bytes());
        extra.extend(path);
        extra
    }

    let crc = 0x1073_0780; // CRC-32 of legacy.txt
    let valid = unicode_path(1, crc, "雪\n.txt".as_bytes());
    let wrong_crc = unicode_path(1, crc ^ 1, b"ignored");
    let wrong_version = unicode_path(2, crc, b"ignored");
    let invalid_utf8 = unicode_path(1, crc, b"\xff");
    let zip = fixtures::zip_with_metadata(
        &[
            (b"caf\x82.txt", 0, &[]),
            ("café.txt".as_bytes(), 0, &[]),
            (b"bad\xff.txt", 1 << 11, &[]),
            (b"legacy.txt", 1 << 11, &valid),
            (b"legacy.txt", 0, &wrong_crc),
            (b"legacy.txt", 0, &wrong_version),
            (b"legacy.txt", 0, &invalid_utf8),
        ],
        0,
    );
    let archive = read_index(&zip, Format::Zip).0.unwrap();
    assert_eq!(
        archive
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        [
            "café.txt",
            "café.txt",
            "bad�.txt",
            "雪�.txt",
            "legacy.txt",
            "legacy.txt",
            "legacy.txt",
        ]
    );
}

#[test]
fn named_archive_zip_shows_names_that_windows_wrote_in_china() {
    let encode = |name: &str| encoding_rs::GB18030.encode(name).0.into_owned();
    let names = [
        "中文说明.txt",
        "报告/2008年 总结.doc",
        // Its second byte is a backslash.
        "北京乗車.txt",
        // One of four bytes, and one that GB2312 did not have.
        "汉字㐀镕.txt",
    ];
    let stored = names.map(encode);
    assert!(stored[2].contains(&b'\\'));
    let entries: Vec<_> = stored.iter().map(Vec::as_slice).collect();
    let archive = read_index(&fixtures::zip(&entries, 0), Format::Zip)
        .0
        .unwrap();
    let shown: Vec<_> = archive.entries.iter().map(|entry| &entry.name).collect();
    assert_eq!(shown, names);

    // A name in code page 437 has letters with accents beside plain ones, and
    // bytes that no writer in China leaves are not its either.
    let western: [&[u8]; 5] = [
        b"caf\x82.txt",
        b"\x9aber Gr\x94\xe1e.txt",
        b"\x81bung.txt",
        b"\xd6\xd0\xff.txt",
        b"\xd6\xd0\xd6",
    ];
    let archive = read_index(&fixtures::zip(&western, 0), Format::Zip)
        .0
        .unwrap();
    let shown: Vec<_> = archive.entries.iter().map(|entry| &entry.name).collect();
    assert_eq!(shown[..3], ["café.txt", "Über Größe.txt", "übung.txt"]);
    assert!(
        shown[3..].iter().all(|name| !name.contains('中')),
        "{shown:?}"
    );
}

#[test]
fn a_zip_name_in_chinese_is_read_whole_and_cut_at_a_character() {
    let long = format!("中{}", "㐀".repeat(1024));
    let stored = encoding_rs::GB18030.encode(&long).0;
    let text = zip::decode_name(&stored, 0, 64);
    assert!(long.starts_with(&*text) && (64..68).contains(&text.len()));
    let broken = [&*stored, b"\xd6"].concat();
    assert!(!zip::decode_name(&broken, 0, 64).contains('中'));
    // Windows writes the euro sign in one byte.
    assert_eq!(zip::decode_name(b"\x80\xd6\xd0", 0, 64), "€中");
}

#[test]
fn a_backslash_inside_a_character_divides_no_path() {
    for (stored, divided) in [
        // 北\乗, 乗\北, and one of four bytes before a separator.
        (&b"\xb1\xb1\\\x81\\"[..], &b"\xb1\xb1/\x81\\"[..]),
        (b"\x81\\\\\xb1\xb1", b"\x81\\/\xb1\xb1"),
        (b"\x81\x39\xee\x39\\\xb1\xb1", b"\x81\x39\xee\x39/\xb1\xb1"),
        // Code page 437, where each byte is a character.
        (b"caf\x82\\a\\b", b"caf\x82/a/b"),
    ] {
        let text = zip::decode_name(stored, 0, 64);
        let mut path = stored.to_vec();
        zip::divide_at_backslashes(&mut path, &text);
        assert_eq!(path, divided, "{text}");
        let parts = path.split(|&byte| byte == b'/').count();
        assert_eq!(parts, text.split('\\').count(), "{text}");
    }
}

#[test]
fn named_archive_zip64_omits_inexact_sizes() {
    for (size, expected) in [
        (9_007_199_254_740_991u64, Some(9_007_199_254_740_991u64)),
        (9_007_199_254_740_993, None),
    ] {
        let mut extra = b"\x01\0\x08\0".to_vec();
        extra.extend(size.to_le_bytes());
        let mut zip = fixtures::zip_with_metadata(&[(b"large", 0, &extra)], 0);
        let end = zip.len() - 22;
        let central = u32::from_le_bytes(zip[end + 16..end + 20].try_into().unwrap()) as usize;
        zip[central + 24..central + 28].fill(0xff);
        let archive = read_index(&zip, Format::Zip).0.unwrap();
        let entry = serde_json::to_value(&archive.entries[0]).unwrap();
        assert_eq!(entry["name"], "large");
        assert_eq!(
            entry.get("size"),
            expected.map(serde_json::Value::from).as_ref()
        );
        assert!(!archive.more);
    }
}

#[test]
fn named_archive_name_clipping_does_not_signal_more_entries() {
    let name = "x".repeat(1025);
    let zip = fixtures::zip(&[name.as_bytes()], 0);
    let mut tar = Vec::new();
    fixtures::tar_entry(
        &mut tar,
        b"pax",
        b'x',
        &pax_records(&[&format!("path={name}")]),
    );
    fixtures::tar_entry(&mut tar, b"ignored", b'0', b"abc");
    tar.extend([0; 1024]);
    let gzip = fixtures::gzip(&tar);
    for (bytes, format) in [
        (zip, Format::Zip),
        (tar, Format::Tar),
        (gzip, Format::TarGz),
    ] {
        let archive = read_index(&bytes, format).0.unwrap();
        assert_eq!(archive.entries.len(), 1);
        assert_eq!(archive.entries[0].name, &name[..1024]);
        assert!(!archive.more, "{format:?}");
    }
}

#[test]
fn named_archive_zip_counts_bytes_read_even_after_seeking() {
    let zip = fixtures::zip(&[b"file".as_slice(); 300], u16::MAX);
    let (archive, read) = read_index(&zip, Format::Zip);
    let archive = archive.unwrap();
    assert!(archive.more);
    assert_eq!(archive.entries.len(), 254);
    assert!(read > READ_BYTES - 66000);
}

#[test]
fn named_archive_tar_supports_gnu_long_names_and_pax_metadata() {
    let mut tar = Vec::new();
    let long = "nested/".repeat(40) + "file";
    let mut name = long.as_bytes().to_vec();
    name.push(0);
    fixtures::tar_entry(&mut tar, b"././@LongLink", b'L', &name);
    fixtures::tar_entry(&mut tar, b"ignored", b'0', b"abc");
    fixtures::tar_entry(
        &mut tar,
        b"PaxHeader",
        b'x',
        b"17 path=override\n17 mtime=-10.125\n9 size=4\n",
    );
    let mut header = fixtures::tar_header(b"ignored", 0, b'0');
    header[136..148].fill(0);
    fixtures::tar_checksum(&mut header);
    tar.extend(header);
    tar.extend(b"data");
    tar.resize(tar.len().next_multiple_of(512), 0);
    header[..7].copy_from_slice(b"undated");
    fixtures::tar_checksum(&mut header);
    tar.extend(header);
    tar.extend([0; 1024]);
    let archive = read_index(&tar, Format::Tar).0.unwrap();
    assert!(!archive.more);
    assert_eq!(
        archive
            .entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.size, entry.modified_ms))
            .collect::<Vec<_>>(),
        [
            (long.as_str(), Some(3), Some(1_700_000_000_000)),
            ("override", Some(4), Some(-10_125)),
            ("undated", Some(0), None),
        ]
    );
}

fn pax_records(records: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        let body = record.len() + 2; // Space and newline.
        let mut length = body + 1;
        while length != body + length.to_string().len() {
            length = body + length.to_string().len();
        }
        bytes.extend(format!("{length} {record}\n").bytes());
    }
    bytes
}

#[test]
fn named_archive_pax_omits_inexact_timestamps() {
    let cases = [
        ("mtime=9007199254740.991", Some(9_007_199_254_740_991i64)),
        ("mtime=9007199254740.993", None),
        ("mtime=-9007199254740.993", None),
        ("mtime=999999999999999999999999999999999999999999.000", None),
    ];
    for (record, expected) in cases {
        let mut tar = Vec::new();
        fixtures::tar_entry(&mut tar, b"pax", b'x', &pax_records(&[record]));
        fixtures::tar_entry(&mut tar, b"file", b'0', b"abc");
        tar.extend([0; 1024]);
        let archive = read_index(&tar, Format::Tar).0.unwrap();
        assert_eq!(archive.entries[0].name, "file");
        let entry = serde_json::to_value(&archive.entries[0]).unwrap();
        assert_eq!(
            entry.get("modified_ms"),
            expected.map(serde_json::Value::from).as_ref(),
            "{record}"
        );
        assert!(!archive.more);
    }
}

#[test]
fn named_archive_pax_sparse_uses_the_original_name_and_logical_size() {
    let cases: &[(&[&str], &[u8])] = &[
        (
            &[
                "GNU.sparse.major=1",
                "GNU.sparse.minor=0",
                "GNU.sparse.realsize=1048576",
            ],
            b"1\n0\n4096\n",
        ),
        (
            &[
                "GNU.sparse.size=1048576",
                "GNU.sparse.numblocks=1",
                "GNU.sparse.map=0,4096",
            ],
            b"",
        ),
    ];
    for &(records, map) in cases {
        let mut tar = Vec::new();
        let mut records = records.to_vec();
        records.push("GNU.sparse.name=hole");
        fixtures::tar_entry(&mut tar, b"pax", b'x', &pax_records(&records));
        let mut payload = map.to_vec();
        payload.resize(payload.len().next_multiple_of(512) + 4096, 0);
        fixtures::tar_entry(&mut tar, b"./GNUSparseFile.1/hole", b'0', &payload);
        fixtures::tar_entry(&mut tar, b"next", b'0', b"abc");
        tar.extend([0; 1024]);
        let archive = read_index(&tar, Format::Tar).0.unwrap();
        let entries = serde_json::to_value(archive.entries).unwrap();
        assert_eq!(entries[0]["name"], "hole");
        assert_eq!(entries[0]["size"], 1_048_576);
        assert_eq!(entries[1]["name"], "next");
        assert!(!archive.more);
    }
}

#[test]
fn named_archive_old_gnu_sparse_skips_extensions_and_keeps_logical_size() {
    let mut header = fixtures::tar_header(b"hole", 4096, b'S');
    header[257..265].copy_from_slice(b"ustar  \0");
    header[482] = 1;
    header[483..495].copy_from_slice(b"00004000000\0"); // 1 MiB logical.
    let mut extension = [0; 512];
    for (index, sparse) in header[386..482]
        .chunks_exact_mut(24)
        .chain(extension[..96].chunks_exact_mut(24))
        .enumerate()
    {
        sparse[..12].copy_from_slice(format!("{:011o}\0", index * 4096).as_bytes());
        sparse[12..].copy_from_slice(b"00000001000\0"); // 512 stored bytes per extent.
    }
    fixtures::tar_checksum(&mut header);
    let mut tar = header.to_vec();
    tar.extend(extension);
    tar.extend([0; 4096]);
    fixtures::tar_entry(&mut tar, b"next", b'0', b"abc");
    tar.extend([0; 1024]);
    for (bytes, format) in [(&tar, Format::Tar), (&fixtures::gzip(&tar), Format::TarGz)] {
        let archive = read_index(bytes, format).0.unwrap();
        let entries = serde_json::to_value(archive.entries).unwrap();
        assert_eq!(entries[0]["name"], "hole");
        assert_eq!(entries[0]["size"], 1_048_576);
        assert_eq!(entries[1]["name"], "next");
        assert!(!archive.more);
    }
}

#[test]
fn named_archive_stops_before_an_unsupported_sparse_member() {
    let mut first = Vec::new();
    fixtures::tar_entry(&mut first, b"first", b'0', b"abc");
    let mut pax = first.clone();
    fixtures::tar_entry(
        &mut pax,
        b"pax",
        b'x',
        &pax_records(&[
            "GNU.sparse.major=3",
            "GNU.sparse.minor=0",
            "GNU.sparse.name=hole",
            "GNU.sparse.realsize=1048576",
        ]),
    );
    fixtures::tar_entry(&mut pax, b"synthetic", b'0', b"abc");
    pax.extend([0; 1024]);
    let mut old = first;
    old.extend(fixtures::tar_header(b"unsupported", 3, b'S'));
    for bytes in [pax, old] {
        let archive = read_index(&bytes, Format::Tar).0.unwrap();
        assert!(archive.more);
        assert_eq!(archive.entries.len(), 1);
        assert_eq!(archive.entries[0].name, "first");
    }
}

#[test]
fn named_archive_gzip_corruption_is_detected_before_a_declared_large_skip() {
    let tar = fixtures::tar_header(b"large", READ_BYTES, b'0');
    let mut gzip = fixtures::gzip(&tar);
    let crc = gzip.len() - 8;
    gzip[crc] ^= 1;
    assert!(read_index(&gzip, Format::TarGz).0.is_none());
}

#[test]
fn named_archive_tar_rejects_an_overflowing_size_and_bounds_header_chains() {
    let mut header = fixtures::tar_header(b"file", 0, b'0');
    header[124..136].fill(0xff);
    header[124] = 0xbf;
    fixtures::tar_checksum(&mut header);
    assert!(read_index(&header, Format::Tar).0.is_none());
    let header = fixtures::tar_header(b"././@LongLink", 0, b'K');
    let tar = header.repeat((READ_BYTES as usize / header.len()) + 1);
    let (archive, read) = read_index(&tar, Format::Tar);
    let archive = archive.unwrap();
    assert!(archive.more);
    assert!(archive.entries.is_empty());
    assert_eq!(read, READ_BYTES);
}

#[test]
fn named_archive_distinguishes_truncated_data_from_broken_structure() {
    let zip = fixtures::zip(&[b"file"], 0);
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, b"file", b'0', b"abc");
    tar.extend([0; 1024]);
    let gzip = fixtures::gzip(&tar);
    for (bytes, format) in [
        (zip, Format::Zip),
        (tar, Format::Tar),
        (gzip, Format::TarGz),
    ] {
        assert_eq!(
            read_index(&bytes, format).0.unwrap().entries[0].name,
            "file"
        );
        for len in 0..bytes.len() {
            let mut inflated = Vec::new();
            let available = if format == Format::TarGz {
                let _ = flate2::read::GzDecoder::new(&bytes[..len]).read_to_end(&mut inflated);
                inflated.len()
            } else {
                len
            };
            let partial = read_index(&bytes[..len], format).0;
            if format != Format::Zip && (512..515).contains(&available) {
                let archive = partial.expect("the entry header was read before EOF");
                assert!(archive.more);
                assert_eq!(archive.entries[0].name, "file");
            } else {
                assert!(partial.is_none(), "{format:?} cut at {len}");
            }
        }
    }
}

#[test]
fn named_archive_gzip_stops_at_the_inflated_walk_bound() {
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, b"first", b'0', b"abc");
    fixtures::tar_entry(
        &mut tar,
        b"large",
        b'0',
        &vec![0; 3 * READ_BYTES as usize / 2],
    );
    fixtures::tar_entry(&mut tar, b"after", b'0', b"abc");
    tar.extend([0; 1024]);
    let gzip = fixtures::gzip(&tar);
    assert!(gzip.len() < READ_BYTES as usize / 100);
    let (archive, _) = read_index(&gzip, Format::TarGz);
    let archive = archive.unwrap();
    assert!(archive.more);
    assert_eq!(
        archive
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["first", "large"]
    );
}

#[test]
fn named_archive_gzip_stops_at_the_compressed_read_bound() {
    // Legal empty gzip members with large extra fields use up input without
    // advancing the tar stream or coming near the inflated walk bound.
    let member = flate2::GzBuilder::new()
        .extra(vec![0; u16::MAX as usize])
        .write(Vec::new(), flate2::Compression::fast())
        .finish()
        .unwrap();
    let mut gzip = member.repeat(READ_BYTES as usize / member.len() + 1);
    let mut tar = Vec::new();
    fixtures::tar_entry(&mut tar, b"after", b'0', b"abc");
    tar.extend([0; 1024]);
    gzip.extend(fixtures::gzip(&tar));
    let (archive, read) = read_index(&gzip, Format::TarGz);
    assert_eq!(read, READ_BYTES);
    let archive = archive.unwrap();
    assert!(archive.more);
    assert!(archive.entries.is_empty());
}
