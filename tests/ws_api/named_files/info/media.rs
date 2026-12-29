use super::*;

/// A sample of one format and the info it must give.
fn sample(format: &str, name: &str) -> (Vec<u8>, Value) {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/file-info")
        .join(format);
    let expected = fs::read(folder.join(format!("{name}.json"))).unwrap();
    (
        fs::read(folder.join(name)).unwrap(),
        serde_json::from_slice(&expected).unwrap(),
    )
}

#[test]
fn videos_and_sound_files_name_their_format_and_give_their_facts() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("mp4", "turn.mp4", "video"),
        ("webm", "picture-and-sound.webm", "video"),
        ("mp3", "tagged.mp3", "audio"),
        ("wav", "stereo.wav", "audio"),
        ("ogg", "voice.opus", "audio"),
        ("flac", "stereo.flac", "audio"),
    ];
    for (format, name, _) in files {
        fs::write(fixture.home.join(name), sample(format, name).0).unwrap();
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(_, name, _)| name));
    for (format, name, kind) in files {
        let id = &marks[name];
        let open = |accept: Option<Value>| {
            let mut params = json!({"pane_id":pane,"file_id":id,"preview":2});
            if let Some(accept) = accept {
                params["accept"] = accept;
            }
            result(&fixture.request("pane.file.open", params))["file"].clone()
        };
        let named = open(Some(json!(["info"])));
        assert_eq!(named["kind"], kind, "{name}: {named}");
        assert_eq!(named["format"], format, "{name}");
        assert_eq!(named["info_first"], Value::Null, "{name}");
        // A client that asks for no info gets the reply it always got.
        let plain = open(None);
        assert_eq!(plain["kind"], kind, "{name}");
        assert_eq!(plain["format"], Value::Null, "{name}");

        let version = named["version"].as_str().unwrap();
        let info = fixture.request("pane.file.info", info_params(&pane, id, version));
        let mut expected = sample(format, name).1;
        expected["type"] = "pane_file_info".into();
        assert_eq!(info["result"], expected, "{name}");
        assert!(expected["media"]["sound"].is_boolean(), "{name}");
    }
}
