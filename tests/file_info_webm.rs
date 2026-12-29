//! Exercise the file-info helper with truncated and damaged media containers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/webm")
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
fn webm_reports_picture_and_sound() {
    let (status, reply) = info(&fixtures().join("picture-and-sound.webm"));
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["title"], "WebM video");
    assert_eq!(reply["media"]["frames"], 12);
    assert_eq!(reply["media"]["sound"], true);
    assert!(reply["parts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|part| part["title"] != "Problems"));
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn damaged_webm_and_matroska_always_answer_or_refuse() {
    let scratch =
        TempFile(std::env::temp_dir().join(format!("herdr-file-info-webm-{}", std::process::id())));
    let check = |bytes: &[u8], fixture: &Path, change: &str| {
        fs::write(&scratch.0, bytes).unwrap();
        let (status, reply) = info(&scratch.0);
        match status {
            Some(0) => assert_eq!(reply["format"], "webm", "{fixture:?} {change}: {reply}"),
            Some(1) => assert!(
                matches!(
                    reply["error"]["code"].as_str(),
                    Some("info_malformed" | "info_unavailable" | "info_too_large")
                ),
                "{fixture:?} {change}: {reply}",
            ),
            _ => panic!("{fixture:?} {change}: {status:?} {reply}"),
        }
    };

    for folder in [fixtures(), fixtures().join("refused")] {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if !matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("webm" | "mkv")
            ) {
                continue;
            }
            let mut bytes = fs::read(&path).unwrap();
            let len = bytes.len();
            let mut places = vec![0, len / 2, len - 1];
            // Length bytes exercise truncation and declared-size handling.
            // A midpoint also reaches block payload in the playable samples.
            for id in [
                0x1a45dfa3u32,
                0x18538067,
                0x1549a966,
                0x1654ae6b,
                0x1254c367,
                0x1f43b675,
                0x1c53bb6b,
            ] {
                if let Some(at) = bytes.windows(4).position(|word| word == id.to_be_bytes()) {
                    places.extend((at + 4 < len).then_some(at + 4));
                }
            }
            places.sort_unstable();
            places.dedup();
            for &cut in &places {
                check(&bytes[..cut], &path, &format!("cut at {cut}"));
            }
            for at in places {
                let original = bytes[at];
                bytes[at] = !original;
                check(&bytes, &path, &format!("changed byte {at}"));
                bytes[at] = original;
            }
        }
    }
}
