//! A `.pem` is judged by what it holds, and only where a pane named it.

use super::*;

/// A block in the form of a private key. No key is in it.
const KEY: &str = "-----BEGIN PRIVATE KEY-----\nbm90IGEga2V5\n-----END PRIVATE KEY-----\n";

fn chain() -> String {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/x509");
    fs::read_to_string(fixtures.join("chain.pem")).unwrap()
}

fn plant(fixture: &NamedFileServer, name: &str, content: &str) {
    let path = fixture.home.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// The printed names the server marks among `names`, with their ids.
fn marked(
    fixture: &NamedFileServer,
    pane: &str,
    names: &[&str],
) -> std::collections::BTreeMap<String, String> {
    fixture.print(pane, &format!("{}\nrows ready\n", names.join("\n")));
    let reply = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":names.len() + 20,"named_files":true}),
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
struct Watched(fs::File);

impl Watched {
    fn new(path: &Path) -> Self {
        let watched = Self(fs::File::open(path).unwrap());
        watched.reset();
        watched
    }

    fn reset(&self) {
        let old = UNIX_EPOCH + Duration::from_secs(946_656_000);
        self.0
            .set_times(fs::FileTimes::new().set_accessed(old))
            .unwrap();
    }

    fn was_read(&self) -> bool {
        let accessed = self.0.metadata().unwrap().accessed().unwrap();
        accessed != UNIX_EPOCH + Duration::from_secs(946_656_000)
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
    plant(&fixture, "chain.pem", &chain());
    let id = &marked(&fixture, &pane, &["chain.pem"])["chain.pem"];
    let watched = Watched::new(&path);
    let stat = || {
        watched.reset();
        let reply = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
        assert_eq!(reply["result"]["type"], "pane_file_stat", "{reply}");
        assert!(!watched.was_read());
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
        assert!(watched.was_read(), "{method}");

        fs::write(&path, format!("{}{KEY}", chain())).unwrap();
        let version = stat();
        let reply = read(method, &version);
        assert_eq!(code(&reply), "file_refused", "{method}");
        assert!(!reply.to_string().contains("BEGIN"), "{reply}");
    }
    let version = stat();
    assert_eq!(code(&read("pane.file.ticket", &version)), "file_refused");

    fs::write(&path, chain()).unwrap();
    let version = stat();
    assert_eq!(code(&read("pane.file.ticket", &version)), "ticket_refused");
}

#[test]
fn two_hundred_named_pems_are_listed_within_the_budget() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    // As large as they may be, so that reading all of them takes real time.
    let large = |last: &str| {
        let chain = chain();
        let filler = "x".repeat(63) + "\n";
        let lines = (1024 * 1024 - chain.len() - KEY.len()) / filler.len();
        format!("{chain}{}{last}", filler.repeat(lines))
    };
    let (certificates, with_key) = (large(""), large(KEY));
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
    eprintln!("{} of 100 reached", marks.len());
    // The newest rows come first, and none with a key is ever let through.
    assert!(marks.contains_key("c198.pem"), "{marks:?}");
    for name in marks.keys() {
        let index: usize = name[1..4].parse().unwrap();
        assert_eq!(index % 2, 0, "{name}");
    }
    let started = Instant::now();
    let reply = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":220,"named_files":true}),
    );
    assert_eq!(reply["result"]["type"], "pane_read");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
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
        assert!(!watched.was_read(), "{method}");
    }
    // Where the pane named it, it is read and opens.
    let reply = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":marks["chain.pem"]}),
    );
    assert_eq!(result(&reply)["file"]["name"], "chain.pem");
    assert!(watched.was_read());
}
