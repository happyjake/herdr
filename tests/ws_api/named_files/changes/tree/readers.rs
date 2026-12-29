use super::super::checkouts::move_pane;
use super::*;
use crate::named_files::open::preview_kinds::fixtures;

#[test]
fn tree_readers_recheck_untracked_files_after_a_link_swap() {
    check_readers(true);
}

#[test]
fn tree_readers_recheck_flat_files_after_moving() {
    check_readers(false);
}

fn check_readers(in_checkout: bool) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let dir = fixture.home.join("source");
    if in_checkout {
        repo(&dir, "main");
    } else {
        fs::create_dir(&dir).unwrap();
    }
    let mut archive = Vec::new();
    fixtures::tar_entry(&mut archive, b"entry.txt", b'0', b"inside");
    archive.extend([0; 1024]);
    fs::write(dir.join("bundle.tar"), archive).unwrap();
    fs::write(
        dir.join("still.png"),
        include_bytes!("../../fixtures/interlaced.png"),
    )
    .unwrap();
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/macho/unsigned"),
        dir.join("tool"),
    )
    .unwrap();
    let pane = fixture.pane_at(&dir);
    let (listing, key) = if in_checkout {
        (
            level(&fixture, json!({"pane_id":pane,"all_files":true})),
            "entries",
        )
    } else {
        (root_level(&fixture, &pane), "files")
    };
    let target = |name: &str| {
        let row = listing[key]
            .as_array()
            .unwrap_or_else(|| panic!("{listing}"))
            .iter()
            .find(|row| row["name"] == name)
            .unwrap();
        let id = &row["id"];
        let stat = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
        assert_eq!(stat["result"]["type"], "pane_file_stat", "{stat}");
        json!({"pane_id":pane,"file_id":id,"version":stat["result"]["version"]})
    };
    let tool = target("tool");
    let bundle = target("bundle.tar");
    let image = target("still.png");
    let plain = json!({"pane_id":pane,"file_id":tool["file_id"]});
    let mut range = tool.clone();
    range["offset"] = 0.into();
    let entries = fixture.request("pane.file.entries", bundle.clone());
    let child = &entries["result"]["entries"][0]["id"];
    assert!(child.is_string(), "{entries}");
    let issued = fixture.request("pane.file.ticket", image.clone());
    let token = &issued["result"]["ticket"];
    assert!(token.is_string(), "{issued}");
    let requests = [
        ("pane.file.stat", plain.clone()),
        ("pane.file.open", plain),
        ("pane.file.chunk", range.clone()),
        ("pane.file.bytes", range),
        ("pane.file.info", tool),
        ("pane.file.entries", bundle),
        ("pane.file.open", json!({"pane_id":pane,"file_id":child})),
        (
            "pane.file.ticket",
            json!({"pane_id":pane,"file_id":image["file_id"],"ticket":token}),
        ),
    ];
    for (method, params) in &requests {
        let reply = fixture.request(method, params.clone());
        assert!(reply.get("result").is_some(), "{method} {reply}");
    }
    if in_checkout {
        for name in ["tool", "bundle.tar", "still.png"] {
            let original = fixture.home.join(name);
            fs::rename(dir.join(name), &original).unwrap();
            symlink(original, dir.join(name)).unwrap();
        }
    } else {
        move_pane(&fixture, &pane, &fixture.home);
    }
    for (method, params) in requests.into_iter().chain([("pane.file.ticket", image)]) {
        let reply = fixture.request(method, params);
        assert_eq!(reply["error"]["code"], "file_refused", "{method} {reply}");
    }
    let drop = fixture.request("pane.file.ticket.drop", json!({"ticket":token}));
    assert_eq!(drop["result"]["type"], "ok");
}
