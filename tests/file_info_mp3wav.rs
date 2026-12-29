//! Exercise malformed and large sound files through the file-info helper.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("herdr-mp3wav-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn info(path: &Path) -> (Option<i32>, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr"))
        .args(["file", "info"])
        .arg(path)
        .arg("--json")
        .output()
        .unwrap();
    let reply =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    (output.status.code(), reply)
}

fn answer_or_refusal(path: &Path, sample: &Path, operation: &str, at: usize) {
    let (status, reply) = info(path);
    let acceptable = match status {
        Some(0) => reply["media"]["sound"] == true,
        Some(1) => matches!(
            reply["error"]["code"].as_str(),
            Some("info_malformed" | "info_unavailable")
        ),
        _ => false,
    };
    assert!(
        acceptable,
        "{} {operation} at {at}: {reply}",
        sample.display()
    );
}

#[test]
fn cuts_and_single_byte_changes_end_in_an_answer() {
    let dir = TempDir::new("damage");
    let mut runs = 0;
    for extension in ["mp3", "wav"] {
        let root = fixtures().join(extension);
        let path = dir.0.join(format!("damage.{extension}"));
        for folder in [&root, &root.join("refused")] {
            for entry in fs::read_dir(folder).unwrap() {
                let sample = entry.unwrap().path();
                if sample.extension().and_then(|ext| ext.to_str()) != Some(extension) {
                    continue;
                }
                let bytes = fs::read(&sample).unwrap();
                let len = bytes.len();
                let places = [0, 1, 3, 4, 8, 9, 12, 23, 35, 43, len / 4, len / 2, len - 1];
                for at in places
                    .into_iter()
                    .filter(|&at| at < len)
                    .collect::<BTreeSet<_>>()
                {
                    fs::write(&path, &bytes[..at]).unwrap();
                    answer_or_refusal(&path, &sample, "cut", at);
                    let mut changed = bytes.clone();
                    changed[at] ^= 0xff;
                    fs::write(&path, changed).unwrap();
                    answer_or_refusal(&path, &sample, "changed", at);
                    runs += 2;
                }
            }
        }
    }
    assert!(runs >= 340, "{runs} cases");
}

fn sync_safe(size: u32) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7f) as u8)
}

#[test]
fn a_cover_larger_than_the_read_budget_is_skipped() {
    const PICTURE_BYTES: u32 = 72 * 1024 * 1024;
    let dir = TempDir::new("cover");
    let path = dir.0.join("cover.mp3");
    let mut file = File::create(&path).unwrap();
    let picture_header = b"\x03image/png\0\x03\0";
    let picture_size = PICTURE_BYTES + picture_header.len() as u32;
    let title_frame = b"TIT2\0\0\0\x06\0\0\x03Title";
    let tag_size = 10 + picture_size + title_frame.len() as u32;
    file.write_all(b"ID3\x04\0\0").unwrap();
    file.write_all(&sync_safe(tag_size)).unwrap();
    file.write_all(b"APIC").unwrap();
    file.write_all(&sync_safe(picture_size)).unwrap();
    file.write_all(&[0, 0]).unwrap();
    file.write_all(picture_header).unwrap();
    file.seek(SeekFrom::Current(i64::from(PICTURE_BYTES)))
        .unwrap();
    file.write_all(title_frame).unwrap();
    file.write_all(&fs::read(fixtures().join("mp3/plain.mp3")).unwrap())
        .unwrap();
    drop(file);

    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    let outline = &reply["pages"]["structure"]["parts"][0]["value"];
    assert_eq!(outline["ID3v2"]["APIC"]["picture bytes"], PICTURE_BYTES);
    assert_eq!(outline["First frame"]["at"], tag_size + 10);
    assert_eq!(reply["parts"][1]["rows"][0]["value"], "Title");
}

#[test]
fn rf64_and_bw64_use_the_64_bit_data_size() {
    const DATA: u64 = (1 << 32) + 128;
    let dir = TempDir::new("wide");
    let stereo = fs::read(fixtures().join("wav/stereo.wav")).unwrap();
    for brand in [b"RF64", b"BW64"] {
        let path = dir.0.join("wide.wav");
        let mut file = File::create(&path).unwrap();
        file.write_all(brand).unwrap();
        file.write_all(b"\xff\xff\xff\xffWAVEds64").unwrap();
        file.write_all(&28_u32.to_le_bytes()).unwrap();
        file.write_all(&(DATA + 72).to_le_bytes()).unwrap();
        file.write_all(&DATA.to_le_bytes()).unwrap();
        file.write_all(&(DATA / 4).to_le_bytes()).unwrap();
        file.write_all(&0_u32.to_le_bytes()).unwrap();
        file.write_all(&stereo[12..40]).unwrap();
        file.write_all(&u32::MAX.to_le_bytes()).unwrap();
        file.set_len(DATA + 80).unwrap();
        drop(file);

        let (status, reply) = info(&path);
        assert_eq!(status, Some(0), "{reply}");
        assert_eq!(reply["parts"][0]["title"], "Sound");
        assert_eq!(reply["media"]["duration_ms"], 67_108_866);
        let outline = &reply["pages"]["structure"]["parts"][0]["value"];
        assert_eq!(outline["data"]["bytes"], DATA);
    }
}

#[test]
fn media_recognition_leaves_images_and_text_to_their_readers() {
    let dir = TempDir::new("signatures");
    let avif = include_bytes!("ws_api/named_files/fixtures/tiled.avif");
    for (name, bytes, expected) in [
        ("still.avif", avif.as_slice(), None),
        ("still.mp4", avif.as_slice(), None),
        (
            "prose.mp4",
            b"The ftyp box in MP4 files names brands.\n",
            None,
        ),
        ("file.toml", b"testftype = \"ok\"\n", Some("toml")),
        ("file.yaml", b"fLaC: true\n", Some("yaml")),
        ("sound.yaml", b"OggS: title\n", Some("yaml")),
        ("prose.mp3", b"ID3 tags in MP3 files...\n", None),
    ] {
        let path = dir.0.join(name);
        fs::write(&path, bytes).unwrap();
        let (_, reply) = info(&path);
        match expected {
            Some(format) => assert_eq!(reply["format"], format, "{name}"),
            None => assert_eq!(reply["error"]["code"], "info_unavailable", "{name}"),
        }
    }
}

#[test]
fn tagged_and_untagged_mp3s_do_not_need_an_mp3_extension() {
    let dir = TempDir::new("renamed");
    let path = dir.0.join("renamed.bin");
    for fixture in ["mp3/tagged.mp3", "mp3/plain.mp3"] {
        fs::copy(fixtures().join(fixture), &path).unwrap();
        let (status, reply) = info(&path);
        assert_eq!(status, Some(0), "{fixture}: {reply}");
        assert_eq!(reply["format"], "mp3");
    }
}

#[test]
fn quicktime_without_a_brand_can_find_a_late_index() {
    let mut bytes = fs::read(fixtures().join("mp4/tail.mp4")).unwrap();
    assert_eq!(&bytes[4..8], b"ftyp");
    bytes[4..8].copy_from_slice(b"free");
    let mut at = 0;
    loop {
        let len = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        if &bytes[at + 4..at + 8] == b"mdat" {
            let padding = 8192;
            bytes[at..at + 4].copy_from_slice(&((len + padding) as u32).to_be_bytes());
            bytes.splice(at + len..at + len, std::iter::repeat_n(0, padding));
            break;
        }
        at += len;
    }
    let dir = TempDir::new("legacy-mov");
    let path = dir.0.join("tail.mov");
    fs::write(&path, bytes).unwrap();
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["title"], "QuickTime video");
}

#[test]
fn a_brand_list_longer_than_the_first_bytes_is_still_an_mp4() {
    let mut bytes = fs::read(fixtures().join("mp4/fast.mp4")).unwrap();
    assert_eq!(&bytes[4..8], b"ftyp");
    let len = u32::from_be_bytes(*bytes.first_chunk().unwrap()) as usize;
    bytes.splice(len..len, b"isom".repeat(2500));
    bytes[..4].copy_from_slice(&((len + 10_000) as u32).to_be_bytes());
    let dir = TempDir::new("long-brands");
    let path = dir.0.join("long.mp4");
    fs::write(&path, bytes).unwrap();
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["title"], "MP4 video");
}

#[test]
fn track_facts_include_tracks_beyond_the_table_limit() {
    fn atoms(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
        std::iter::from_fn(move || {
            let len = u32::from_be_bytes(*bytes.first_chunk()?) as usize;
            let (atom, rest) = bytes.split_at_checked(len.max(8))?;
            bytes = rest;
            Some(atom)
        })
    }

    let bytes = fs::read(fixtures().join("mp4/fast.mp4")).unwrap();
    let mut many = Vec::new();
    for atom in atoms(&bytes) {
        if &atom[4..8] != b"moov" {
            many.extend(atom);
            continue;
        }
        let video = atoms(&atom[8..])
            .find(|part| &part[4..8] == b"trak")
            .unwrap();
        let len = atom.len() + 63 * video.len();
        many.extend((len as u32).to_be_bytes());
        many.extend(b"moov");
        for _ in 0..63 {
            many.extend(video);
        }
        many.extend(&atom[8..]);
    }
    let dir = TempDir::new("tracks");
    let path = dir.0.join("many.mp4");
    fs::write(&path, many).unwrap();
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["media"]["sound"], true);
    let codecs = reply["media"]["codecs"].as_str().unwrap();
    assert_eq!(codecs.split(',').count(), 65);
    assert!(codecs.ends_with(",mp4a.40.2"), "{codecs}");
    let table = reply["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["title"] == "Tracks")
        .unwrap();
    assert_eq!(table["rows"].as_array().unwrap().len(), 64);
    assert_eq!(table["total"], 65);
}
