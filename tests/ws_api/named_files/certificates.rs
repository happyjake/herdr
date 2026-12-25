//! A `.pem` and a `.key` are judged by what they hold, and only where a pane
//! named them.

use super::preview_kinds::fixtures;
use super::*;

/// A block in the form of a private key. No key is in it.
const KEY: &str = "-----BEGIN PRIVATE KEY-----\nbm90IGEga2V5\n-----END PRIVATE KEY-----\n";

fn chain() -> String {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/x509");
    fs::read_to_string(fixtures.join("chain.pem")).unwrap()
}

fn plant(fixture: &NamedFileServer, name: &str, content: impl AsRef<[u8]>) {
    let path = fixture.home.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Certificates with something beside them that is not text.
fn not_text() -> [(&'static str, Vec<u8>); 7] {
    let chain = chain().into_bytes();
    let binary = [0x30, 0x82, 0x04, 0xbc, 0x02, 0x01, 0x00, 0xff];
    let far = "x\n".repeat(20_000).into_bytes();
    let wide = String::from_utf8(chain.clone()).unwrap();
    let wide = wide.encode_utf16().flat_map(u16::to_le_bytes).collect();
    [
        ("binary-after", [&chain[..], &binary].concat()),
        ("binary-before", [&binary[..], b"\n", &chain].concat()),
        ("binary-far", [&chain[..], &far, &binary].concat()),
        ("latin", [&chain[..], b"Pr\xfcfstelle\n"].concat()),
        ("nul", [b"a\0comment\n", &chain[..]].concat()),
        ("image", [b"GIF89a\n", &chain[..]].concat()),
        ("utf-16", wide),
    ]
}

/// The printed names the server marks among `names`, with their ids.
fn marked(
    fixture: &NamedFileServer,
    pane: &str,
    names: &[&str],
) -> std::collections::BTreeMap<String, String> {
    fixture.print(pane, &format!("{}\nrows ready\n", names.join("\n")));
    marks_in(fixture, pane, names.len() + 20)
}

fn marks_in(
    fixture: &NamedFileServer,
    pane: &str,
    lines: usize,
) -> std::collections::BTreeMap<String, String> {
    let reply = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":lines,"named_files":true}),
    );
    reply["result"]["read"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| {
            (
                mark["parts"][0]["text"].as_str().unwrap().to_owned(),
                mark["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
}

/// Watches whether anything reads a file, by its access time.
struct Watched {
    file: fs::File,
    /// Whether this file system moves the time on a read at all.
    tracks_reads: bool,
}

impl Watched {
    fn new(path: &Path) -> Self {
        let mut watched = Self {
            file: fs::File::open(path).unwrap(),
            tracks_reads: true,
        };
        watched.reset();
        fs::read(path).unwrap();
        watched.tracks_reads = watched.was_read();
        if !watched.tracks_reads {
            eprintln!(
                "skipping access-time checks on a filesystem that leaves it unchanged on read"
            );
        }
        watched.reset();
        watched
    }

    fn reset(&self) {
        let old = UNIX_EPOCH + Duration::from_secs(946_656_000);
        self.file
            .set_times(fs::FileTimes::new().set_accessed(old))
            .unwrap();
    }

    fn was_read(&self) -> bool {
        let accessed = self.file.metadata().unwrap().accessed().unwrap();
        accessed != UNIX_EPOCH + Duration::from_secs(946_656_000)
    }

    fn assert_read(&self, read: bool, by: &str) {
        if self.tracks_reads {
            assert_eq!(self.was_read(), read, "{by}");
        }
    }
}

#[test]
fn a_named_pem_is_listed_and_opened_only_when_it_holds_certificates_alone() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let chain = chain();
    let crl = chain.replacen(" CERTIFICATE", " X509 CRL", 2);
    let trusted = chain.replacen(" CERTIFICATE", " TRUSTED CERTIFICATE", 2);
    let large = |size: usize| format!("{}\n{chain}", "x".repeat(size - 1 - chain.len()));
    let files = [
        ("certs/chain.pem", chain.clone(), true),
        ("certs/UPPER.PEM", chain.clone(), true),
        (
            "certs/noted.pem",
            format!("Issued to us\n{chain}\nEnd\n"),
            true,
        ),
        ("certs/list.pem", crl, true),
        ("certs/trusted.pem", trusted, true),
        ("certs/crlf.pem", chain.replace('\n', "\r\n"), true),
        ("certs/largest.pem", large(1024 * 1024), true),
        ("certs/larger.pem", large(1024 * 1024 + 1), false),
        ("certs/key.pem", KEY.into(), false),
        ("certs/key-first.pem", format!("{KEY}{chain}"), false),
        ("certs/key-last.pem", format!("{chain}{KEY}"), false),
        (
            "certs/key-far.pem",
            format!("{chain}{}\n{KEY}", "x\n".repeat(200_000)),
            false,
        ),
        (
            "certs/key-inside.pem",
            chain.replacen("-----END", &format!("{KEY}-----END"), 1),
            false,
        ),
        ("certs/key-in-line.pem", format!("{chain}and {KEY}"), false),
        ("certs/words.pem", "no block here\n".into(), false),
        ("certs/empty.pem", String::new(), false),
        ("certs/cut.pem", chain[..200].into(), false),
        // Only the last ending is judged by the content.
        ("certs/kept.pem.bak", chain.clone(), false),
        ("certs/kept.pem~", chain.clone(), false),
        ("certs/folder.pem/chain.pem", chain.clone(), false),
        ("certs/folder.pem/chain.crt", chain.clone(), false),
        (".ssh/chain.pem", chain.clone(), false),
        ("secrets/chain.pem", chain.clone(), false),
        ("certs/secrets.pem", chain.clone(), false),
        ("certs/id_rsa.pem", chain.clone(), false),
        ("certs/server.key", chain.clone(), false),
        ("certs/server.p12", chain.clone(), false),
        ("certs/server.pfx", chain.clone(), false),
    ];
    for (name, content, _) in &files {
        plant(&fixture, name, content);
    }
    let not_text = not_text().map(|(name, content)| (format!("certs/{name}.pem"), content));
    for (name, content) in &not_text {
        plant(&fixture, name, content);
    }
    std::os::unix::fs::symlink("chain.pem", fixture.home.join("certs/link.crt")).unwrap();
    std::os::unix::fs::symlink("key.pem", fixture.home.join("certs/key-link.crt")).unwrap();
    std::os::unix::fs::symlink("server.key", fixture.home.join("certs/key-link.pem")).unwrap();
    plant(&fixture, "certs/plain.txt", KEY);
    std::os::unix::fs::symlink("plain.txt", fixture.home.join("certs/plain-link.pem")).unwrap();
    let links = [
        ("certs/link.crt", true),
        ("certs/key-link.crt", false),
        ("certs/key-link.pem", false),
        ("certs/plain-link.pem", false),
    ];
    let cases: Vec<_> = files
        .iter()
        .map(|(name, _, listed)| (*name, *listed))
        .chain(links)
        .chain(not_text.iter().map(|(name, _)| (name.as_str(), false)))
        .collect();
    let expected: Vec<_> = cases
        .iter()
        .filter(|(_, listed)| *listed)
        .map(|(name, _)| *name)
        .collect();
    let mut seen = std::collections::BTreeMap::new();
    for part in cases.chunks(12) {
        let names: Vec<_> = part.iter().map(|(name, _)| *name).collect();
        let pane = fixture.pane();
        for (name, id) in marked(&fixture, &pane, &names) {
            seen.insert(name, (pane.clone(), id));
        }
    }
    let mut expected_sorted = expected.clone();
    expected_sorted.sort_unstable();
    assert_eq!(seen.keys().collect::<Vec<_>>(), expected_sorted);
    for name in ["certs/chain.pem", "certs/noted.pem", "certs/link.crt"] {
        let (pane, id) = &seen[name];
        let reply = fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":id}));
        assert_eq!(result(&reply)["file"]["kind"], "text", "{name}");
        let text = result(&reply)["text"]["content"].as_str().unwrap();
        assert!(text.contains("-----BEGIN CERTIFICATE-----"), "{name}");
    }

    // The owner's own patterns still refuse.
    let (named_pane, id) = &seen["certs/chain.pem"];
    fixture.reload("extra_secrets = [\"chain.*\"]\n");
    let open = || fixture.request("pane.file.open", json!({"pane_id":named_pane,"file_id":id}));
    super::changes::until(|| (open()["error"]["code"] == "file_refused").then_some(()));
    let marks = marked(&fixture, &pane, &["certs/chain.pem", "certs/noted.pem"]);
    assert_eq!(marks.keys().collect::<Vec<_>>(), ["certs/noted.pem"]);
}

#[test]
fn a_named_pem_is_judged_again_on_every_read_but_a_stat() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("chain.pem");
    plant(&fixture, "chain.pem", chain());
    let id = &marked(&fixture, &pane, &["chain.pem"])["chain.pem"];
    let watched = Watched::new(&path);
    let stat = || {
        watched.reset();
        let reply = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
        assert_eq!(reply["result"]["type"], "pane_file_stat", "{reply}");
        watched.assert_read(false, "stat");
        reply["result"]["version"].clone()
    };
    let read = |method: &str, version: &Value| {
        let mut params = json!({"pane_id":pane,"file_id":id});
        match method {
            "pane.file.open" => {}
            "pane.file.info" | "pane.file.ticket" => params["version"] = version.clone(),
            _ => {
                params["version"] = version.clone();
                params["offset"] = 0.into();
            }
        }
        fixture.request(method, params)
    };
    let methods = [
        ("pane.file.open", "pane_file"),
        ("pane.file.chunk", "pane_file_chunk"),
        ("pane.file.bytes", "pane_file_bytes"),
        ("pane.file.info", "pane_file_info"),
    ];
    for (method, kind) in methods {
        // The same file, written in place, so its id and its name still hold.
        fs::write(&path, chain()).unwrap();
        let version = stat();
        let reply = read(method, &version);
        assert_eq!(reply["result"]["type"], kind, "{reply}");
        watched.assert_read(true, method);

        let with_key = ("key", format!("{}{KEY}", chain()).into_bytes());
        for (name, content) in [with_key].into_iter().chain(not_text()) {
            fs::write(&path, content).unwrap();
            let version = stat();
            let reply = read(method, &version);
            assert_eq!(code(&reply), "file_refused", "{method}: {name}");
            assert!(!reply.to_string().contains("BEGIN"), "{reply}");
        }
    }
    fs::write(&path, format!("{}{KEY}", chain())).unwrap();
    let version = stat();
    assert_eq!(code(&read("pane.file.ticket", &version)), "file_refused");

    fs::write(&path, chain()).unwrap();
    let version = stat();
    assert_eq!(code(&read("pane.file.ticket", &version)), "ticket_refused");
}

#[test]
fn two_hundred_named_pems_come_in_as_later_listings_reach_them() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let (certificates, with_key) = (chain(), format!("{}{KEY}", chain()));
    let names: Vec<_> = (0..200).map(|index| format!("c{index:03}.pem")).collect();
    for (index, name) in names.iter().enumerate() {
        let content = if index % 2 == 0 {
            &certificates
        } else {
            &with_key
        };
        plant(&fixture, name, content);
    }
    let printed: Vec<_> = names.iter().map(String::as_str).collect();
    let marks = marked(&fixture, &pane, &printed);
    // The newest rows come first, and none with a key is ever let through.
    assert!(marks.contains_key("c198.pem"), "{marks:?}");
    let good: Vec<_> = names.iter().step_by(2).collect();
    super::changes::until(|| {
        let marks = marks_in(&fixture, &pane, 220);
        assert!(marks.keys().all(|name| good.contains(&name)), "{marks:?}");
        (marks.len() == good.len()).then_some(())
    });
}

#[test]
fn an_open_of_a_named_pem_names_its_format_and_opens_on_its_info() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    let files = [
        ("chain.pem", "x509/chain.pem", "text", "x509", true),
        ("./server.der", "x509/server.der", "other", "x509", false),
        (
            "./app.mobileprovision",
            "mobileprovision/development.mobileprovision",
            "other",
            "mobileprovision",
            false,
        ),
    ];
    for (name, from, ..) in files {
        fs::copy(folder.join(from), fixture.home.join(name)).unwrap();
    }
    // The ending alone names no format.
    plant(&fixture, "words.crt", "no certificate\n");
    let names = files.map(|file| file.0);
    let marks = marked(&fixture, &pane, &[&names[..], &["./words.crt"]].concat());
    let open = |name: &str| {
        let reply = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks[name],"preview":2,"accept":["info"]}),
        );
        result(&reply)["file"].clone()
    };
    for (name, from, kind, format, info_first) in files {
        let file = open(name);
        assert_eq!(file["kind"], kind, "{name}");
        assert_eq!(file["format"], format, "{name}");
        assert_eq!(file["info_first"] == true, info_first, "{name}");
        let info = fixture.request(
            "pane.file.info",
            json!({"pane_id":pane,"file_id":marks[name],"version":file["version"]}),
        );
        let expected = fs::read(folder.join(format!("{from}.json"))).unwrap();
        let mut expected: Value = serde_json::from_slice(&expected).unwrap();
        expected["type"] = "pane_file_info".into();
        assert_eq!(info["result"], expected, "{name}");
    }
    assert_eq!(open("./words.crt")["format"], Value::Null);
}

#[test]
fn the_lists_that_open_no_file_leave_every_pem_out() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    super::changes::repo(&root, "main");
    // Git compares a file's times before it reads one, and this test sets them.
    let config = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["config", "--local", "core.trustctime", "false"])
        .status()
        .unwrap();
    assert!(config.success());
    let path = root.join("chain.pem");
    fs::write(&path, chain()).unwrap();
    let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(old))
        .unwrap();
    super::changes::commit(&root);
    fs::write(root.join("new.pem"), chain()).unwrap();
    fs::write(root.join("new.txt"), "chain.pem\nnew.pem\nbase.txt\n").unwrap();
    let pane = fixture.pane_at(&root);
    let names = ["chain.pem", "new.pem", "new.txt"];
    let marks = marked(&fixture, &pane, &names);
    assert_eq!(marks.keys().collect::<Vec<_>>(), names);

    let watched = Watched::new(&path);
    let settled = |method: &str, params: Value| {
        super::changes::until(|| {
            let reply = fixture.request(method, params.clone());
            assert!(reply.get("error").is_none(), "{reply}");
            let result = &reply["result"];
            (result["partial"] != true && result["retry_ms"].is_null()).then(|| result.to_string())
        })
    };
    let source = &marks["new.txt"];
    let opened = fixture.request("pane.file.open", json!({"pane_id":pane,"file_id":source}));
    let opened = result(&opened);
    let links = json!({
        "pane_id":pane, "file_id":source, "version":opened["file"]["version"],
        "start_byte":opened["text"]["start_byte"], "end_byte":opened["text"]["end_byte"],
    });
    for (method, params, control) in [
        ("pane.files", json!({"pane_id":pane}), "new.txt"),
        ("pane.changes", json!({"pane_id":pane}), "new.txt"),
        ("pane.tree", json!({"pane_id":pane}), "base.txt"),
        ("pane.file.links", links, "base.txt"),
        (
            "pane.file.search",
            json!({"pane_id":pane,"query":"t"}),
            "base.txt",
        ),
        (
            "pane.file.search",
            json!({"pane_id":pane,"query":"pem"}),
            "",
        ),
        (
            "pane.file.search",
            json!({"pane_id":pane,"query":"chain"}),
            "",
        ),
    ] {
        let reply = settled(method, params);
        assert!(reply.contains(control), "{method}: {reply}");
        assert!(!reply.contains(".pem"), "{method}: {reply}");
        watched.assert_read(false, method);
    }
    // Where the pane named it, it is read and opens.
    let reply = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":marks["chain.pem"]}),
    );
    assert_eq!(result(&reply)["file"]["name"], "chain.pem");
    watched.assert_read(true, "open");
}

#[test]
fn a_bundle_too_large_to_read_names_no_format() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let chain = chain();
    let bundle = |size: usize| format!("{chain}{}", "x".repeat(size - chain.len()));
    let limit = 16 * 1024 * 1024;
    plant(&fixture, "largest.crt", bundle(limit));
    plant(&fixture, "larger.crt", bundle(limit + 1));
    let marks = marked(&fixture, &pane, &["largest.crt", "larger.crt"]);
    let open = |name: &str| {
        let reply = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks[name],"preview":2,"accept":["info"]}),
        );
        let file = result(&reply)["file"].clone();
        assert_eq!(file["kind"], "text", "{name}");
        file
    };
    let largest = open("largest.crt");
    assert_eq!(
        (&largest["format"], &largest["info_first"]),
        (&json!("x509"), &json!(true))
    );
    let larger = open("larger.crt");
    assert_eq!(
        (&larger["format"], &larger["info_first"]),
        (&Value::Null, &Value::Null)
    );
    let info = fixture.request(
        "pane.file.info",
        json!({"pane_id":pane,"file_id":marks["larger.crt"],"version":larger["version"]}),
    );
    assert_eq!(code(&info), "info_unavailable");
}

#[test]
fn a_named_key_opens_as_a_keynote_deck_and_not_once_a_key_stands_there() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let deck = fixtures::zip(&[b"Data/photo.jpg", b"Index/Document.iwa"], 0);
    plant(&fixture, "talk.key", &deck);
    plant(&fixture, "server.key", KEY);
    plant(&fixture, "push.p8", KEY);
    plant(&fixture, "bundle.key", fixtures::zip(&[b"server.key"], 0));
    let names = ["talk.key", "server.key", "push.p8", "bundle.key"];
    let marks = marked(&fixture, &pane, &names);
    assert_eq!(marks.keys().collect::<Vec<_>>(), ["talk.key"]);

    let open = || {
        fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":marks["talk.key"],"preview":2}),
        )
    };
    let opened = open();
    assert_eq!(result(&opened)["file"]["kind"], "archive", "{opened}");

    let path = fixture.home.join("talk.key");
    for content in [KEY.as_bytes(), &fixtures::zip(&[b"server.key"], 0)] {
        fs::write(&path, content).unwrap();
        let reply = open();
        assert_eq!(code(&reply), "file_refused", "{reply}");
        assert!(!reply.to_string().contains("BEGIN"), "{reply}");
        fs::write(&path, &deck).unwrap();
        assert_eq!(result(&open())["file"]["kind"], "archive");
    }
}
