//! Every format reader, read through `herdr file info --json`.
//!
//! A folder in `fixtures/file-info` belongs to one format. Each file in it
//! sits beside a `.json` file with the info it must give, and each file in its
//! `refused` folder must end in `info_malformed`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};

#[path = "support/macho_fixture.rs"]
mod macho_fixture;

fn herdr(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_herdr"))
        .args(args)
        .output()
        .unwrap()
}

fn info(path: &Path) -> (Option<i32>, Value) {
    let output = herdr(&["file", "info", path.to_str().unwrap(), "--json"]);
    let reply = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{}: {error}: {output:?}", path.display()));
    (output.status.code(), reply)
}

fn refusal(path: &Path) -> String {
    let (status, reply) = info(path);
    assert_eq!(status, Some(1), "{}: {reply}", path.display());
    assert!(reply["error"]["message"].is_string(), "{reply}");
    assert_eq!(reply.as_object().unwrap().len(), 1, "{reply}");
    reply["error"]["code"].as_str().unwrap().to_owned()
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file() && path.extension().is_none_or(|ext| ext != "json"))
        .collect();
    files.sort();
    files
}

fn formats() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    let formats: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert!(!formats.is_empty());
    formats
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("herdr-file-info-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn every_fixture_gives_the_info_beside_it() {
    for format in formats() {
        let fixtures = files(&format);
        assert!(!fixtures.is_empty(), "{}", format.display());
        for fixture in fixtures {
            let mut beside = fixture.clone().into_os_string();
            beside.push(".json");
            let expected: Value =
                serde_json::from_slice(&fs::read(PathBuf::from(beside)).unwrap()).unwrap();
            let (status, reply) = info(&fixture);
            assert_eq!(
                reply,
                expected,
                "{}\n{}",
                fixture.display(),
                serde_json::to_string_pretty(&reply).unwrap()
            );
            assert_eq!(status, Some(0));
        }
    }
}

#[test]
fn every_damaged_fixture_is_malformed() {
    for format in formats() {
        let fixtures = files(&format.join("refused"));
        assert!(!fixtures.is_empty(), "{}", format.display());
        for fixture in fixtures {
            assert_eq!(refusal(&fixture), "info_malformed", "{}", fixture.display());
        }
    }
}

#[test]
fn any_cut_of_a_fixture_ends_in_an_answer() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/file-info/macho/universal-signed");
    let bytes = fs::read(fixture).unwrap();
    let dir = TempDir::new("cuts");
    for len in (8..bytes.len()).step_by(bytes.len() / 24) {
        let path = dir.file("cut", &bytes[..len]);
        assert_eq!(refusal(&path), "info_malformed", "cut at {len}");
    }
}

#[test]
fn a_long_list_is_cut_to_fit_and_keeps_its_total() {
    let dir = TempDir::new("links");
    let path = dir.file("linked", &macho_fixture::with_links(10_000));
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0));
    assert!(serde_json::to_vec(&reply).unwrap().len() <= 1_000_000);
    assert_eq!(reply["parts"][0]["rows"][4]["value"], "10000 libraries");
    let list = &reply["pages"]["links"]["parts"][0];
    assert_eq!(list["total"], 10_000);
    let items = list["items"].as_array().unwrap();
    assert!((5_000..10_000).contains(&items.len()), "{}", items.len());
    assert!(items[0].as_str().unwrap().starts_with("@rpath/00000-"));
}

#[test]
fn readable_text_names_the_rows_and_the_pages() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/macho/unsigned");
    let output = herdr(&["file", "info", fixture.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "\
Mach-O executable

  Format      Mach-O 64-bit
  Type        executable
  CPU         x86_64
  Minimum OS  macOS 11.0
  Links       1 library
  Build ID    DF81FF78-A310-4E09-BD03-CF55689C82CA
  Stripped    no

Signature
  Signed by  not signed

Links
  /usr/lib/libSystem.B.dylib
"
    );
}

#[test]
fn files_no_reader_takes_and_bad_paths_are_refused() {
    let dir = TempDir::new("refusals");
    assert_eq!(
        refusal(&dir.file("notes.txt", b"words")),
        "info_unavailable"
    );
    assert_eq!(refusal(&dir.file("empty", b"")), "info_unavailable");
    // A Java class shares its first four bytes with a universal binary.
    let class = b"\xca\xfe\xba\xbe\x00\x00\x00\x41 a class file";
    assert_eq!(refusal(&dir.file("Main.class", class)), "info_unavailable");
    assert_eq!(refusal(&dir.0.join("absent")), "file_gone");
    assert_eq!(refusal(&dir.0), "file_refused");

    let output = herdr(&["file", "info", dir.0.join("absent").to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn a_bad_command_line_exits_with_a_usage_error() {
    for args in [
        &["file"][..],
        &["file", "info"],
        &["file", "info", "--json"],
        &["file", "info", "a", "b"],
        &["file", "info", "a", "--yaml"],
        &["file", "other", "a"],
    ] {
        let output = herdr(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("herdr file info <path> [--json]"),
            "{args:?}: {output:?}"
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_reader_that_fails_ends_in_its_own_refusal() {
    let dir = TempDir::new("failures");
    let started = std::time::Instant::now();
    for (what, code) in [
        ("panic", "info_crashed"),
        ("flood", "info_too_large"),
        ("sleep", "info_timeout"),
    ] {
        let path = dir.file(what, format!("\0herdr-test:{what}\n").as_bytes());
        assert_eq!(refusal(&path), code);
    }
    let elapsed = started.elapsed().as_secs_f64();
    assert!((5.0..9.0).contains(&elapsed), "{elapsed}");
}

#[test]
fn command_reads_a_file_the_server_would_refuse() {
    let dir = TempDir::new("secret");
    let bytes = macho_fixture::with_links(1);
    fs::create_dir_all(dir.0.join(".ssh")).unwrap();
    let path = dir.file(".ssh/id_rsa", &bytes);
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0));
    assert_eq!(reply["format"], json!("macho"));
}
