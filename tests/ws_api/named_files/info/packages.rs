use super::*;

fn package(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    fs::read(folder.join(name)).unwrap()
}

#[test]
fn named_packages_are_archives_with_an_info() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let packages = [
        ("app.apk", "apk", "apk/release.apk"),
        ("app.ipa", "ipa", "ipa/development.ipa"),
        ("App.JAR", "jar", "jar/answer.jar"),
    ];
    for (name, _, from) in packages {
        fs::write(fixture.home.join(name), package(from)).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &packages.map(|(name, ..)| name));
    for (name, format, from) in packages {
        let id = &marks[name];
        let open = |accept: Value| {
            let params = json!({"pane_id":pane,"file_id":id,"preview":2,"accept":accept});
            result(&fixture.request("pane.file.open", params)).clone()
        };
        let both = open(json!(["info", "entries"]));
        assert_eq!(both["file"]["kind"], "archive", "{name}");
        assert_eq!(both["file"]["format"], format, "{name}");
        assert_eq!(both["listing"], "open", "{name}");
        let entries = open(json!(["entries"]));
        assert_eq!(entries["file"]["kind"], "archive", "{name}");
        assert_eq!(entries["file"]["format"], Value::Null, "{name}");
        assert_eq!(entries["listing"], "open", "{name}");
        let info = open(json!(["info"]));
        assert_eq!(info["file"]["kind"], "other", "{name}");
        assert_eq!(info["file"]["format"], format, "{name}");

        let params = info_params(&pane, id, both["file"]["version"].as_str().unwrap());
        let info = fixture.request("pane.file.info", params.clone());
        let mut expected: Value =
            serde_json::from_slice(&package(&format!("{from}.json"))).unwrap();
        expected["type"] = "pane_file_info".into();
        assert_eq!(info["result"], expected, "{name}");

        // The row leads to a listing of as many entries as it says.
        let rows = info["result"]["parts"][0]["rows"].as_array().unwrap();
        let contents = rows.iter().find(|row| row["to"] == "@entries").unwrap();
        let listing = fixture.request("pane.file.entries", params);
        let total = &listing["result"]["total"];
        assert_eq!(contents["value"], format!("{total} entries"), "{name}");
    }
}

#[test]
fn named_zips_that_are_no_package_promise_no_info() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let apk = package("apk/unsigned.apk");
    let truncated = package("apk/refused/truncated.apk");
    // The index is whole, and an entry of it does not start where it says.
    let mut torn = apk.clone();
    let second = torn[4..]
        .windows(4)
        .position(|at| at == b"PK\x03\x04")
        .unwrap()
        + 4;
    torn[second] = 0;
    let files: [(&str, &[u8], &str, &str); 5] = [
        (
            "words.apk",
            &fixtures::zip(&[b"entry"], 0),
            "archive",
            "info_unavailable",
        ),
        ("words.jar", &apk, "archive", "info_unavailable"),
        ("words.ipa", &apk, "archive", "info_unavailable"),
        ("truncated.apk", &truncated, "other", "info_malformed"),
        ("torn.apk", &torn, "other", "info_malformed"),
    ];
    for (name, bytes, ..) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, ..)| name));
    for (name, _, kind, refusal) in files {
        let id = &marks[name];
        let open = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info","entries"]}),
        );
        let file = &result(&open)["file"];
        assert_eq!(file["kind"], kind, "{name}");
        assert_eq!(file["format"], Value::Null, "{name}");
        let params = info_params(&pane, id, file["version"].as_str().unwrap());
        let listing = fixture.request("pane.file.entries", params.clone());
        assert_eq!(listing["result"].is_object(), kind == "archive", "{name}");
        assert_eq!(
            code(&fixture.request("pane.file.info", params)),
            refusal,
            "{name}"
        );
    }
}

/// The entry that makes a package can be anywhere in its index.
#[test]
fn a_package_is_found_by_an_entry_late_in_its_index() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names: Vec<_> = (0..3000).map(|at| format!("res/{at:04}.png")).collect();
    let mut names: Vec<_> = names.iter().map(|name| name.as_bytes()).collect();
    names.push(b"AndroidManifest.xml");
    fs::write(fixture.home.join("large.apk"), fixtures::zip(&names, 0)).unwrap();
    let marks = listed_here(&fixture, &pane, &["large.apk"]);
    for (accept, kind) in [
        (json!(["info", "entries"]), "archive"),
        (json!(["info"]), "other"),
    ] {
        let params =
            json!({"pane_id":pane,"file_id":marks["large.apk"],"preview":2,"accept":accept});
        let open = fixture.request("pane.file.open", params);
        assert_eq!(result(&open)["file"]["kind"], kind);
        assert_eq!(result(&open)["file"]["format"], "apk");
    }
}

const APP_ID: &[u8] =
    b"<plist><dict><key>CFBundleIdentifier</key><string>app.id</string></dict></plist>";

/// Ask for a file's info until the server has read its own rules again.
fn settled_info(fixture: &NamedFileServer, params: &Value) -> Value {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let reply = fixture.request("pane.file.info", params.clone());
        if reply["error"]["code"] != "file_refused" {
            return reply;
        }
        assert!(Instant::now() < deadline, "{reply}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// The secret rules lock an entry in the archive's listing, and nothing of a
/// locked entry shows in the info either.
#[test]
fn a_package_tells_nothing_of_a_locked_entry() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let app = |name: &str, list: &[u8]| {
        let list_name = format!("Payload/{name}.app/Info.plist");
        super::super::entries::zip(&[(&list_name, Some(list))])
    };
    let files = [
        ("open.ipa", app("Answer", APP_ID)),
        ("locked.ipa", app("Secret", APP_ID)),
        // Why it does not read is something of the entry too.
        ("damaged.ipa", app("Answer", b"words")),
        ("locked-damaged.ipa", app("Secret", b"words")),
    ];
    let contents = files.each_ref().map(|(name, app)| (*name, Some(&app[..])));
    let outer = super::super::entries::zip(&contents);
    fs::write(fixture.home.join("outer.zip"), outer).unwrap();
    let mut names = vec!["outer.zip"];
    for (name, bytes) in &files {
        fs::write(fixture.home.join(name), bytes).unwrap();
        names.push(name);
    }
    let marks = listed_here(&fixture, &pane, &names);
    let ask = |name: &str| {
        let id = &marks[name];
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        (fixture.request("pane.file.info", params.clone()), params)
    };
    let (open, _) = ask("open.ipa");
    assert_eq!(open["result"]["parts"][0]["rows"][0]["value"], "app.id");
    assert_eq!(code(&ask("damaged.ipa").0), "info_malformed");
    assert_eq!(code(&ask("locked-damaged.ipa").0), "info_unavailable");
    let (locked, params) = ask("locked.ipa");
    assert_eq!(code(&locked), "info_unavailable");
    assert!(!locked.to_string().contains("app.id"), "{locked}");

    // Nor when the package is itself an entry of an archive.
    let id = &marks["outer.zip"];
    let outer = info_params(&pane, id, &version(&fixture, &pane, id));
    let listing = fixture.request("pane.file.entries", outer.clone());
    for entry in listing["result"]["entries"].as_array().unwrap() {
        let mut inside = outer.clone();
        inside["file_id"] = entry["id"].clone();
        let inside = fixture.request("pane.file.info", inside);
        let whole = ask(entry["name"].as_str().unwrap()).0;
        assert_eq!(inside["result"], whole["result"], "{entry}");
        assert_eq!(inside["error"], whole["error"], "{entry}");
    }
    assert_eq!(listing["result"]["entries"].as_array().unwrap().len(), 4);

    // The archive still lists, and shows the lock.
    let top = fixture.request("pane.file.entries", params.clone());
    let mut inside = params;
    inside["dir"] = top["result"]["entries"][0]["id"].clone();
    let payload = fixture.request("pane.file.entries", inside);
    let folder = &payload["result"]["entries"][0];
    assert_eq!(folder["name"], "Secret.app");
    assert_eq!(folder["secret"], true);

    // The command has no rules to judge by.
    let output = std::process::Command::new(named_file_server_executable())
        .args(["file", "info", "--json"])
        .arg(fixture.home.join("locked.ipa"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let told: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(told["parts"], open["result"]["parts"]);
}

#[test]
fn a_pattern_locks_an_info_that_was_already_answered() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("one.apk", "apk/release.apk"),
        ("old.apk", "apk/old-signature.apk"),
        ("one.jar", "jar/answer.jar"),
        ("one.ipa", "ipa/development.ipa"),
    ];
    for (name, from) in files {
        fs::write(fixture.home.join(name), package(from)).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, _)| name));
    let params = files.map(|(name, _)| {
        let id = &marks[name];
        info_params(&pane, id, &version(&fixture, &pane, id))
    });
    let first = params
        .each_ref()
        .map(|params| fixture.request("pane.file.info", params.clone()));
    for reply in &first {
        assert_eq!(reply["result"]["type"], "pane_file_info", "{reply}");
    }
    for (pattern, locked) in [
        ("AndroidManifest.xml", [true, true, false, false]),
        ("arm64-v8a", [true, true, false, false]),
        ("libanswer.so", [true, true, false, false]),
        // The newer signature is no entry, and its signer is the one told.
        ("*.EC", [false, true, false, false]),
        ("META-INF", [false, true, true, false]),
        ("embedded.mobileprovision", [false, false, false, true]),
        // An extension's own profile tells nothing here.
        ("Words.appex", [false, false, false, false]),
        ("resources.arsc", [false, false, false, false]),
    ] {
        fixture.reload(&format!("extra_secrets = [\"{pattern}\"]\n"));
        for (at, params) in params.iter().enumerate() {
            let reply = settled_info(&fixture, params);
            if locked[at] {
                assert_eq!(code(&reply), "info_unavailable", "{pattern} {at}");
            } else {
                assert_eq!(reply["result"], first[at]["result"], "{pattern} {at}");
            }
        }
    }
    // Every info was kept through all of this: only the judgement changed.
    fixture.reload("extra_secrets = []\n");
    for (params, first) in params.iter().zip(&first) {
        assert_eq!(settled_info(&fixture, params)["result"], first["result"]);
    }
    let read = info_events(&fixture)
        .iter()
        .filter(|event| event["outcome"] == "ok")
        .count();
    assert_eq!(read, files.len());
}
