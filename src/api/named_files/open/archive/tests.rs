use std::io::{Cursor, Read, Seek, SeekFrom};

use super::*;

#[path = "../../../../../tests/support/named_file_archives.rs"]
mod fixtures;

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
    let archive = index(source, prefix, bytes.len() as u64, format, ENTRY_JSON_BYTES);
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
            (long.as_str(), 3, Some(1_700_000_000_000)),
            ("override", 4, Some(-10_125)),
            ("undated", 0, None),
        ]
    );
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
fn named_archive_rejects_truncation_at_every_archive_byte() {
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
            assert!(
                read_index(&bytes[..len], format).0.is_none(),
                "{format:?} cut at {len}"
            );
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
