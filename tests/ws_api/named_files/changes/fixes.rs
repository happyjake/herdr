use super::*;
use std::os::unix::fs::MetadataExt as _;

fn index_snapshot(root: &Path) -> (Vec<u8>, u64, std::time::SystemTime) {
    let path = root.join(".git/index");
    let stat = path.metadata().unwrap();
    (
        fs::read(path).unwrap(),
        stat.ino(),
        stat.modified().unwrap(),
    )
}

fn touch(path: &Path, seconds: u64) {
    fs::File::open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
        .unwrap();
}

fn count(fixture: &NamedFileServer, pane: &str) -> Value {
    until(|| {
        let reply = fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
        let result = &reply["result"];
        assert_eq!(result["type"], "pane_changes", "{reply}");
        (result["partial"] == false).then(|| result.clone())
    })
}

fn hunks(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = fixture.request("pane.change.hunks", json!({"pane_id":pane,"id":id}));
        let result = &reply["result"];
        assert_eq!(result["type"], "pane_change_hunks", "{reply}");
        (result["pending"] != true).then(|| result.clone())
    })
}

#[test]
fn change_review_touched_entries_never_write_the_index_or_change_the_list() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    for method in ["count", "list", "patch", "hunks"] {
        let fixture = &stand_in.fixture;
        let (root, pane) = stand_in.checkout(method);
        for (path, contents) in [
            ("clean.txt", b"clean\n".as_slice()),
            ("clean.dat", b"clean\0binary"),
            ("staged.txt", b"before staging\n"),
        ] {
            fs::write(root.join(path), contents).unwrap();
        }
        commit(&root);
        fs::write(root.join("base.txt"), "real edit\n").unwrap();
        fs::write(root.join("staged.txt"), "staged edit\n").unwrap();
        git(&root, &["add", "--", "staged.txt"]);

        let previous = matches!(method, "patch" | "hunks").then(|| listed(fixture, &pane));
        let trace = root.join(".git/trace-index.jsonl");
        fs::write(root.join(".git/trace-index"), "").unwrap();
        for path in ["clean.txt", "clean.dat", "staged.txt"] {
            touch(&root.join(path), 1_700_000_000);
        }
        let before = index_snapshot(&root);
        let answer = match method {
            "count" => count(fixture, &pane),
            "list" => listed(fixture, &pane),
            "patch" => {
                let row = file(previous.as_ref().unwrap(), "staged.txt");
                let answer = open(fixture, &pane, &row["id"])["result"].clone();
                assert_eq!(answer["hash"], row["hash"], "{answer}");
                assert!(answer["patch"].as_str().unwrap().contains("+staged edit\n"));
                answer
            }
            "hunks" => {
                let row = file(previous.as_ref().unwrap(), "staged.txt");
                let answer = hunks(fixture, &pane, &row["id"]);
                assert_eq!(answer["hash"], row["hash"], "{answer}");
                assert_eq!(answer["total"], 1);
                answer
            }
            _ => unreachable!(),
        };
        let after = index_snapshot(&root);
        assert!(after.0 == before.0, "{method} changed index bytes");
        assert_eq!(after.1, before.1, "{method} replaced the index");
        assert_eq!(after.2, before.2, "{method} changed the index mtime");
        assert!(!root.join(".git/index.lock").exists(), "{method}");
        let events = fs::read_to_string(trace).unwrap();
        assert!(
            !events.contains("do_write_index"),
            "{method} wrote the index"
        );
        if matches!(method, "count" | "list") {
            assert_eq!(answer["total"], 2, "{method}: {answer}");
        }
        if method == "list" {
            let rows = answer["files"].as_array().unwrap();
            assert_eq!(
                rows.iter()
                    .map(|row| row["path"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["base.txt", "staged.txt"]
            );
            assert!(file(&answer, "staged.txt")["hash"].is_string());
        }
    }
}
