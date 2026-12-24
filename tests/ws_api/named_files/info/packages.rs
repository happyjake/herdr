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
        ("app.ipa", "ipa", "ipa/no-profile.ipa"),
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
