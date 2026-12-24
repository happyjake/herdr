//! What an open of a disk image costs.

use super::*;

#[cfg(debug_assertions)]
#[test]
fn named_file_open_of_a_disk_image_starts_no_helper() {
    use dmg_fixture::{file, folder, hfs, Image};

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    // So much of it that a helper that lists it cannot be missed.
    let record = file(2, &"n".repeat(200), 20, 1, 0);
    let mut leaves = vec![(2, vec![folder(1, "Disk", 2)])];
    leaves.extend((3..=600).map(|next| (next, vec![record.clone(); 45])));
    leaves.push((0, Vec::new()));
    let long = Image::raw_first().raw("disk", &hfs(&leaves)).finish();
    let real = |name: &str| {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/dmg");
        fs::read(folder.join(name)).unwrap()
    };
    let packed = real("apfs-zlib.dmg");
    let files: &[(&str, &[u8], &str)] = &[
        ("long.dmg", &long, "archive"),
        ("packed.dmg", &packed, "archive"),
        ("locked.dmg", &real("encrypted.dmg"), "archive"),
        ("stopped.dmg", &packed[..packed.len() - 512], "other"),
        ("notes.dmg", b"x = 1\n", "text"),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|file| file.0).collect();
    let marks = listed_here(&fixture, &pane, &names);
    let ws_addr = fixture.server.as_ref().unwrap().ws_addr;
    let ask = |method: &'static str, params: Value| {
        let mut ws = WsClient::connect(ws_addr, TEST_TOKEN);
        let reply = raw_reply(&mut ws, method, params);
        // Time for one that the request would leave behind.
        thread::sleep(Duration::from_millis(300));
        serde_json::from_str::<Value>(&reply).unwrap()
    };
    for (name, _, kind) in files {
        let params = json!({
            "pane_id":pane, "file_id":marks[*name], "preview":2, "accept":["info", "entries"],
        });
        let reply = thread::scope(|scope| {
            let request = scope.spawn(|| ask("pane.file.open", params));
            while !request.is_finished() {
                assert_eq!(helpers(&fixture), [0_u32; 0], "{name}");
            }
            request.join().unwrap()
        });
        assert_eq!(result(&reply)["file"]["kind"], *kind, "{name}");
    }

    // Its listing does start one, and that one is seen.
    let id = &marks["long.dmg"];
    let params = info_params(&pane, id, &version(&fixture, &pane, id));
    thread::scope(|scope| {
        let request = scope.spawn(|| ask("pane.file.entries", params));
        wait_for_helpers(&fixture, 1);
        let reply = request.join().unwrap();
        assert_eq!(reply["result"]["container"], "dmg", "{reply}");
    });
}
