//! Exercise damaged ISO files through the same helper that reads real files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/mp4")
}

fn info(path: &Path) -> (Option<i32>, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr"))
        .arg("file")
        .arg("info")
        .arg(path)
        .arg("--json")
        .output()
        .unwrap();
    let reply = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{}: {error}: {output:?}", path.display()));
    (output.status.code(), reply)
}

#[test]
fn a_fast_start_clip_names_the_picture_and_sound_for_a_player() {
    let (status, reply) = info(&fixtures().join("fast.mp4"));
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(
        reply["media"],
        json!({
            "codecs": "avc1.640028,mp4a.40.2",
            "duration_ms": 500,
            "frames": 6,
            "frame_rate": [12, 1],
            "sound": true
        })
    );
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("herdr-mp4-damage-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn damage_to_each_fixture_still_gives_an_answer_or_refusal() {
    let scratch = Scratch::new();
    let root = fixtures();
    let mut samples = Vec::new();
    for dir in [&root, &root.join("refused")] {
        samples.extend(
            fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext != "json")),
        );
    }
    samples.sort();
    assert!(!samples.is_empty());
    std::thread::scope(|scope| {
        // Each check launches the real CLI and helper. Overlap that startup
        // cost while keeping the number of child processes bounded.
        for files in samples.chunks(samples.len().div_ceil(8)) {
            let directory = &scratch.0;
            scope.spawn(move || {
                for fixture in files {
                    damage_fixture(fixture, directory);
                }
            });
        }
    });
}

fn damage_fixture(fixture: &Path, directory: &Path) {
    let path = directory.join(fixture.file_name().unwrap());
    let original = fs::read(fixture).unwrap();
    let check = |bytes: &[u8], damage, at| {
        fs::write(&path, bytes).unwrap();
        let (status, reply) = info(&path);
        let answered = match status {
            Some(0) => reply["format"] == "mp4",
            Some(1) => matches!(
                reply["error"]["code"].as_str(),
                Some("info_unavailable" | "info_malformed")
            ),
            _ => false,
        };
        assert!(answered, "{} {damage} at {at}: {reply}", fixture.display());
    };
    let mut cuts = vec![0, 7, 8, original.len() - 1];
    cuts.extend((1..9).map(|index| original.len() * index / 9));
    cuts.sort_unstable();
    cuts.dedup();
    for at in cuts {
        check(&original[..at], "cut", at);
    }

    let mut flips: Vec<_> = (0..9).map(|index| original.len() * index / 9).collect();
    for tag in [
        b"moov", b"stsz", b"stts", b"ctts", b"elst", b"trun", b"avcC", b"hvcC", b"esds",
    ] {
        if let Some(at) = original.windows(4).position(|bytes| bytes == tag) {
            let count_or_version = at + 11;
            if count_or_version < original.len() {
                flips.push(count_or_version);
            }
        }
    }
    flips.sort_unstable();
    flips.dedup();
    let mut bytes = original.clone();
    for at in flips {
        bytes[at] ^= 255;
        check(&bytes, "byte overwritten", at);
        bytes[at] = original[at];
    }
}

#[test]
fn a_cut_fragment_does_not_report_partial_totals_as_the_whole_file() {
    let scratch = std::env::temp_dir().join(format!("herdr-mp4-truncated-{}", std::process::id()));
    fs::create_dir(&scratch).unwrap();
    let scratch = Scratch(scratch);
    let mut bytes = fs::read(fixtures().join("fragmented.mp4")).unwrap();
    // Cut into the last mdat, leaving the index and all run headers readable.
    let mdat = bytes.windows(4).rposition(|word| word == b"mdat").unwrap();
    bytes.truncate(mdat + 5);
    let path = scratch.0.join("fragment.mp4");
    fs::write(&path, bytes).unwrap();
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["parts"][0]["rows"][0]["label"], "Cut short");
    assert_eq!(reply["parts"][1]["title"], "Picture");
    assert!(reply["media"]["frames"].is_null(), "{reply}");
    assert!(reply["media"]["duration_ms"].is_null(), "{reply}");
}

#[test]
fn exhausting_the_fragment_walk_preserves_the_initial_index() {
    let scratch = std::env::temp_dir().join(format!("herdr-mp4-bounded-{}", std::process::id()));
    fs::create_dir(&scratch).unwrap();
    let scratch = Scratch(scratch);
    let mut bytes = fs::read(fixtures().join("fragmented.mp4")).unwrap();
    // A file can name more top-level boxes than the helper has time to visit.
    bytes.extend(b"\0\0\0\x08free".repeat(40_000));
    let path = scratch.0.join("many-boxes.mp4");
    fs::write(&path, bytes).unwrap();
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["media"]["codecs"], "avc1.64000a,mp4a.40.2");
    assert!(reply["media"]["frames"].is_null(), "{reply}");
    assert!(reply["media"]["duration_ms"].is_null(), "{reply}");
    assert_eq!(reply["pages"]["structure"]["parts"][0]["cut"], true);
}
