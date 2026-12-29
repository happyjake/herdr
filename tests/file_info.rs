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
#[path = "support/sqlite_fixture.rs"]
mod sqlite_fixture;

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

/// A page's key is the reader's own word and never text from the file.
fn assert_page_keys(reply: &Value) {
    for key in reply["pages"]
        .as_object()
        .into_iter()
        .flat_map(|pages| pages.keys())
    {
        let word = |ch: char| ch.is_ascii_lowercase() || ch.is_ascii_digit() || "_-".contains(ch);
        assert!(
            (1..=64).contains(&key.len()) && key.chars().all(word),
            "page key {key:?}"
        );
    }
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
            assert_page_keys(&reply);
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
fn every_damaged_fixture_is_refused() {
    for format in formats() {
        let fixtures = files(&format.join("refused"));
        assert!(!fixtures.is_empty(), "{}", format.display());
        for fixture in fixtures {
            // These end before the shared media sniffer can identify the format.
            let code = match fixture.file_name().and_then(|name| name.to_str()) {
                Some("no-head.flac" | "no-head.ogg" | "tag-only.mp3" | "empty.wav") => {
                    "info_unavailable"
                }
                _ => "info_malformed",
            };
            assert_eq!(refusal(&fixture), code, "{}", fixture.display());
        }
    }
}

#[test]
fn any_cut_of_a_fixture_ends_in_an_answer() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/file-info/macho/universal-signed");
    let bytes = fs::read(fixture).unwrap();
    let dir = TempDir::new("cuts");
    let last = bytes.len() - 4..bytes.len();
    for len in (8..bytes.len()).step_by(bytes.len() / 24).chain(last) {
        let path = dir.file("cut", &bytes[..len]);
        assert_eq!(refusal(&path), "info_malformed", "cut at {len}");
    }
}

#[test]
fn a_package_reads_only_whole_and_with_its_own_entry() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    let dir = TempDir::new("packages");
    for (name, others) in [
        ("apk/debug.apk", ["other.ipa", "other.jar"]),
        ("ipa/no-profile.ipa", ["other.apk", "other.jar"]),
        ("jar/answer.jar", ["other.apk", "other.ipa"]),
    ] {
        let bytes = fs::read(root.join(name)).unwrap();
        for other in others {
            let path = dir.file(other, &bytes);
            assert_eq!(refusal(&path), "info_unavailable", "{name} as {other}");
        }
        let cut = format!("cut.{}", name.rsplit('.').next().unwrap());
        let last = bytes.len() - 4..bytes.len();
        for len in (8..bytes.len()).step_by(bytes.len() / 8).chain(last) {
            let path = dir.file(&cut, &bytes[..len]);
            assert_eq!(refusal(&path), "info_malformed", "{name} cut at {len}");
        }
    }
}

/// A Mach-O fixture with words of it replaced, each at its place in the file.
fn patched(name: &str, words: &[(usize, [u8; 4])]) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/macho");
    let mut bytes = fs::read(folder.join(name)).unwrap();
    for (at, word) in words {
        bytes[*at..at + 4].copy_from_slice(word);
    }
    bytes
}

#[test]
fn a_macho_that_contradicts_its_own_lengths_is_malformed() {
    let dir = TempDir::new("lengths");
    let library = "libanswer.dylib";
    let mut unterminated = patched("unsigned", &[]);
    // The one library name, from its first byte to the end of its command.
    unterminated[1336..1368].fill(b'n');
    for (what, bytes) in [
        // 14 load commands; the last one is the signature.
        (
            "a command left over",
            patched(library, &[(16, 13_u32.to_le_bytes())]),
        ),
        (
            "a short signature",
            patched(library, &[(4212, 12_u32.to_be_bytes())]),
        ),
        (
            "a short directory",
            patched(library, &[(4232, 8_u32.to_be_bytes())]),
        ),
        (
            "a long directory",
            patched(library, &[(4232, 169_u32.to_be_bytes())]),
        ),
        (
            "a name in the fixed fields",
            patched("unsigned", &[(1320, 23_u32.to_le_bytes())]),
        ),
        (
            "a name at the end",
            patched("unsigned", &[(1320, 56_u32.to_le_bytes())]),
        ),
        ("a name with no end", unterminated),
    ] {
        assert_eq!(
            refusal(&dir.file("damaged", &bytes)),
            "info_malformed",
            "{what}"
        );
    }
    let whole = dir.file("whole", &patched(library, &[]));
    assert_eq!(info(&whole).0, Some(0));
}

#[test]
fn a_static_library_past_the_end_of_the_file_is_malformed() {
    let dir = TempDir::new("archive");
    let library = |size: u32| {
        let words = [0xcafe_babe, 1, 0x0100_000c, 0, 28, size, 0];
        let mut bytes: Vec<u8> = words.into_iter().flat_map(u32::to_be_bytes).collect();
        bytes.extend_from_slice(b"!<arch>\n");
        bytes
    };
    assert_eq!(info(&dir.file("whole", &library(8))).0, Some(0));
    for size in [4, 9] {
        assert_eq!(
            refusal(&dir.file("damaged", &library(size))),
            "info_malformed",
            "{size}"
        );
    }
}

#[test]
fn a_file_that_takes_too_much_reading_is_too_large() {
    let dir = TempDir::new("reading");
    // Many CPUs may name one place, so a small file can ask for much reading.
    let universal = |slices: u32| {
        const COMMAND: u32 = 2 * 1024 * 1024;
        let start = 8 + slices * 20;
        let mut bytes: Vec<u8> = [0xcafe_babe, slices]
            .into_iter()
            .chain((0..slices).flat_map(|_| [0x0100_000c, 0, start, 32 + COMMAND, 0]))
            .flat_map(u32::to_be_bytes)
            .collect();
        let header = [0xfeed_facf, 0x0100_000c, 0, 2, 1, COMMAND, 0, 0];
        for word in header.into_iter().chain([0x7f, COMMAND]) {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.resize((start + 32 + COMMAND) as usize, 0);
        bytes
    };
    assert_eq!(info(&dir.file("within", &universal(30))).0, Some(0));
    assert_eq!(
        refusal(&dir.file("beyond", &universal(40))),
        "info_too_large"
    );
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
fn a_large_property_list_is_cut_and_says_so() {
    let dir = TempDir::new("trees");
    let words = "words that repeat until the tree is full";
    let mut xml = "<plist><array>".to_owned();
    for _ in 0..50_000 {
        xml.push_str(&format!("<string>{words}</string>"));
    }
    xml.push_str("</array></plist>");
    // An array of 50,000 references, all to the one string after it.
    let mut binary = b"bplist00\xaf\x12".to_vec();
    binary.extend(50_000_u32.to_be_bytes());
    binary.extend(vec![1; 50_000]);
    let string_at = binary.len() as u32;
    binary.extend([0x5f, 0x10, words.len() as u8]);
    binary.extend(words.as_bytes());
    let table_at = binary.len() as u64;
    binary.extend(8_u32.to_be_bytes());
    binary.extend(string_at.to_be_bytes());
    binary.extend([0, 0, 0, 0, 0, 0, 4, 1]);
    for number in [2, 0, table_at] {
        binary.extend(number.to_be_bytes());
    }
    for (name, bytes) in [("xml", xml.as_bytes()), ("binary", &binary)] {
        let (status, reply) = info(&dir.file(name, bytes));
        assert_eq!(status, Some(0), "{name}: {reply}");
        let len = serde_json::to_vec(&reply).unwrap().len();
        assert!((990_000..=1_000_000).contains(&len), "{name}: {len}");
        let part = &reply["parts"][0];
        assert_eq!(part["cut"], true, "{name}");
        assert_eq!(part["value"][20_000], words, "{name}");
    }
}

#[test]
fn a_property_list_is_read_up_to_64_mib_and_not_beyond() {
    use std::io::{Seek as _, SeekFrom, Write as _};

    let dir = TempDir::new("ceiling");
    // One data object that fills the file. Its bytes are never written.
    let plist = |name: &str, size: u64| {
        let start = 8 + 2 + 8;
        let end = 1 + 32;
        let len = size - start - end;
        let path = dir.file(name, b"bplist00\x4f\x13");
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&len.to_be_bytes()).unwrap();
        file.seek(SeekFrom::Start(size - end)).unwrap();
        file.write_all(&[8, 0, 0, 0, 0, 0, 0, 1, 1]).unwrap();
        for number in [1, 0, size - end] {
            file.write_all(&number.to_be_bytes()).unwrap();
        }
        (path, len)
    };
    const MOST: u64 = 64 * 1024 * 1024;
    let (path, len) = plist("within", MOST);
    assert_eq!(fs::metadata(&path).unwrap().len(), MOST);
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["parts"][0]["value"], format!("<data, {len} bytes>"));
    assert_eq!(refusal(&plist("beyond", MOST + 1).0), "info_too_large");
}

#[test]
fn a_number_is_printed_with_every_digit() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/plist");
    for name in ["values", "values-xml"] {
        let path = folder.join(name);
        let output = herdr(&["file", "info", path.to_str().unwrap(), "--json"]);
        // The text itself: a parser may round a wrong digit and the right one alike.
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("\"precise\":249.99998474121094,"), "{text}");
    }
}

#[test]
fn a_long_table_gives_its_first_rows_and_its_total() {
    let dir = TempDir::new("table");
    for page_size in [512, 4096, 65536] {
        let path = dir.file("numbers", &sqlite_fixture::with_rows(page_size, 10_000));
        let (status, reply) = info(&path);
        assert_eq!(status, Some(0), "{page_size}: {reply}");
        let row = &reply["parts"][1]["rows"][0];
        let expected = json!({"label":"numbers","value":"10000 rows","to":"table-1"});
        assert_eq!(*row, expected, "{page_size}");
        let table = &reply["pages"]["table-1"]["parts"][2];
        assert_eq!(table["total"], 10_000);
        let rows = table["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 50);
        for (id, row) in (1..).zip(rows) {
            assert_eq!(*row, json!([id, id / 2]));
        }
    }
}

#[test]
fn a_long_row_whose_pages_turn_back_is_malformed() {
    let notes =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/sqlite/notes.db");
    let sound = fs::read(notes).unwrap();
    // Page 12 names page 13 as the one after it, where the row ends.
    let next = 11 * 512..11 * 512 + 4;
    assert_eq!(sound[next.clone()], 13u32.to_be_bytes());
    let dir = TempDir::new("turns-back");
    for page in [12u32, 11] {
        let mut bytes = sound.clone();
        bytes[next.clone()].copy_from_slice(&page.to_be_bytes());
        let path = dir.file("notes", &bytes);
        let (_, reply) = info(&path);
        assert_eq!(
            reply["error"]["code"], "info_malformed",
            "to page {page}: {}",
            reply["pages"]["table-1"]["parts"][2]["rows"][1]
        );
    }
}

#[cfg(unix)]
#[test]
fn a_database_locked_by_a_writer_is_read() {
    use std::os::fd::AsRawFd as _;

    let dir = TempDir::new("locked");
    let path = dir.file("numbers", &sqlite_fixture::with_rows(4096, 10));
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    // The bytes SQLite locks, all of them, as a writer that commits does.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = 0x4000_0000;
    lock.l_len = 512;
    let locked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
    assert_eq!(locked, 0);
    let (status, reply) = info(&path);
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["parts"][1]["rows"][0]["value"], "10 rows");
}

#[test]
fn a_text_that_grows_or_nests_without_end_is_too_large() {
    let dir = TempDir::new("bombs");
    // Nine aliases of nine aliases, ten levels deep: ten characters each.
    let mut bomb = "a0: &a0 [lol, lol, lol, lol, lol, lol, lol, lol, lol]\n".to_owned();
    for level in 1..10 {
        let below = format!("*a{}", level - 1);
        let aliases = vec![below; 9].join(", ");
        bomb.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
    }
    let mut chain = "a0: &a0 [end]\n".to_owned();
    for level in 1..200 {
        chain.push_str(&format!("a{level}: &a{level} [*a{}]\n", level - 1));
    }
    let nested = |open: &str, close: &str, depth| open.repeat(depth) + &close.repeat(depth);
    let block: String = (0..300)
        .map(|depth| " ".repeat(depth) + "a:\n")
        .collect::<String>();
    let started = std::time::Instant::now();
    for (name, text) in [
        ("bomb.yaml", bomb),
        ("chain.yaml", chain),
        ("itself.yaml", "a: &a [1, *a]\n".to_owned()),
        ("flow.yaml", nested("[", "]", 65)),
        ("deeper.yaml", nested("[", "]", 2000)),
        ("longer.yaml", nested("[\n", "]\n", 100_000)),
        ("block.yaml", block),
        ("array.toml", format!("a = {}", nested("[", "]", 64))),
        ("deeper.toml", format!("a = {}", nested("[", "]", 5000))),
        ("table.toml", format!("[{}a]\n", "a.".repeat(5000))),
        ("elements.xml", nested("<a>", "</a>", 65)),
        ("deeper.xml", nested("<a>", "</a>", 100_000)),
        ("lists.xml", nested("<a><a/>", "</a>", 40)),
    ] {
        assert_eq!(
            refusal(&dir.file(name, text.as_bytes())),
            "info_too_large",
            "{name}"
        );
    }
    let elapsed = started.elapsed().as_secs_f64();
    assert!(elapsed < 30.0, "{elapsed}");

    // The deepest that is shown.
    for (name, text) in [
        ("flow.yaml", nested("[", "]", 64)),
        ("array.toml", format!("a = {}", nested("[", "]", 63))),
        ("elements.xml", nested("<a>", "</a>", 64)),
    ] {
        let (status, reply) = info(&dir.file(name, text.as_bytes()));
        assert_eq!(status, Some(0), "{name}: {reply}");
        assert_eq!(reply["parts"][0].get("cut"), None, "{name}");
    }
}

#[test]
fn a_text_has_a_tree_up_to_a_size_and_a_long_tree_is_cut() {
    const BOUND: usize = 1024 * 1024;
    let dir = TempDir::new("trees");
    let files = [
        ("list.yaml", "- \n".repeat(340_000)),
        ("list.toml", format!("a = [{}]", "1e9,".repeat(250_000))),
        ("list.xml", format!("<a>{}</a>", "<b/>".repeat(250_000))),
    ];
    for (name, text) in files {
        assert!(
            (900_000..=BOUND).contains(&text.len()),
            "{name}: {}",
            text.len()
        );
        let path = dir.file(name, text.as_bytes());
        let output = herdr(&["file", "info", path.to_str().unwrap(), "--json"]);
        assert!(output.status.success(), "{name}: {output:?}");
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        let part = &reply["parts"][0];
        assert_eq!(part["type"], "tree");
        assert_eq!(part["cut"], true, "{name}");
        let len = output.stdout.len();
        assert!((900_000..=1_000_000).contains(&len), "{name}: {len}");

        let padded = text.clone() + &"\n".repeat(BOUND - text.len());
        assert_eq!(
            info(&dir.file(name, padded.as_bytes())).0,
            Some(0),
            "{name}"
        );
        let over = padded + "\n";
        assert_eq!(
            refusal(&dir.file(name, over.as_bytes())),
            "info_unavailable",
            "{name}"
        );
    }
}

/// Anchored lists inside each other hold their items once for each of them.
#[test]
fn anchors_inside_each_other_are_too_large() {
    let dir = TempDir::new("anchors");
    let nested = |levels: usize, items: usize| {
        let open: String = (0..levels).map(|level| format!("&a{level} [")).collect();
        open + &"{a},".repeat(items) + &"]".repeat(levels) + "\n"
    };
    let bomb = dir.file("nested.yaml", nested(62, 88_000).as_bytes());
    assert_eq!(refusal(&bomb), "info_too_large");
    // One anchor around everything is as good as none.
    let (status, reply) = info(&dir.file("one.yaml", nested(1, 80_000).as_bytes()));
    assert_eq!(status, Some(0), "{reply}");
    let items = reply["parts"][0]["value"].as_array().unwrap();
    assert_eq!(items.len(), 80_000);
}

#[test]
fn an_alias_ends_with_its_document() {
    let dir = TempDir::new("documents");
    let across = dir.file("across.yaml", b"a: &x 1\n---\nb: *x\n");
    assert_eq!(refusal(&across), "info_malformed");
    let each = dir.file("each.yaml", b"a: &x 1\nb: *x\n---\nb: &x 2\nc: *x\n");
    assert_eq!(
        info(&each).1["parts"][0]["value"],
        json!([{"a":1,"b":1},{"b":2,"c":2}])
    );
}

/// What other tools read, though the rules of indentation speak against it.
#[test]
fn a_bracket_or_a_quoted_text_may_go_on_at_its_keys_column() {
    let dir = TempDir::new("layouts");
    for (text, value) in [
        (
            "on:\n  push:\n    paths: [\n      'a',\n      'b'\n    ]\n",
            json!({"on":{"push":{"paths":["a","b"]}}}),
        ),
        (
            "on:\n  paths: [\n    a,\n    b,\n  ]\n  c: 1\n",
            json!({"on":{"paths":["a","b"],"c":1}}),
        ),
        ("a: [\n  \"b\"\n]\nc: 1\n", json!({"a":["b"],"c":1})),
        ("a: {\n  b: 'c'\n}\n", json!({"a":{"b":"c"}})),
        (
            "- a: \"one\ntwo\"\n  b: 1\n",
            json!([{"a":"one two","b":1}]),
        ),
    ] {
        let (status, reply) = info(&dir.file("layout.yml", text.as_bytes()));
        assert_eq!(status, Some(0), "{text}: {reply}");
        assert_eq!(reply["parts"][0]["value"], value, "{text}");
    }
}

#[test]
fn a_tag_that_is_not_yamls_own_is_a_key() {
    let dir = TempDir::new("tags");
    for (text, value) in [
        (
            "!!python/object/apply:os.system [\"id\"]",
            json!({"!!python/object/apply:os.system":["id"]}),
        ),
        (
            "!!python/name:os.system",
            json!({"!!python/name:os.system":""}),
        ),
        ("!!integer 1", json!({"!!integer":"1"})),
        (
            "!<tag:example.com,2000:a> 1",
            json!({"tag:example.com,2000:a":"1"}),
        ),
        ("!Ref a", json!({"!Ref":"a"})),
        ("!<tag:yaml.org,2002:str> 12", json!("12")),
        ("!<tag:yaml.org,2002:int> 12", json!(12)),
        ("!!str 12", json!("12")),
        ("! 12", json!("12")),
        ("!!set {a, b}", json!({"a":null,"b":null})),
        ("!!timestamp 2026-01-02", json!("2026-01-02")),
    ] {
        let (_, reply) = info(&dir.file("tag.yaml", format!("a: {text}\n").as_bytes()));
        assert_eq!(reply["parts"][0]["value"]["a"], value, "{text}: {reply}");
    }
}

#[test]
fn an_xml_file_in_another_encoding_has_no_tree() {
    let dir = TempDir::new("encodings");
    let file = |encoding: &str| {
        let text = format!("<?xml version=\"1.0\" encoding=\"{encoding}\"?>\n<a>é</a>\n");
        dir.file("a.xml", text.as_bytes())
    };
    let (_, reply) = info(&file("utf-8"));
    assert_eq!(reply["parts"][0]["value"], json!({"a":"é"}));
    for encoding in ["ISO-8859-1", "windows-1252"] {
        assert_eq!(refusal(&file(encoding)), "info_unavailable", "{encoding}");
    }
}

#[test]
fn an_attribute_keeps_only_the_documents_own_entities_as_written() {
    let dir = TempDir::new("entities");
    let of = |rest: &str| {
        let text = format!("<!DOCTYPE a [<!ENTITY who \"it's > you\">]>\n<a {rest}</a>\n");
        dir.file("a.xml", text.as_bytes())
    };
    let written = "1 &lt; 2 &who; &#65;&amp;lt;";
    let shown = "1 < 2 &who; A&lt;";
    let (_, reply) = info(&of(&format!("t=\"{written}\">{written}")));
    assert_eq!(
        reply["parts"][0]["value"],
        json!({"a":{"@t":shown,"#text":shown}}),
        "{reply}"
    );
    // A character there is none of is an error in both.
    assert_eq!(refusal(&of("t=\"&who; &#0;\">")), "info_malformed");
    assert_eq!(refusal(&of(">&who; &#0;")), "info_malformed");
}

#[test]
fn a_text_is_judged_past_its_first_8192_bytes() {
    const HEAD: usize = 8192;
    let dir = TempDir::new("heads");
    for (name, before, after) in [
        ("long.yaml", "a: \"", "\"\n"),
        ("long.toml", "a = \"", "\"\n"),
        ("long.xml", "<a>", "</a>\n"),
    ] {
        // A character of three bytes, with one or two of them in the head.
        for inside in [1, 2] {
            let value = "x".repeat(HEAD - inside - before.len()) + "€ and more";
            let text = format!("{before}{value}{after}");
            assert!(!text.is_char_boundary(HEAD));
            let (status, reply) = info(&dir.file(name, text.as_bytes()));
            assert_eq!(status, Some(0), "{name} {inside}: {reply}");
            assert_eq!(reply["parts"][0]["value"]["a"], value, "{name} {inside}");
        }
        // Past the head the reader is the only one to see that it is no text.
        for stray in [&b"\0"[..], b"\xff"] {
            let mut bytes = format!("{before}{}", "x".repeat(HEAD)).into_bytes();
            bytes.extend(stray);
            bytes.extend(after.as_bytes());
            assert_eq!(
                refusal(&dir.file(name, &bytes)),
                "info_malformed",
                "{name} {stray:?}"
            );
        }
    }
}

#[test]
fn a_text_has_a_tree_only_under_its_own_ending_and_root() {
    let dir = TempDir::new("endings");
    let tree = |name: &str, text: &[u8]| info(&dir.file(name, text)).1["format"].clone();
    assert_eq!(tree("a.YML", b"a: 1"), "yaml");
    assert_eq!(tree("a.xml", b"\xef\xbb\xbf<a/>"), "xml");
    for (name, text) in [
        ("a.txt", &b"a: 1"[..]),
        ("yaml", b"a: 1"),
        ("empty.yaml", b"\n"),
        ("binary.yaml", b"a: \0"),
        ("latin.xml", b"<a>\xe9</a>"),
        (
            "drawing.xml",
            b"<?xml version='1.0'?><!-- a --><svg><a/></svg>",
        ),
    ] {
        assert_eq!(refusal(&dir.file(name, text)), "info_unavailable", "{name}");
    }
    for start in [
        "<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"a.dtd\">",
        "<!DOCTYPE a [<!-- don't > ]> --><!ENTITY b \"]>\">]>",
        "\u{feff}<!-- <a> --><?a <b> ?>\n",
    ] {
        let svg = format!("{start}<svg/>");
        let path = dir.file("drawing.xml", svg.as_bytes());
        assert_eq!(refusal(&path), "info_unavailable", "{start}");
        let other = svg.replace("svg", "svgs");
        assert_eq!(tree("drawing.xml", other.as_bytes()), "xml", "{start}");
    }
    // Its root lies past the first look, and it reads as any other XML.
    let late = format!("<!-- {} --><svg><a/></svg>", "x".repeat(8192));
    assert_eq!(tree("late.xml", late.as_bytes()), "xml");
    // A property list is another format's, or none's.
    let list = b"<?xml version='1.0'?><plist><dict/></plist>";
    assert_ne!(tree("list.xml", list), "xml");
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
    for (what, code) in [
        ("panic", "info_crashed"),
        ("flood", "info_too_large"),
        ("large", "info_too_large"),
        ("sleep", "info_timeout"),
    ] {
        let path = dir.file(what, format!("\0herdr-test:{what}\n").as_bytes());
        let started = std::time::Instant::now();
        assert_eq!(refusal(&path), code);
        let elapsed = started.elapsed().as_secs_f64();
        // The sleeping reader never returns, and a helper that ends itself
        // reads as a crash. So this timeout is the five-second limit at work;
        // the upper bound only catches a hang, however busy the machine is.
        if what == "sleep" {
            assert!(elapsed >= 5.0, "{elapsed}");
        }
        assert!(elapsed < 60.0, "{what}: {elapsed}");
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_picture_that_breaks_the_rules_is_left_out() {
    let dir = TempDir::new("pictures");
    let (status, reply) = info(&dir.file("pictures", b"\0herdr-test:pictures\n"));
    assert_eq!(status, Some(0), "{reply}");
    assert_eq!(reply["parts"][0]["rows"][0]["value"], "kept");
    let pictures = |parts: &Value| {
        let parts = parts.as_array().unwrap().iter();
        parts
            .filter(|part| part["type"] == "picture")
            .map(|part| part["alt"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(pictures(&reply["parts"]), ["good", "largest"]);
    assert_eq!(pictures(&reply["pages"]["more"]["parts"]), ["good"]);
}

#[cfg(debug_assertions)]
#[test]
fn one_read_past_the_limit_is_too_large() {
    let dir = TempDir::new("one-read");
    let path = dir.file("long.herdr-test-text", b"words\n");
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_len(20 * 1024 * 1024).unwrap();
    assert_eq!(refusal(&path), "info_too_large");
}

#[cfg(debug_assertions)]
#[test]
fn a_helper_that_speaks_another_protocol_is_unavailable() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/macho/unsigned");
    assert_eq!(info(&path).0, Some(0));
    let output = Command::new(env!("CARGO_BIN_EXE_herdr"))
        .args(["file", "info", path.to_str().unwrap(), "--json"])
        .env("HERDR_TEST_FILE_HELPER_PROTOCOL", "0")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["error"]["code"], "helper_unavailable");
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

#[test]
fn cli_tree_json_keeps_nested_file_order_and_number_spelling() {
    let dir = TempDir::new("ordered-tree");
    let input = r#"
zed.second = 1.50
zed.first = -0
alpha = { zebra = 1e+07, anteater = 9_007_199_254_740_993 }
[later.zed.earlier]
z = 1
[other]
a = 2
[later]
first = 3
[later.zed]
after = 4
[[records]]
z = 1
a = 2
[records.details]
z = 3
a = 4
[[records]]
b = 5
a = 6
"#;
    let path = dir.file("ordered.toml", input.as_bytes());
    let output = herdr(&["file", "info", path.to_str().unwrap(), "--json"]);
    assert!(output.status.success(), "{output:?}");
    let reply = String::from_utf8(output.stdout).unwrap();
    let tree = r#"{"zed":{"second":1.50,"first":-0},"alpha":{"zebra":1e+07,"anteater":"9007199254740993"},"later":{"zed":{"earlier":{"z":1},"after":4},"first":3},"other":{"a":2},"records":[{"z":1,"a":2,"details":{"z":3,"a":4}},{"b":5,"a":6}]}"#;
    assert!(reply.contains(&format!(r#""value":{tree}"#)), "{reply}");
    assert!(serde_json::from_str::<Value>(&reply).is_ok(), "{reply}");
}
