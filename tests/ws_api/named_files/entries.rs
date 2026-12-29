use super::preview_kinds::fixtures;
use super::*;

#[path = "names_only.rs"]
mod names_only;

#[path = "entries/disk_images.rs"]
mod disk_images;

#[path = "entries/opened.rs"]
mod opened;

/// A file's bytes, or `None` for a folder the archive lists itself.
type Content<'a> = (&'a str, Option<&'a [u8]>);

fn deflate(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// A zip whose entries can be read back, each last changed on 1980-01-01.
pub(super) fn zip(contents: &[Content<'_>]) -> Vec<u8> {
    let (mut bytes, mut index) = (Vec::new(), Vec::new());
    for (name, content) in contents {
        let packed = content.map(deflate).unwrap_or_default();
        let content = content.unwrap_or_default();
        let mut crc = flate2::Crc::new();
        crc.update(content);
        let mut shared = vec![20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0];
        shared.extend(crc.sum().to_le_bytes());
        shared.extend((packed.len() as u32).to_le_bytes());
        shared.extend((content.len() as u32).to_le_bytes());
        shared.extend((name.len() as u16).to_le_bytes());
        shared.extend([0, 0]);
        index.extend(b"PK\x01\x02\x14\x03");
        index.extend(&shared);
        index.extend([0; 10]);
        index.extend((bytes.len() as u32).to_le_bytes());
        index.extend(name.as_bytes());
        bytes.extend(b"PK\x03\x04");
        bytes.extend(&shared);
        bytes.extend(name.as_bytes());
        bytes.extend(packed);
    }
    let start = bytes.len() as u32;
    let count = (contents.len() as u16).to_le_bytes();
    bytes.extend(&index);
    bytes.extend(b"PK\x05\x06\0\0\0\0");
    bytes.extend([count, count].concat());
    bytes.extend((index.len() as u32).to_le_bytes());
    bytes.extend(start.to_le_bytes());
    bytes.extend([0, 0]);
    bytes
}

fn tar(contents: &[Content<'_>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (name, content) in contents {
        let kind = if content.is_some() { b'0' } else { b'5' };
        fixtures::tar_entry(
            &mut bytes,
            name.as_bytes(),
            kind,
            content.unwrap_or_default(),
        );
    }
    bytes.extend([0; 1024]);
    bytes
}

fn named(names: &[String]) -> Vec<Content<'_>> {
    names
        .iter()
        .map(|name| (name.as_str(), Some(&b"abc"[..])))
        .collect()
}

/// One archive a pane named, at the version it had then.
struct Archive<'a> {
    fixture: &'a NamedFileServer,
    pane: String,
    id: String,
    version: Value,
}

impl<'a> Archive<'a> {
    /// Plant the archive and name it in a pane of its own.
    fn new(fixture: &'a NamedFileServer, name: &str, bytes: &[u8]) -> Self {
        fs::write(fixture.home.join(name), bytes).unwrap();
        Self::all(fixture, &[name]).pop().unwrap()
    }

    fn all(fixture: &'a NamedFileServer, names: &[&str]) -> Vec<Self> {
        let pane = fixture.pane();
        let marks = listed(fixture, &pane, names);
        names
            .iter()
            .map(|name| {
                let id = marks[*name].clone();
                let stat = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
                Self {
                    fixture,
                    pane: pane.clone(),
                    id,
                    version: stat["result"]["version"].clone(),
                }
            })
            .collect()
    }

    fn params(&self, more: Value) -> Value {
        let mut params = json!({"pane_id":self.pane,"file_id":self.id,"version":self.version});
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        params
    }

    fn ask(&self, more: Value) -> Value {
        let mut reader =
            JsonLineReader::connect(&self.fixture.server.as_ref().unwrap().socket_path);
        reader.send_line(&request("pane.file.entries", self.params(more)));
        reader.read_json_line(Duration::from_secs(12))
    }

    fn list(&self, more: Value) -> Value {
        let reply = self.ask(more);
        assert_eq!(reply["result"]["type"], "pane_file_entries", "{reply}");
        reply["result"].clone()
    }

    fn refusal(&self, more: Value) -> String {
        let reply = self.ask(more);
        reply["error"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
            .to_owned()
    }

    /// The listing of the folder at `path`, walked to by name from the top.
    fn folder(&self, path: &str) -> Value {
        path.split('/').fold(self.list(json!({})), |listing, name| {
            self.list(json!({"dir":entry(&listing, name)["id"]}))
        })
    }
}

fn entry<'a>(listing: &'a Value, name: &str) -> &'a Value {
    listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("{name}: {listing}"))
}

fn names(listing: &Value) -> Vec<&str> {
    let entries = listing["entries"].as_array().unwrap();
    entries
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect()
}

/// The listing with every id checked for its form and taken out.
fn without_ids(mut listing: Value) -> Value {
    for entry in listing["entries"].as_array_mut().unwrap() {
        let id = entry.as_object_mut().unwrap().remove("id");
        let id = id.unwrap_or_else(|| panic!("no id: {entry}"));
        let id = id.as_str().unwrap();
        assert!(id.starts_with("fe_") && id.len() <= 64, "{id}");
        assert!(id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)));
    }
    listing
}

fn events(fixture: &NamedFileServer) -> Vec<Value> {
    trace(fixture, "entries")
}

fn trace(fixture: &NamedFileServer, kind: &str) -> Vec<Value> {
    let path = server_log_path(&fixture.server.as_ref().unwrap().config_home)
        .with_file_name("named-files.log");
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == kind)
        .collect()
}

#[test]
fn named_file_open_offers_an_archives_listing_only_when_asked() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let contents: &[Content<'_>] = &[("docs/a.txt", Some(b"abc"))];
    let (zip, tar) = (zip(contents), tar(contents));
    let damaged = &zip[..zip.len() - 1];
    let gzip = fixtures::gzip(&tar);
    let cases: &[(&str, &[u8], &str, &str)] = &[
        ("bundle.zip", &zip, "archive", "application/zip"),
        ("bundle.tar", &tar, "archive", "application/x-tar"),
        ("bundle.tgz", &gzip, "archive", "application/gzip"),
        ("app.apk", &zip, "archive", "application/zip"),
        ("app.JAR", &zip, "archive", "application/zip"),
        ("app.ipa", &zip, "archive", "application/zip"),
        ("letter.docx", &zip, "other", "application/octet-stream"),
        ("book.epub", &zip, "other", "application/octet-stream"),
        ("torn.zip", damaged, "other", "application/octet-stream"),
        ("torn.apk", damaged, "other", "application/octet-stream"),
        ("words.apk", b"words\n", "text", "text/plain"),
        ("notes.txt", b"words\n", "text", "text/plain"),
    ];
    for (name, bytes, ..) in cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(
        &fixture,
        &pane,
        &cases.iter().map(|case| case.0).collect::<Vec<_>>(),
    );
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut open = |name: &str, preview: u32, accept: Value| {
        let mut params = json!({"pane_id":pane,"file_id":marks[name],"preview":preview});
        if !accept.is_null() {
            params["accept"] = accept;
        }
        raw_reply(&mut ws, "pane.file.open", params)
    };
    for (name, _, kind, media_type) in cases {
        let plain = open(name, 2, Value::Null);
        for accept in [json!([]), json!(["info", "later"])] {
            assert_eq!(open(name, 2, accept), plain, "{name}");
        }
        let level_one = open(name, 1, Value::Null);
        assert_eq!(open(name, 1, json!(["entries"])), level_one, "{name}");

        let asked = open(name, 2, json!(["later", "entries"]));
        if *kind != "archive" {
            assert_eq!(asked, plain, "{name}");
            continue;
        }
        let plain: Value = serde_json::from_str(&plain).unwrap();
        let asked: Value = serde_json::from_str(&asked).unwrap();
        let mut file = result(&plain)["file"].clone();
        file["kind"] = "archive".into();
        file["media_type"] = (*media_type).into();
        assert_eq!(
            asked["result"],
            json!({"type":"pane_file","file":file,"listing":"open"}),
            "{name}"
        );
        // The packages are the only ones whose kind is new.
        let package = !name.starts_with("bundle");
        assert_eq!(plain["result"]["file"]["kind"] == "other", package);
        assert_eq!(plain["result"].get("archive").is_none(), package);
    }
}

/// A tar starts with its first member's name, which may read like the start of
/// another format.
#[test]
fn named_file_open_names_no_format_after_an_archives_first_member() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let example = |path: &str| {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
        fs::read(examples.join(path)).unwrap()
    };
    let cases = [
        ("list.tar", tar(&[("bplist00.txt", Some(b"abc"))]), None),
        ("data.tar", tar(&[("SQLite format 3", Some(b"abc"))]), None),
        ("Info.plist", example("plist/Info.plist"), Some("plist")),
        ("notes.db", example("sqlite/notes.db"), Some("sqlite")),
    ];
    for (name, bytes, _) in &cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed(&fixture, &pane, &cases.each_ref().map(|case| case.0));
    for (name, _, format) in &cases {
        let open = |accept: Value| {
            let reply = fixture.request(
                "pane.file.open",
                json!({"pane_id":pane,"file_id":marks[*name],"preview":2,"accept":accept}),
            );
            assert_eq!(
                reply["result"]["file"]["format"].as_str(),
                *format,
                "{reply}"
            );
            reply["result"].clone()
        };
        let both = open(json!(["info", "entries"]));
        let (kind, listing) = match format {
            None => ("archive", Some("open")),
            Some(_) => ("other", None),
        };
        assert_eq!(both["file"]["kind"], kind, "{both}");
        assert_eq!(both["listing"].as_str(), listing, "{both}");
        assert_eq!(open(json!(["info"]))["file"]["kind"], kind);
    }
}

#[test]
fn named_file_entries_list_a_folder_of_every_container() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let long = b"a line that packs well\n".repeat(20);
    let contents: &[Content<'_>] = &[
        ("zebra.txt", Some(b"abc")),
        ("docs/", None),
        ("docs/guide/deep/b.md", Some(b"abc")),
        ("docs/guide/deep/a.md", Some(&long)),
        ("docs/guide/deep/B.md", Some(b"")),
        ("docs/guide/deep/next/x/one.md", Some(b"abc")),
        ("docs/guide/deep/next/two.md", Some(b"abc")),
        ("docs/guide/deep/.d/one.md", Some(b"abc")),
        ("docs/last.md", Some(b"abc")),
        ("Made/of/paths.md", Some(b"abc")),
        ("empty/", None),
    ];
    let tar = tar(contents);
    let packed = deflate(&long).len();
    for (name, bytes) in [
        ("bundle.zip", zip(contents)),
        ("bundle.tar.gz", fixtures::gzip(&tar)),
        ("bundle.tar", tar),
    ] {
        let container = name.strip_prefix("bundle.").unwrap();
        let archive = Archive::new(&fixture, name, &bytes);
        let file = |name: &str, size: usize, packed: usize| {
            if container == "zip" {
                json!({"name":name,"size":size,"packed":packed,"modified_ms":315_532_800_000_i64})
            } else {
                json!({"name":name,"size":size,"modified_ms":1_700_000_000_000_i64})
            }
        };
        let reply = |entries: Value| {
            let mut reply = json!({
                "type":"pane_file_entries","container":container,"entries":entries,"more":false
            });
            if container == "zip" {
                reply["total"] = contents.len().into();
            }
            reply
        };
        assert_eq!(
            without_ids(archive.list(json!({}))),
            reply(json!([
                {"name":"Made","dir":true,"count":1},
                {"name":"docs","dir":true,"count":2},
                {"name":"empty","dir":true,"count":0},
                file("zebra.txt", 3, deflate(b"abc").len()),
            ])),
            "{name}"
        );
        assert_eq!(
            without_ids(archive.folder("docs/guide/deep")),
            reply(json!([
                {"name":".d","dir":true,"count":1},
                {"name":"next","dir":true,"count":2},
                file("B.md", 0, deflate(b"").len()),
                file("a.md", long.len(), packed),
                file("b.md", 3, deflate(b"abc").len()),
            ])),
            "{name}"
        );
        assert_eq!(names(&archive.folder("Made/of")), ["paths.md"], "{name}");
        assert_eq!(archive.folder("empty")["entries"], json!([]), "{name}");
    }

    // A package lists as the zip it is.
    let package = Archive::new(&fixture, "app.apk", &zip(contents));
    assert_eq!(package.list(json!({}))["container"], "zip");
}

#[test]
fn named_file_entries_say_when_a_folder_holds_more_than_was_sent() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let mut paths: Vec<_> = (0..501).map(|n| format!("many/{n:03}")).collect();
    paths.extend((0..500).map(|n| format!("full/{n:03}")));
    paths.extend((0..400).map(|n| format!("wide/{n:03}{}", "w".repeat(997))));
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&named(&paths)));

    let full = archive.folder("full");
    assert_eq!(names(&full).len(), 500);
    assert_eq!(full["more"], false);
    let many = archive.folder("many");
    assert_eq!(names(&many), &names(&full)[..]);
    assert_eq!(many["more"], true);

    let top = archive.list(json!({}));
    assert_eq!(entry(&top, "wide")["count"], 400);
    let mut client = Client::new(&fixture);
    let wide = client.both(
        "pane.file.entries",
        archive.params(json!({"dir":entry(&top, "wide")["id"]})),
    );
    let sent = names(&wide["result"]).len();
    assert!((300..400).contains(&sent), "{sent}");
    assert_eq!(wide["result"]["more"], true);

    let found = archive.list(json!({"query":"0"}));
    assert_eq!(found["more"], true);
    let few = archive.list(json!({"query":"499"}));
    assert_eq!(
        (names(&few), &few["more"]),
        (vec!["499", "499"], &json!(false))
    );
}

#[test]
fn named_file_entries_search_the_whole_archive_by_an_entrys_own_name() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let contents: &[Content<'_>] = &[
        ("lib/arm64/libEngine.so", Some(b"abc")),
        ("lib/x86/libengine.so", Some(b"abc")),
        ("engine/readme.txt", Some(b"abc")),
        ("src/engine/main.c", Some(b"abc")),
        ("ENGINE.txt", Some(b"abc")),
    ];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let found = |params: Value| {
        let reply = archive.list(params);
        assert!(reply.get("total").is_none(), "{reply}");
        assert_eq!(reply["more"], false);
        let entries = reply["entries"].as_array().unwrap();
        entries
            .iter()
            .map(|entry| {
                assert!(entry["id"].is_string());
                let slash = if entry["dir"] == true { "/" } else { "" };
                let (path, name) = (entry["path"].as_str(), entry["name"].as_str());
                format!("{} : {}{slash}", path.unwrap(), name.unwrap())
            })
            .collect::<Vec<_>>()
    };
    let any_case = [
        " : engine/",
        "src : engine/",
        " : ENGINE.txt",
        "lib/arm64 : libEngine.so",
        "lib/x86 : libengine.so",
    ];
    assert_eq!(found(json!({"query":"engine"})), any_case);
    assert_eq!(
        found(json!({"query":"Engine"})),
        ["lib/arm64 : libEngine.so"]
    );
    assert_eq!(found(json!({"query":"arm64/lib"})), [""; 0]);
    assert_eq!(found(json!({"query":"x".repeat(200_000)})), [""; 0]);

    let top = archive.list(json!({}));
    assert_eq!(archive.list(json!({"query":""})), top);
    assert!(top["entries"][0].get("path").is_none());
    let lib = &entry(&top, "lib")["id"];
    assert_eq!(found(json!({"query":"engine","dir":lib})), any_case);
    assert_eq!(
        found(json!({"query":"engine","dir":"fe_unknown"})),
        any_case
    );

    // A folder found by a search lists like any other.
    let reply = archive.list(json!({"query":"arm64"}));
    let folder = archive.list(json!({"dir":reply["entries"][0]["id"]}));
    assert_eq!(names(&folder), ["libEngine.so"]);
}

#[test]
fn named_file_entries_lock_what_the_secret_rules_refuse() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let contents: &[Content<'_>] = &[
        (".env", Some(b"abc")),
        (".env.example", Some(b"abc")),
        ("app/release.p12", Some(b"abc")),
        ("app/release.txt", Some(b"abc")),
        ("app/chain.pem", Some(b"-----BEGIN CERTIFICATE-----\n")),
        (".ssh/config", Some(b"abc")),
        ("ssh/config", Some(b"abc")),
        ("Library/Containers/notes.txt", Some(b"abc")),
        ("app/Library/Containers/notes.txt", Some(b"abc")),
        ("app/Library/Logs/public.txt", Some(b"abc")),
        ("plans/budget.txt", Some(b"abc")),
    ];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let locked = |entry: &Value| {
        assert_eq!(
            entry.get("id").is_none(),
            entry["secret"] == true,
            "{entry}"
        );
        assert!(entry["secret"] == true || entry.get("secret").is_none());
        entry["secret"] == true
    };
    let top = archive.list(json!({}));
    let app = archive.folder("app");
    for (listing, name, secret) in [
        (&top, ".env", true),
        (&top, ".env.example", false),
        (&top, ".ssh", true),
        (&top, "ssh", false),
        (&top, "plans", false),
        (&app, "release.p12", true),
        (&app, "chain.pem", true),
        (&app, "release.txt", false),
        (&archive.folder("Library"), "Containers", true),
        (&archive.folder("app/Library"), "Containers", true),
        (&archive.folder("app/Library"), "Logs", false),
    ] {
        assert_eq!(locked(entry(listing, name)), secret, "{name}");
    }
    assert_eq!(entry(&top, ".env")["size"], 3);
    assert_eq!(entry(&top, ".ssh")["count"], 1);

    // What a locked folder holds is locked wherever it shows.
    let notes = archive.list(json!({"query":"notes"}));
    let notes: Vec<_> = notes["entries"].as_array().unwrap().iter().collect();
    assert_eq!(notes.len(), 2);
    for entry in notes {
        assert!(locked(entry), "{entry}");
    }

    // The owner's patterns count, also against an id given out before them.
    let plans = &entry(&top, "plans")["id"];
    assert_eq!(names(&archive.list(json!({"dir":plans}))), ["budget.txt"]);
    fixture.reload("extra_secrets = [\"plans\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    let top = loop {
        let reply = archive.ask(json!({}));
        if reply["result"]["type"] == "pane_file_entries" {
            break reply["result"].clone();
        }
        assert!(Instant::now() < deadline, "{reply}");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(locked(entry(&top, "plans")));
    assert!(!locked(entry(&top, "ssh")));
    assert_eq!(archive.refusal(json!({"dir":plans})), "entry_refused");
    assert!(locked(
        &archive.list(json!({"query":"budget"}))["entries"][0]
    ));
}

#[test]
fn named_file_entry_ids_have_a_table_of_their_own() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("notes.txt"), "words\n").unwrap();
    let paths: Vec<_> = (0..9000)
        .map(|n| format!("d{:02}/{n:04}", n / 450))
        .collect();
    fs::write(fixture.home.join("large.zip"), zip(&named(&paths))).unwrap();
    fs::write(fixture.home.join("small.zip"), zip(&named(&paths[..2]))).unwrap();
    let mut archives = Archive::all(&fixture, &["notes.txt", "large.zip", "small.zip"]);
    let small = archives.pop().unwrap();
    let mut large = archives.pop().unwrap();
    let notes = archives.pop().unwrap();

    let top = large.list(json!({}));
    assert_eq!(top["total"], 9000);
    assert_eq!(large.list(json!({})), top);
    let first = &entry(&top, "d00")["id"];
    let folder = large.list(json!({"dir":first}));
    assert_eq!(large.list(json!({"dir":first})), folder);
    let mut ids = Vec::new();
    for n in 0..20 {
        // The top and the first folder are listed each time, so their ids stay.
        assert_eq!(large.list(json!({"dir":first})), folder);
        let listing = large.folder(&format!("d{n:02}"));
        for entry in listing["entries"].as_array().unwrap() {
            ids.push(entry["id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        9000
    );
    for file in [&notes, &large, &small] {
        let stat = json!({"pane_id":file.pane,"file_id":file.id});
        let stat = fixture.request("pane.file.stat", stat);
        assert_eq!(stat["result"]["version"], file.version, "{stat}");
    }
    // The table is bounded, and what was listed longest ago is gone.
    assert_eq!(large.list(json!({})), top);
    assert_eq!(large.refusal(json!({"dir":ids[450]})), "entry_unknown");

    // An id is good for its own archive, as a folder, at its own version.
    let file = &folder["entries"][0]["id"];
    assert_eq!(large.refusal(json!({"dir":file})), "invalid_params");
    assert_eq!(large.refusal(json!({"dir":"fe_unknown"})), "entry_unknown");
    assert_eq!(small.refusal(json!({"dir":first})), "entry_unknown");
    fs::write(fixture.home.join("large.zip"), zip(&named(&paths[..900]))).unwrap();
    assert_eq!(large.refusal(json!({"dir":first})), "file_changed");
    let stat = json!({"pane_id":large.pane,"file_id":large.id});
    large.version = fixture.request("pane.file.stat", stat)["result"]["version"].clone();
    assert_eq!(large.refusal(json!({"dir":first})), "file_changed");
    let current = large.list(json!({}));
    // Also when the file is no archive any more.
    fs::write(fixture.home.join("large.zip"), "words\n").unwrap();
    let stat = json!({"pane_id":large.pane,"file_id":large.id});
    large.version = fixture.request("pane.file.stat", stat)["result"]["version"].clone();
    assert_eq!(large.refusal(json!({"dir":first})), "file_changed");
    assert_eq!(large.refusal(json!({})), "archive_malformed");
    assert_ne!(entry(&current, "d00")["id"], *first);
}

#[test]
fn named_file_surroundings_take_no_entry_id() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&[("a.txt", Some(b"abc"))]));
    let pane = &archive.pane;
    let id = archive.list(json!({}))["entries"][0]["id"].clone();
    let version = &archive.version;
    let read = json!({"pane_id":pane,"file_id":id,"version":version});
    let with = |more: Value| {
        let mut params = read.clone();
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        params
    };
    for (method, params) in [
        (
            "pane.file.links",
            with(json!({"start_byte":0,"end_byte":1})),
        ),
        ("pane.file.related", json!({"pane_id":pane,"file_id":id})),
        ("pane.file.history", json!({"pane_id":pane,"file_id":id})),
        ("pane.line.change", with(json!({"line":1}))),
        (
            "pane.commit.change",
            json!({"pane_id":pane,"file_id":id,"id":"c_unknown"}),
        ),
        (
            "pane.name.find",
            json!({"pane_id":pane,"file_id":id,"name":"words"}),
        ),
    ] {
        let reply = fixture.request(method, params);
        assert_eq!(
            reply["error"]["code"], "invalid_params",
            "{method}: {reply}"
        );
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("archive entry"), "{method}: {message}");
    }
}

#[test]
fn named_file_entries_clean_names_and_list_a_path_once() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::create_dir(fixture.home.join("etc")).unwrap();
    fs::write(fixture.home.join("outside.txt"), "on disk\n").unwrap();
    fs::write(fixture.home.join("etc/on-disk.txt"), "on disk\n").unwrap();
    let contents: &[Content<'_>] = &[
        ("../../outside.txt", Some(b"abc")),
        ("/etc/hosts", Some(b"abc")),
        ("./etc//./services", Some(b"abc")),
        ("a\u{1b}[31m\n\u{202e}b", Some(b"abc")),
        ("twice.txt", Some(b"first")),
        ("twice.txt", Some(b"the later one")),
        ("etc/hosts", Some(b"the later hosts")),
        ("folder", Some(b"abc")),
        ("folder/inside.txt", Some(b"abc")),
        ("..", None),
    ];
    for (name, bytes) in [("tricks.zip", zip(contents)), ("tricks.tar", tar(contents))] {
        let archive = Archive::new(&fixture, name, &bytes);
        let top = archive.list(json!({}));
        assert_eq!(
            names(&top),
            [
                "etc",
                "folder",
                "a\u{fffd}[31m\u{fffd}\u{fffd}b",
                "outside.txt",
                "twice.txt"
            ],
            "{name}"
        );
        assert_eq!(entry(&top, "twice.txt")["size"], 13, "{name}");
        assert_eq!(entry(&top, "outside.txt")["size"], 3, "{name}");
        assert_eq!(entry(&top, "folder")["count"], 1, "{name}");
        let etc = archive.folder("etc");
        assert_eq!(names(&etc), ["hosts", "services"], "{name}");
        assert_eq!(entry(&etc, "hosts")["size"], 15, "{name}");
        let found = archive.list(json!({"query":"twice"}));
        assert_eq!(names(&found), ["twice.txt"], "{name}");
    }

    // Some writers on Windows join a path with backslashes.
    let bytes = fixtures::zip(&[b"app\\.ssh\\config", b"app\\notes.txt", b"c/a\\b"], 0);
    let archive = Archive::new(&fixture, "windows.zip", &bytes);
    let app = archive.folder("app");
    assert_eq!(names(&app), [".ssh", "notes.txt"]);
    assert_eq!(entry(&app, ".ssh")["secret"], true);
    assert_eq!(names(&archive.folder("c")), ["a\\b"]);
}

#[test]
fn named_file_entries_refuse_what_does_not_read_whole() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let good = zip(&[("a.txt", Some(b"abc")), ("b.txt", Some(b"abc"))]);
    let mut broken = good.clone();
    let second = broken
        .windows(4)
        .rposition(|at| at == b"PK\x01\x02")
        .unwrap();
    broken[second] = b'X';
    // The second header is damaged: this one does not merely end early.
    let mut damaged = tar(&[("first", Some(b"abc")), ("last", Some(b"abc"))]);
    damaged[1024] ^= 1;
    let headless = &fixtures::gzip(&tar(&[("first", Some(b"abc"))]))[..20];
    // Every entry brings 128 folders of its own, each with a long path.
    let deep: Vec<_> = (0..400)
        .map(|n| format!("{n:030}/").repeat(128) + "end")
        .collect();
    let files: &[(&str, &[u8], &str)] = &[
        ("broken.zip", &broken, "archive_malformed"),
        ("damaged.tar", &damaged, "archive_malformed"),
        (
            "damaged.tgz",
            &fixtures::gzip(&damaged),
            "archive_malformed",
        ),
        ("headless.tgz", headless, "archive_malformed"),
        ("notes.txt", b"words\n", "archive_malformed"),
        ("deep.zip", &zip(&named(&deep)), "archive_too_large"),
        (
            "path.zip",
            &zip(&named(&["x/".repeat(2049)])),
            "archive_too_large",
        ),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|file| file.0).collect();
    let archives = Archive::all(&fixture, &names);
    for (archive, (name, _, code)) in archives.iter().zip(files) {
        assert_eq!(archive.refusal(json!({})), *code, "{name}");
        assert_eq!(archive.refusal(json!({"query":"a"})), *code, "{name}");
    }
    let archive = Archive::new(&fixture, "good.zip", &good);
    assert_eq!(archive.list(json!({}))["total"], 2);
}

#[test]
fn named_file_entries_list_what_an_interrupted_archive_holds() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    // Content that does not pack, so that half of a gzip holds an entry.
    let mut state = 1_u32;
    let noise: Vec<u8> = (0..4096)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let mut whole = tar(&[
        ("docs/first.txt", Some(b"abc")),
        ("docs/last.bin", Some(&noise)),
    ]);
    let end = whole.len();
    let gzip = fixtures::gzip(&whole);
    whole.truncate(end - 1024);
    let both = ["first.txt", "last.bin"];
    let cases: &[(&str, &[u8], &[&str])] = &[
        ("payload.tar", &whole[..3000], &both),
        ("padding.tar", &whole[..600], &both[..1]),
        ("header.tar", &whole[..1100], &both[..1]),
        ("boundary.tar", &whole[..1024], &both[..1]),
        ("no-end.tar", &whole, &both),
        ("payload.tgz", &gzip[..gzip.len() / 2], &both),
        ("header.tgz", &fixtures::gzip(&whole[..1100]), &both[..1]),
        ("trailer.tgz", &gzip[..gzip.len() - 4], &both),
    ];
    for (name, bytes, _) in cases {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let archives = Archive::all(
        &fixture,
        &cases.iter().map(|case| case.0).collect::<Vec<_>>(),
    );
    for (archive, (name, _, held)) in archives.iter().zip(cases) {
        let open = |accept: Value| {
            fixture.request(
                "pane.file.open",
                json!({"pane_id":archive.pane,"file_id":archive.id,"preview":2,"accept":accept}),
            )["result"]
                .clone()
        };
        let opened = open(json!(["entries"]));
        assert_eq!(opened["listing"], "open", "{name}");
        assert_eq!(opened["file"]["kind"], "archive", "{name}");
        // Without the listing the reply is what it always was.
        let flat = name.starts_with("payload");
        let kind = if flat { "archive" } else { "other" };
        assert_eq!(open(json!([]))["file"]["kind"], kind, "{name}");

        let top = archive.list(json!({}));
        assert_eq!(names(&top), ["docs"], "{name}");
        assert_eq!((&top["cut"], &top["more"]), (&json!(true), &json!(false)));
        assert!(top.get("total").is_none());
        let docs = archive.folder("docs");
        assert_eq!((names(&docs), &docs["cut"]), (held.to_vec(), &json!(true)));
        assert_eq!(archive.folder("docs"), docs, "{name}");
        let found = archive.list(json!({"query":"first"}));
        assert_eq!(
            (names(&found), &found["cut"]),
            (vec!["first.txt"], &json!(true))
        );
        assert_eq!(found["entries"][0]["id"], docs["entries"][0]["id"]);
    }
    let whole = Archive::new(&fixture, "whole.tgz", &gzip);
    assert!(whole.list(json!({})).get("cut").is_none());
}

/// A tar of files with these names, each as long as its place in the list.
fn tar_of_bytes(names: &[&[u8]]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (n, name) in names.iter().enumerate() {
        fixtures::tar_entry(&mut bytes, name, b'0', &b"abcdef"[..n + 1]);
    }
    bytes.extend([0; 1024]);
    bytes
}

#[test]
fn named_file_entries_keep_names_apart_that_show_the_same() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let stored: [&[u8]; 5] = [b"d/\x80", b"d/\x81", b"\xfe/in", b"\xff/other", b"d/\x80"];
    let tar = tar_of_bytes(&stored);
    let entries: Vec<_> = stored
        .iter()
        .map(|&name| (name, 1 << 11, &[][..]))
        .collect();
    let zip = fixtures::zip_with_metadata(&entries, 0);
    for (name, bytes) in [("odd.tar", tar), ("odd.zip", zip)] {
        let archive = Archive::new(&fixture, name, &bytes);
        let top = archive.list(json!({}));
        assert_eq!(names(&top), ["d", "\u{fffd}", "\u{fffd}"], "{name}");
        assert_eq!(entry(&top, "d")["count"], 2, "{name}");
        assert_eq!(archive.list(json!({})), top, "{name}");
        // Each folder lists its own content.
        let held: Vec<_> = top["entries"].as_array().unwrap()[1..]
            .iter()
            .map(|folder| {
                let listing = archive.list(json!({"dir":folder["id"]}));
                assert_eq!(folder["count"], 1);
                names(&listing).join(",")
            })
            .collect();
        assert_eq!(held, ["in", "other"], "{name}");

        let folder = archive.folder("d");
        assert_eq!(names(&folder), ["\u{fffd}", "\u{fffd}"], "{name}");
        let rows = &folder["entries"];
        assert_ne!(rows[0]["id"], rows[1]["id"], "{name}");
        if name == "odd.tar" {
            // The one stored twice is still one entry, and the later.
            assert_eq!((&rows[0]["size"], &rows[1]["size"]), (&json!(5), &json!(2)));
        }
        let found = archive.list(json!({"query":"\u{fffd}"}));
        let mut ids: Vec<_> = found["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        ids.dedup();
        assert_eq!(ids.len(), 4, "{name}");
        assert!(ids.contains(&rows[0]["id"].as_str().unwrap()));
    }

    // Names in the Windows code page for Chinese, not marked as UTF-8.
    let bytes = fixtures::zip(&[b"\xd6\xd0/\xce\xc4", b"\xd6\xd0/\xce\xc5"], 0);
    let archive = Archive::new(&fixture, "chinese.zip", &bytes);
    let top = archive.list(json!({}));
    assert_eq!(top["entries"][0]["count"], 2);
    let folder = archive.list(json!({"dir":top["entries"][0]["id"]}));
    assert_eq!(names(&folder).len(), 2);
}

#[test]
fn named_file_entries_judge_a_path_as_stored_and_as_resolved() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let contents: &[Content<'_>] = &[
        (".ssh/../known.txt", Some(b"abc")),
        ("ssh/../free.txt", Some(b"abc")),
        ("/Library/Containers/../moved.txt", Some(b"abc")),
        ("a/../.ssh/config", Some(b"abc")),
        ("plans/../notes.txt", Some(b"abc")),
        ("plans/../open/", None),
        ("open/inside.txt", Some(b"abc")),
        ("plans/../twice.txt", Some(b"abc")),
        ("twice.txt", Some(b"abc")),
    ];
    let secret = |archive: &Archive<'_>, rows: usize, locked: &[&str]| {
        let top = archive.list(json!({}));
        for entry in top["entries"].as_array().unwrap() {
            let name = entry["name"].as_str().unwrap();
            assert_eq!(entry["secret"] == true, locked.contains(&name), "{entry}");
            assert_eq!(entry.get("id").is_none(), locked.contains(&name), "{entry}");
        }
        assert_eq!(names(&top).len(), rows);
        top
    };
    let zipped = Archive::new(&fixture, "spelled.zip", &zip(contents));
    let tarred = Archive::new(&fixture, "spelled.tar", &tar(contents));
    let windows = fixtures::zip(&[b"plans\\..\\notes.txt", b"free.txt"], 0);
    let windows = Archive::new(&fixture, "windows.zip", &windows);
    let always = [".ssh", "known.txt"];
    let before = secret(&zipped, 7, &always);
    secret(&tarred, 7, &always);
    secret(&windows, 2, &[]);
    // Shapes of the home folder hold at the top of the stored path too.
    let moved = zipped.folder("Library");
    assert_eq!(entry(&moved, "moved.txt")["secret"], true);
    let open = &entry(&before, "open")["id"];
    assert_eq!(names(&zipped.list(json!({"dir":open}))), ["inside.txt"]);

    fixture.reload("extra_secrets = [\"plans\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    while zipped.ask(json!({"dir":open}))["error"]["code"] != "entry_refused" {
        assert!(Instant::now() < deadline, "the folder is still listed");
        thread::sleep(Duration::from_millis(20));
    }
    let locked = [".ssh", "known.txt", "notes.txt", "open"];
    secret(&zipped, 7, &locked);
    secret(&tarred, 7, &locked);
    secret(&windows, 2, &["notes.txt"]);
}

/// The zip as if a program on the system with this code had written it.
fn written_on(system: u8, mut zip: Vec<u8>) -> Vec<u8> {
    for at in 0..zip.len() - 6 {
        if zip[at..at + 4] == *b"PK\x01\x02" {
            zip[at + 5] = system;
        }
    }
    zip
}

#[test]
fn named_file_entries_judge_backslashes_as_separators() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let deep = "./".to_owned() + &"a\\".repeat(1500) + "deep.txt";
    // What each archive stores, and whether that is secret.
    let spellings: [&[(&str, bool)]; 3] = [
        &[
            ("app\\.ssh\\id_ed25519", true),
            ("app\\ssh\\notes.txt", false),
        ],
        &[
            ("./app\\.ssh\\id_ed25519", true),
            ("./app\\ssh\\notes.txt", false),
        ],
        &[
            ("dist/app\\secrets.json", true),
            ("dist/app\\public.json", false),
            ("\\Library\\Containers\\a.txt", true),
            ("x\\..\\Library\\Containers\\b.txt", true),
            ("x\\Library\\Containers\\c.txt", true),
            ("x\\Library\\Logs\\open.txt", false),
            ("y\\.ssh/d.txt", true),
            ("y\\ssh/e.txt", false),
            // More folders than any other entry may have.
            (&deep, true),
        ],
    ];
    let mut archives = Vec::new();
    for (n, spelling) in spellings.iter().enumerate() {
        let contents: Vec<_> = spelling
            .iter()
            .map(|(name, _)| (*name, Some(&b"abc"[..])))
            .collect();
        for system in [0, 3, 10, 14] {
            let bytes = written_on(system, zip(&contents));
            archives.push((format!("{n}-{system}.zip"), bytes, *spelling));
        }
        // A tar header has room for 100 bytes of a name.
        let short: Vec<_> = contents
            .into_iter()
            .filter(|(name, _)| name.len() < 100)
            .collect();
        archives.push((format!("{n}.tar"), tar(&short), *spelling));
    }
    for (name, bytes, _) in &archives {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = archives.iter().map(|(name, ..)| name.as_str()).collect();
    for (archive, (name, _, spelling)) in Archive::all(&fixture, &names).iter().zip(&archives) {
        for (stored, secret) in *spelling {
            if name.ends_with(".tar") && stored.len() >= 100 {
                continue;
            }
            // The end of the name finds the entry however it is split.
            let leaf = stored.rsplit(['/', '\\']).next().unwrap();
            let found = archive.list(json!({"query":leaf}));
            assert_eq!(
                found["entries"].as_array().unwrap().len(),
                1,
                "{name} {leaf}"
            );
            let entry = &found["entries"][0];
            assert_eq!(entry["secret"] == true, *secret, "{name} {leaf}: {entry}");
            assert_eq!(entry.get("id").is_none(), *secret, "{name} {leaf}: {entry}");
        }
    }
    // A folder is locked by the same reading.
    let tar = &archives
        .iter()
        .position(|(name, ..)| name == "2.tar")
        .unwrap();
    let top = Archive::all(&fixture, &names)[*tar].list(json!({}));
    assert_eq!(entry(&top, "y\\.ssh")["secret"], true);
    assert!(entry(&top, "y\\ssh")["id"].is_string());
}

/// A zip whose index is mostly comments, written as holes.
fn write_large_index(path: &Path, entries: u16) {
    use std::os::unix::fs::FileExt as _;
    let small = fixtures::zip(&[b"a"], 0);
    let at = small.windows(4).position(|at| at == b"PK\x01\x02").unwrap();
    let mut header = small[at..at + 47].to_vec();
    header[32..34].copy_from_slice(&u16::MAX.to_le_bytes());
    let stride = 47 + u64::from(u16::MAX);
    let file = fs::File::create(path).unwrap();
    file.write_all_at(&small[..at], 0).unwrap();
    for n in 0..u64::from(entries) {
        file.write_all_at(&header, at as u64 + n * stride).unwrap();
    }
    let size = stride * u64::from(entries);
    let mut end = b"PK\x05\x06\0\0\0\0".to_vec();
    end.extend([entries.to_le_bytes(), entries.to_le_bytes()].concat());
    end.extend((size as u32).to_le_bytes());
    end.extend((at as u32).to_le_bytes());
    end.extend([0, 0]);
    file.write_all_at(&end, at as u64 + size).unwrap();
}

/// 80 MB that inflate to 80 GB, which no listing reads in its time.
fn write_slow_tar_gz(path: &Path) {
    write_long_tar_gz(path, ("first", b"abc"), 7 << 30, 80 << 30);
}

/// A tar of one file and then a file of zeros, with as many zeros behind the
/// headers as `inflated` says.
fn write_long_tar_gz(path: &Path, first: (&str, &[u8]), size: u64, inflated: u64) {
    let mut head = Vec::new();
    fixtures::tar_entry(&mut head, first.0.as_bytes(), b'0', first.1);
    head.extend(fixtures::tar_header(b"zeros", size, b'0'));
    let mut file = fs::File::create(path).unwrap();
    file.write_all(&fixtures::gzip(&head)).unwrap();
    let zeros = 16 * 1024 * 1024;
    let member = fixtures::gzip(&vec![0; zeros]);
    for _ in 0..inflated / zeros as u64 {
        file.write_all(&member).unwrap();
    }
}

#[test]
fn named_file_entries_past_the_limits_cost_one_refusal() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    write_large_index(&fixture.home.join("inside.zip"), 1000);
    write_large_index(&fixture.home.join("past.zip"), 1100);
    write_slow_tar_gz(&fixture.home.join("slow.tar.gz"));
    let archives = Archive::all(&fixture, &["inside.zip", "past.zip", "slow.tar.gz"]);

    assert_eq!(archives[0].list(json!({}))["total"], 1000);
    assert_eq!(archives[1].refusal(json!({})), "archive_too_large");
    let started = Instant::now();
    assert_eq!(archives[2].refusal(json!({})), "archive_too_large");
    let elapsed = started.elapsed().as_secs_f64();
    assert!((4.9..7.0).contains(&elapsed), "{elapsed}");
    assert_eq!(names(&archives[0].list(json!({}))), ["a"]);
}

#[test]
fn named_file_entries_write_one_trace_line_each() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let archive = Archive::new(
        &fixture,
        "bundle.zip",
        &zip(&[("a.txt", Some(b"abc")), ("lib/b.txt", Some(b"abc"))]),
    );
    archive.list(json!({}));
    archive.list(json!({"query":"b.txt"}));
    archive.refusal(json!({"dir":"fe_unknown"}));
    let events = events(&fixture);
    let seen: Vec<_> = events
        .iter()
        .map(|event| {
            assert!(event["ms"].is_u64() && event["path"].is_string(), "{event}");
            assert_eq!(event["pane_id"], archive.pane);
            (
                event["container"].clone(),
                event["count"].clone(),
                event["outcome"].clone(),
            )
        })
        .collect();
    let expected = [
        (json!("zip"), json!(2), json!("ok")),
        (json!("zip"), json!(1), json!("ok")),
        (json!("zip"), Value::Null, json!("entry_unknown")),
    ];
    assert_eq!(seen, expected);
}

#[test]
fn named_file_entries_find_a_name_however_its_accents_are_stored() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let (apart, whole) = ("Re\u{301}sume\u{301}.txt", "r\u{e9}sum\u{e9} 2.txt");
    let archive = Archive::new(
        &fixture,
        "mac.zip",
        &zip(&[(apart, Some(b"1")), (whole, Some(b"2")), ("resume", None)]),
    );
    let found = |query: &str| {
        let listing = archive.list(json!({"query":query}));
        names(&listing)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // Each is shown as it is stored.
    for query in ["r\u{e9}sum\u{e9}", "re\u{301}sume\u{301}"] {
        assert_eq!(found(query), [apart, whole], "{query}");
    }
    for query in ["R\u{e9}sum\u{e9}", "Re\u{301}sume\u{301}"] {
        assert_eq!(found(query), [apart], "{query}");
    }
    // An id of one is good for it, by its stored name.
    let top = archive.list(json!({}));
    let searched = archive.list(json!({"query":"r\u{e9}sum\u{e9}"}));
    assert_eq!(entry(&top, apart)["id"], entry(&searched, apart)["id"]);
}

#[test]
fn folders_and_files_with_chinese_names_are_told_apart_by_their_stored_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let long =
        |ending: &[u8]| [&b"\xd6\xd0"[..], &b"\x81\x39\xee\x39".repeat(1000), ending].concat();
    let (first, second) = (long(b".csv"), long(b".txt"));
    let stored: [&[u8]; 8] = [
        // Two folders of which only the second name says that it is Chinese:
        // the bytes of the first are other letters in UTF-8, and the
        // characters of the second folder are rare and hold a backslash.
        b"\xc4\xbf\xc2\xbc/book.txt",
        b"\xc4\xbf\xc2\xbc/\xd6\xd0\xce\xc4.txt",
        b"\xdf\\\x84\xd3/book.txt",
        b"\xdf\\\x84\xd3/\xd6\xd0\xce\xc4.txt",
        b"\xb1\xb1\x81\\.txt",
        b"\xb1\xb1\x81\0.txt",
        &first,
        &second,
    ];
    let archive = Archive::new(&fixture, "names.zip", &fixtures::zip(&stored, 0));
    let top = archive.list(json!({}));
    let folders: Vec<_> = top["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["dir"] == true)
        .collect();
    assert_eq!(folders.len(), 2, "{top}");
    for folder in folders {
        let inside = archive.list(json!({"dir":folder["id"]}));
        assert_eq!(names(&inside), ["book.txt", "中文.txt"], "{inside}");
    }
    // Two of the four differ past what is shown of a name.
    let files = names(&top).len() - 2;
    assert_eq!(
        (files, names(&top).contains(&"北乗.txt")),
        (4, true),
        "{top}"
    );
}
