use super::*;

/// The samples of one format whose info is known, by name.
fn samples(format: &str) -> Vec<(String, Vec<u8>, Value)> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/file-info")
        .join(format);
    let mut found: Vec<_> = fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|end| end != "json"))
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            let expected = fs::read(folder.join(format!("{name}.json"))).ok()?;
            Some((
                name,
                fs::read(&path).unwrap(),
                serde_json::from_slice(&expected).unwrap(),
            ))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

#[test]
fn videos_and_sound_files_name_their_format_and_give_their_facts() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    for (format, kinds) in [
        ("mp4", &["video", "audio"][..]),
        ("webm", &["video", "audio"]),
        ("mp3", &["audio"]),
        ("wav", &["audio"]),
        ("ogg", &["audio"]),
        ("flac", &["audio"]),
    ] {
        let (name, bytes, expected) = samples(format).swap_remove(0);
        fs::write(fixture.home.join(&name), bytes).unwrap();
        let id = &listed_here(&fixture, &pane, &[&name])[&name];

        let open = |params: Value| {
            let mut asked = json!({"pane_id":pane,"file_id":id,"preview":2});
            asked
                .as_object_mut()
                .unwrap()
                .extend(params.as_object().unwrap().clone());
            result(&fixture.request("pane.file.open", asked))["file"].clone()
        };
        let named = open(json!({"accept":["info"]}));
        assert!(
            kinds.contains(&named["kind"].as_str().unwrap()),
            "{name}: {named}"
        );
        assert_eq!(named["format"], format, "{name}");
        assert_eq!(named["info_first"], Value::Null, "{name}");
        // A client that asks for no info gets the reply it always got.
        let plain = open(json!({}));
        assert_eq!(plain["format"], Value::Null, "{name}");
        assert_eq!(plain["kind"], named["kind"], "{name}");

        let info = fixture.request(
            "pane.file.info",
            info_params(&pane, id, &version(&fixture, &pane, id)),
        );
        let info = result(&info);
        assert_eq!(info["format"], format, "{name}");
        assert_eq!(info["media"], expected["media"], "{name}");
        assert!(info["media"]["sound"].is_boolean(), "{name}");
        assert_eq!(info["parts"], expected["parts"], "{name}");
    }
}
