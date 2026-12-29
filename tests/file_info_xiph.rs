//! Damaged Ogg and FLAC files still end in an answer from the file helper.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ogg_page_and_packet_damage_ends_in_an_answer() {
    damage("ogg", &[0, 3, 4, 5, 14, 26, 27, 28]);
}

#[test]
fn flac_metadata_and_frame_damage_ends_in_an_answer() {
    damage("flac", &[0, 3, 4, 7, 8, 18, 21, 42]);
}

fn damage(format: &str, header_bytes: &[usize]) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    let scratch =
        Scratch(std::env::temp_dir().join(format!("herdr-xiph-{format}-{}", std::process::id())));
    fs::create_dir(&scratch.0).unwrap();

    let mut exercised = 0;
    for entry in fs::read_dir(fixtures.join(format)).unwrap() {
        let sample = entry.unwrap().path();
        if !sample.is_file() || sample.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let path = scratch.0.join(sample.file_name().unwrap());
        let bytes = fs::read(&sample).unwrap();
        let check = |contents: &[u8], edit: &str| {
            fs::write(&path, contents).unwrap();
            let output = Command::new(env!("CARGO_BIN_EXE_herdr"))
                .args(["file", "info"])
                .arg(&path)
                .arg("--json")
                .output()
                .unwrap();
            let reply: Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|error| panic!("{} {edit}: {error}: {output:?}", sample.display()));
            match output.status.code() {
                Some(0) => assert_eq!(reply["format"], format, "{reply}"),
                Some(1) => assert!(
                    matches!(
                        reply["error"]["code"].as_str(),
                        Some("info_malformed" | "info_unavailable")
                    ),
                    "{} {edit}: {reply}",
                    sample.display()
                ),
                _ => panic!("{} {edit}: {output:?}", sample.display()),
            }
        };

        let mut positions = header_bytes.to_vec();
        positions.extend([bytes.len() / 4, bytes.len() / 2, bytes.len() * 3 / 4]);
        positions.extend(bytes.len().saturating_sub(2)..bytes.len());
        positions.retain(|&at| at < bytes.len());
        positions.sort_unstable();
        positions.dedup();
        let mut changed = bytes.clone();
        for at in positions {
            check(&bytes[..at], &format!("cut at {at}"));
            changed[at] ^= 0xff;
            check(&changed, &format!("byte changed at {at}"));
            changed[at] = bytes[at];
            exercised += 2;
        }
    }
    assert!(exercised >= 120, "{exercised} damaged {format} files");
    println!("{exercised} damaged {format} files");
}
