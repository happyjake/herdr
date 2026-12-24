use super::*;

fn hunks_reply(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    fixture.request("pane.change.hunks", json!({"pane_id":pane,"id":id}))
}

fn hunks(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = hunks_reply(fixture, pane, id);
        assert_eq!(reply["result"]["type"], "pane_change_hunks", "{reply}");
        let result = &reply["result"];
        (result["pending"] != true).then(|| result.clone())
    })
}

fn oracle(root: &Path, base: &str, paths: &[&str]) -> (Vec<Value>, usize) {
    let output = git_command(root)
        .args([
            "--literal-pathspecs",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=none",
            "-M",
            "-U0",
            base,
            "--",
        ])
        .args(paths)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    fn range(word: &str) -> (u64, u64) {
        let (start, count) = word[1..].split_once(',').unwrap_or((&word[1..], "1"));
        (start.parse().unwrap(), count.parse().unwrap())
    }

    let mut expected = Vec::new();
    let mut removed_bytes = 0;
    let records: Vec<_> = output
        .stdout
        .split_inclusive(|&byte| byte == b'\n')
        .collect();
    for (index, line) in records.iter().enumerate() {
        let Some(header) = line.strip_prefix(b"@@ ") else {
            continue;
        };
        let mut ranges = std::str::from_utf8(header.split(|&b| b == b'@').next().unwrap())
            .unwrap()
            .split_ascii_whitespace();
        let (old_start, old_lines) = range(ranges.next().unwrap());
        let (new_start, new_lines) = range(ranges.next().unwrap());
        let mut hunk = json!({
            "old_start":old_start,"old_lines":old_lines,
            "new_start":new_start,"new_lines":new_lines,
        });
        let mut removed = Vec::new();
        let mut last = 0;
        for line in &records[index + 1..] {
            match line[0] {
                b'-' => removed.extend_from_slice(&line[1..]),
                b'+' => {}
                b'\\' if last == b'-' => {
                    hunk["old_no_newline"] = true.into();
                    assert_eq!(removed.pop(), Some(b'\n'));
                }
                b'\\' if last == b'+' => hunk["new_no_newline"] = true.into(),
                _ => break,
            }
            last = line[0];
        }
        if old_lines > 0 {
            hunk["removed"] = String::from_utf8_lossy(&removed).into_owned().into();
        }
        removed_bytes += removed.len();
        expected.push(hunk);
    }
    (expected, removed_bytes)
}

/// Whether git compares `path` as binary: it then counts no lines. A patch
/// does not say so when the mode alone changed.
fn binary_to_git(root: &Path, base: &str, path: &str) -> bool {
    let counts = git(root, &["diff", "--numstat", base, "--", path]);
    match counts.split('\t').next().unwrap() {
        "-" => true,
        "0" => false,
        _ => panic!("unexpected counts for {path}: {counts:?}"),
    }
}

#[test]
fn hunks_for_changed_links_do_not_mark_the_target_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("second.txt"), "second target\n").unwrap();
    let link = root.join("link.txt");
    std::os::unix::fs::symlink("base.txt", &link).unwrap();
    commit(&root);
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("second.txt", &link).unwrap();
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let row = file(&report, "link.txt");
    let answer = hunks(&fixture, &pane, &row["id"]);
    assert_eq!(answer["hash"], row["hash"], "{answer}");
    assert!(answer.get("hunks").is_none(), "{answer}");
    assert!(answer.get("version").is_none(), "{answer}");
    assert_eq!(answer["total"], 0, "{answer}");
}

#[test]
fn hunks_for_an_untracked_link_do_not_mark_the_target_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    std::os::unix::fs::symlink("base.txt", root.join("link.txt")).unwrap();
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let row = file(&report, "link.txt");
    let answer = hunks(&fixture, &pane, &row["id"]);
    assert_eq!(answer["hash"], row["hash"], "{answer}");
    assert!(answer.get("hunks").is_none(), "{answer}");
    assert!(answer.get("version").is_none(), "{answer}");
    assert!(answer.get("whole").is_none(), "{answer}");
    assert_eq!(answer["total"], 0, "{answer}");
}

#[test]
fn hunks_for_an_unchanged_binary_rename_report_binary() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.bin"), b"data\0bytes").unwrap();
    commit(&root);
    git(&root, &["mv", "base.bin", "renamed.bin"]);
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let row = file(&report, "renamed.bin");
    assert_eq!(row["binary"], true, "{row}");
    let answer = hunks(&fixture, &pane, &row["id"]);
    assert_eq!(answer["kind"], "renamed", "{answer}");
    assert_eq!(answer["binary"], true, "{answer}");
    assert!(answer.get("hunks").is_none(), "{answer}");
}

#[test]
fn slow_hunks_are_delivered_for_a_checkout_with_many_loose_refs() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("many-refs");
    let head = git(&root, &["rev-parse", "HEAD"]);
    for index in 0..520 {
        fs::write(root.join(format!(".git/refs/heads/ref-{index}")), &head).unwrap();
    }
    let report = listed(&stand_in.fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    let stall = root.join(".git/stall-hunks-retry");
    fs::write(&stall, "").unwrap();
    assert_eq!(
        hunks_reply(&stand_in.fixture, &pane, id)["result"]["pending"],
        true
    );
    let child = stand_in.child_matching(0, |line| line.contains(" -U0 "));
    let before = stand_in.calls().lines().count();
    fs::remove_file(&stall).unwrap();
    until(|| (!alive(child)).then_some(()));
    let answer = hunks(&stand_in.fixture, &pane, id);
    assert_eq!(answer["total"], 1, "{answer}");
    assert!(!stand_in
        .calls()
        .lines()
        .skip(before)
        .any(|line| line.contains(" -U0 ")));
}

#[test]
fn change_review_hunks_match_git_zero_context() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let dependency = fixture.home.join("dependency");
    repo(&root, "main");
    repo(&dependency, "main");
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            dependency.to_str().unwrap(),
            "module",
        ],
    );
    let cases = [
        (
            "edit.txt",
            "first\noriginal\nlast\n",
            "first\nreplacement\nlast\n",
        ),
        ("first.txt", "first\nsecond\n", "changed\nsecond\n"),
        ("last.txt", "first\nlast\n", "first\nchanged\n"),
        ("top.txt", "remove\nkeep\n", "keep\n"),
        ("end.txt", "keep\nremove\n", "keep\n"),
        ("add.txt", "keep\n", "added\nkeep\n"),
        ("no-end.txt", "keep\nold", "keep\nnew"),
        ("add-end.txt", "same", "same\n"),
        ("remove-end.txt", "same\n", "same"),
        ("branch.txt", "on the base\n", "committed on topic\n"),
        (
            "staged.txt",
            "before stage\n",
            "only in the index and working file\n",
        ),
    ];
    for (path, before, _) in cases {
        fs::write(root.join(path), before).unwrap();
    }
    let rename: String = (0..30).map(|n| format!("keep this line {n}\n")).collect();
    fs::write(root.join("before.txt"), &rename).unwrap();
    fs::write(root.join("deleted.txt"), "deleted\n").unwrap();
    fs::write(root.join("binary.dat"), b"before\0binary").unwrap();
    fs::write(root.join("mode.dat"), b"same\0binary").unwrap();
    fs::write(root.join("mode.txt"), "same text\n").unwrap();
    commit(&root);

    git(&root, &["switch", "-qc", "topic"]);
    fs::write(root.join("branch.txt"), cases[9].2).unwrap();
    commit(&root);
    git(&root, &["switch", "-q", "main"]);
    fs::write(root.join("default-only.txt"), "ahead of merge base\n").unwrap();
    commit(&root);
    git(&root, &["switch", "-q", "topic"]);
    let base = git(&root, &["merge-base", "HEAD", "main"]);
    assert_ne!(base, git(&root, &["rev-parse", "main"]));

    for (path, _, after) in cases {
        fs::write(root.join(path), after).unwrap();
    }
    git(&root, &["add", "staged.txt"]);
    git(&root, &["mv", "before.txt", "after.txt"]);
    fs::write(
        root.join("after.txt"),
        rename.replace("line 12", "line changed"),
    )
    .unwrap();
    fs::write(root.join("tracked-new.txt"), "tracked\n").unwrap();
    git(&root, &["add", "tracked-new.txt"]);
    fs::write(root.join("untracked.txt"), "untracked\n").unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();
    fs::write(root.join("binary.dat"), b"after\0binary").unwrap();
    for path in ["mode.dat", "mode.txt"] {
        fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let module = root.join("module");
    fs::write(module.join("base.txt"), "new submodule commit\n").unwrap();
    git(
        &module,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qam",
            "snapshot",
        ],
    );
    git(&root, &["config", "diff.external", "false"]);

    let pane = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    assert_eq!(list["total"], cases.len() + 8, "{list}");
    assert!(!list.to_string().contains("default-only.txt"));
    for (path, from) in cases
        .into_iter()
        .map(|(path, _, _)| (path, None))
        .chain([("after.txt", Some("before.txt"))])
    {
        let paths: Vec<_> = from.into_iter().chain([path]).collect();
        let (expected, bytes) = oracle(&root, base.trim(), &paths);
        assert!(!expected.is_empty(), "{path}");
        let row = file(&list, path);
        let result = hunks(&fixture, &pane, &row["id"]);
        assert_eq!(result["id"], row["id"], "{path}");
        assert_eq!(result["path"], path);
        assert_eq!(result["kind"], row["kind"], "{path}");
        assert_eq!(result["from"].as_str(), from, "{path}");
        assert_eq!(result["hunks"], json!(expected), "{path}");
        assert_eq!(result["total"], expected.len(), "{path}");
        assert_eq!(result["removed_bytes"], bytes, "{path}");
        assert_eq!(result["truncated"], false, "{path}");
        assert!(result["version"].is_string(), "{path}");
        assert_eq!(result["hash"], row["hash"], "{path}");
        assert_eq!(
            result["hash"],
            open(&fixture, &pane, &row["id"])["result"]["hash"],
            "{path}"
        );
    }
    for (path, kind) in [
        ("tracked-new.txt", "new"),
        ("untracked.txt", "new"),
        ("deleted.txt", "deleted"),
    ] {
        let result = hunks(&fixture, &pane, &file(&list, path)["id"]);
        assert_eq!(result["kind"], kind, "{path}");
        assert_eq!(result["whole"], true, "{path}");
        assert_eq!(result["hunks"], json!([]), "{path}");
        assert_eq!(result["total"], 0, "{path}");
        assert_eq!(result["removed_bytes"], 0, "{path}");
        assert_eq!(result["truncated"], false, "{path}");
        assert_eq!(result.get("version").is_some(), kind == "new", "{path}");
    }
    for (path, binary) in [
        ("binary.dat", true),
        ("mode.dat", true),
        ("mode.txt", false),
    ] {
        assert_eq!(binary_to_git(&root, base.trim(), path), binary, "{path}");
        let (expected, _) = oracle(&root, base.trim(), &[path]);
        assert!(expected.is_empty(), "{path}: {expected:?}");
        let row = file(&list, path);
        let result = hunks(&fixture, &pane, &row["id"]);
        for reply in [row, &result] {
            assert_eq!(reply["binary"] == true, binary, "{path}: {reply}");
            assert_eq!(reply["kind"], "edited", "{path}: {reply}");
        }
        let marks = (!binary).then(|| json!(expected));
        assert_eq!(result.get("hunks"), marks.as_ref(), "{path}: {result}");
        assert!(row["hash"].is_string(), "{path}: {row}");
        assert_eq!(result["hash"], row["hash"], "{path}");
        assert_eq!(
            open(&fixture, &pane, &row["id"])["result"]["hash"],
            row["hash"],
            "{path}"
        );
    }
    let row = file(&list, "module");
    assert!(row.get("hash").is_none());
    let submodule = hunks(&fixture, &pane, &row["id"]);
    let patch = open(&fixture, &pane, &row["id"]);
    assert_eq!(submodule["kind"], "submodule");
    assert!(submodule.get("hunks").is_none());
    for side in ["from_commit", "to_commit"] {
        assert!(submodule[side].is_string(), "{submodule}");
        assert_eq!(submodule[side], patch["result"][side]);
    }
}

#[test]
fn change_review_hashes_agree_move_and_survive_restart() {
    let _lock = test_lock();
    let storage = ExternalDir(unique_test_dir());
    let root = storage.0.join("checkout");
    repo(&root, "main");
    fs::write(root.join("binary.dat"), b"before\0binary").unwrap();
    fs::write(root.join("deleted.txt"), "deleted\n").unwrap();
    fs::write(root.join("normalized.txt"), "before\n").unwrap();
    fs::write(
        root.join(".gitattributes"),
        "normalized.txt text eol=crlf\n",
    )
    .unwrap();
    commit(&root);

    fs::write(root.join("base.txt"), "first change\n").unwrap();
    fs::write(root.join("binary.dat"), b"after\0binary").unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();
    fs::write(root.join("normalized.txt"), "after\r\n").unwrap();
    fs::write(root.join("untracked.txt"), "untracked\n").unwrap();
    fs::File::create(root.join("large.bin"))
        .unwrap()
        .set_len(9 * 1024 * 1024)
        .unwrap();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane_at(&root);
    let hashes = |fixture: &NamedFileServer, pane: &str, list: &Value| {
        let mut hashes = Vec::new();
        for path in [
            "base.txt",
            "binary.dat",
            "deleted.txt",
            "normalized.txt",
            "untracked.txt",
        ] {
            let row = file(list, path);
            let hash = row["hash"].as_str().expect(path);
            assert!(!hash.is_empty(), "{path}");
            assert_eq!(
                open(fixture, pane, &row["id"])["result"]["hash"],
                hash,
                "{path}"
            );
            assert_eq!(hunks(fixture, pane, &row["id"])["hash"], hash, "{path}");
            hashes.push(hash.to_owned());
        }
        assert!(file(list, "large.bin").get("hash").is_none());
        hashes
    };
    let original_list = listed(&fixture, &pane);
    let first = hashes(&fixture, &pane, &original_list);
    assert!(original_list["checkout"]["id"]
        .as_str()
        .unwrap()
        .starts_with("c_"));

    fs::write(root.join("base.txt"), "second change\nand another line\n").unwrap();
    fs::write(root.join("binary.dat"), b"different\0binary").unwrap();
    // This working-file rewrite leaves the Git change unaltered.
    fs::write(root.join("normalized.txt"), "after\n").unwrap();
    let changed = list_when(&fixture, &pane, |list| {
        file(list, "base.txt")["hash"] != first[0] && file(list, "binary.dat")["hash"] != first[1]
    });
    for (index, path) in [
        "base.txt",
        "binary.dat",
        "deleted.txt",
        "normalized.txt",
        "untracked.txt",
    ]
    .into_iter()
    .enumerate()
    {
        let row = file(&changed, path);
        until(|| {
            (open(&fixture, &pane, &row["id"])["result"]["hash"] == row["hash"]).then_some(())
        });
        until(|| (hunks(&fixture, &pane, &row["id"])["hash"] == row["hash"]).then_some(()));
        assert_eq!(row["hash"] == first[index], index > 1, "{path}");
    }
    let second = hashes(&fixture, &pane, &changed);

    // The pane is not made again: the state the first run saved holds it.
    let fixture = fixture.restart();
    let restarted = listed(&fixture, &pane);
    assert_eq!(restarted["checkout"]["id"], original_list["checkout"]["id"]);
    assert_eq!(hashes(&fixture, &pane, &restarted), second);
}

#[test]
fn change_review_hunk_caps_keep_true_counts_and_whole_ranges() {
    const HUNK_LIMIT: usize = 2_000;
    const TEXT_LIMIT: usize = 1_048_576;
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");

    let mut before = Vec::new();
    let mut after = String::new();
    for n in 0..HUNK_LIMIT + 3 {
        match n {
            0 => before.extend(vec![0xff; 400_000]),
            1 => before.extend(vec![b'x'; 700_000]),
            _ => before.extend(format!("old value {n}").as_bytes()),
        }
        before.extend(format!("\nunchanged separator {n}\n").as_bytes());
        after.push_str(&format!("new value {n}\nunchanged separator {n}\n"));
    }
    fs::write(root.join("many.txt"), before).unwrap();
    fs::write(root.join("exact.txt"), "x".repeat(TEXT_LIMIT)).unwrap();
    commit(&root);
    fs::write(root.join("many.txt"), after).unwrap();
    fs::write(root.join("exact.txt"), "new value\n").unwrap();

    let pane = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut read = |path| {
        let id = &file(&list, path)["id"];
        until(|| {
            let reply = ws.request(&request(
                "pane.change.hunks",
                json!({"pane_id":pane,"id":id}),
            ));
            let result = &reply["result"];
            assert_eq!(result["type"], "pane_change_hunks", "{reply}");
            (result["pending"] != true).then(|| result.clone())
        })
    };
    let (expected, bytes) = oracle(&root, "HEAD", &["many.txt"]);
    assert_eq!(expected.len(), HUNK_LIMIT + 3);
    assert!(bytes > TEXT_LIMIT);
    let result = read("many.txt");
    assert_eq!(result["total"], expected.len());
    assert_eq!(result["removed_bytes"], bytes);
    assert_eq!(result["truncated"], true);
    let kept = result["hunks"].as_array().unwrap();
    assert_eq!(kept.len(), HUNK_LIMIT);
    assert!(kept[0]["removed"].as_str().unwrap().len() > TEXT_LIMIT);
    assert!(kept[0]["removed"] == expected[0]["removed"]);
    for (index, (actual, git)) in kept.iter().zip(&expected).enumerate() {
        for range in ["old_start", "old_lines", "new_start", "new_lines"] {
            assert_eq!(actual[range], git[range], "hunk {index}");
        }
        if index > 0 {
            assert_eq!(actual["removed_cut"], true, "hunk {index}");
            assert!(actual.get("removed").is_none(), "hunk {index}");
        }
    }
    let exact = read("exact.txt");
    assert_eq!(exact["total"], 1);
    assert_eq!(exact["removed_bytes"], TEXT_LIMIT);
    assert_eq!(exact["truncated"], false);
    assert_eq!(exact["hunks"][0]["old_no_newline"], true);
    assert_eq!(
        exact["hunks"][0]["removed"].as_str().unwrap().len(),
        TEXT_LIMIT
    );
}

#[test]
fn change_review_save_after_git_prints_hunks_requires_a_retry() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    for (name, fails) in [("git-success", false), ("git-failure", true)] {
        let (root, pane) = stand_in.checkout(name);
        if fails {
            fs::write(root.join(".git/fail-completed-hunks"), "").unwrap();
        }
        save_during_hunks(&stand_in, &root, &pane);
    }
}

fn save_during_hunks(stand_in: &StandIn, root: &Path, pane: &str) {
    let fixture = &stand_in.fixture;
    let list = listed(fixture, pane);
    let id = &file(&list, "base.txt")["id"];
    let stall = root.join(".git/stall-hunks");
    let retry_stall = root.join(".git/stall-hunks-retry");
    let printed = root.join(".git/hunks-printed");
    fs::write(&stall, "").unwrap();
    fs::write(&retry_stall, "").unwrap();

    let offset = stand_in.calls().lines().count();
    let pending = json!({"type":"pane_change_hunks","id":id,"pending":true,"retry_ms":500});
    assert_eq!(hunks_reply(fixture, pane, id)["result"], pending);
    let child = stand_in.child_matching(offset, |line| line.contains(" -U0 "));
    until(|| printed.exists().then_some(()));
    assert!(alive(child));
    fs::write(
        root.join("base.txt"),
        "first saved line\nsecond saved line\n",
    )
    .unwrap();
    fs::remove_file(stall).unwrap();
    until(|| (!alive(child)).then_some(()));
    let reply = hunks_reply(fixture, pane, id);
    assert_eq!(reply["result"], pending, "{reply}");

    fs::remove_file(retry_stall).unwrap();
    let result = hunks(fixture, pane, id);
    let (expected, _) = oracle(root, "HEAD", &["base.txt"]);
    assert_eq!(result["hunks"], json!(expected));
    assert_eq!(result["hunks"][0]["new_lines"], 2);
    let stat = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
    assert!(stat["result"]["version"].is_string(), "{stat}");
    assert_eq!(result["version"], stat["result"]["version"]);
}

#[test]
fn change_review_changed_ids_use_named_file_reads_and_ticket_judgment() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("deleted.txt"), "gone\n").unwrap();
    commit(&root);
    let text = "whole file\nsecond line\n";
    fs::write(root.join("base.txt"), text).unwrap();
    fs::write(
        root.join("track.mp3"),
        include_bytes!("../fixtures/id3.mp3"),
    )
    .unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();

    let pane = fixture.pane_at(&root);
    let other = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    let text_id = &file(&list, "base.txt")["id"];
    let track_id = &file(&list, "track.mp3")["id"];
    let deleted_id = &file(&list, "deleted.txt")["id"];
    let named = super::super::open::listed(&fixture, &pane, &["base.txt", "track.mp3"]);
    let request_file = |method: &str, pane: &str, id: &Value, version: &Value| {
        fixture.request(
            method,
            match method {
                "pane.file.open" => json!({"pane_id":pane,"file_id":id,"preview":2}),
                "pane.file.chunk" | "pane.file.bytes" => {
                    json!({"pane_id":pane,"file_id":id,"version":version,"offset":0})
                }
                "pane.file.ticket" => json!({"pane_id":pane,"file_id":id,"version":version}),
                _ => json!({"pane_id":pane,"file_id":id}),
            },
        )
    };
    let opened = request_file(
        "pane.file.open",
        &pane,
        &json!(named["base.txt"]),
        &Value::Null,
    );
    assert_eq!(opened["result"]["text"]["content"], text, "{opened}");
    let version = &opened["result"]["file"]["version"];
    let track = request_file(
        "pane.file.open",
        &pane,
        &json!(named["track.mp3"]),
        &Value::Null,
    );
    let track_version = &track["result"]["file"]["version"];
    let trace = server_log_path(&fixture.server.as_ref().unwrap().config_home)
        .with_file_name("named-files.log");
    let before = fs::read_to_string(&trace).unwrap().lines().count();
    fs::rename(root.join(".git"), fixture.home.join("repository-storage")).unwrap();

    for (method, result_type) in [
        ("pane.file.open", "pane_file"),
        ("pane.file.stat", "pane_file_stat"),
        ("pane.file.chunk", "pane_file_chunk"),
        ("pane.file.bytes", "pane_file_bytes"),
    ] {
        let changed = request_file(method, &pane, text_id, version);
        assert_eq!(changed["result"]["type"], result_type, "{changed}");
        assert_eq!(
            changed,
            request_file(method, &pane, &json!(named["base.txt"]), version)
        );
        if matches!(method, "pane.file.chunk" | "pane.file.bytes") {
            assert_eq!(
                STANDARD
                    .decode(changed["result"]["bytes_b64"].as_str().unwrap())
                    .unwrap(),
                text.as_bytes()
            );
        }
    }
    let changed_track = request_file("pane.file.ticket", &pane, track_id, track_version);
    assert_eq!(
        changed_track["result"]["type"], "pane_file_ticket",
        "{changed_track}"
    );
    let token = &changed_track["result"]["ticket"];
    let renew = json!({"pane_id":pane,"file_id":track_id,"ticket":token});
    assert_eq!(
        fixture.request("pane.file.ticket", renew.clone())["result"]["ticket"],
        *token
    );

    fixture.reload("extra_secrets = ['track.mp3']");
    for method in [
        "pane.file.open",
        "pane.file.stat",
        "pane.file.chunk",
        "pane.file.bytes",
        "pane.file.ticket",
    ] {
        for (owner, id, code) in [
            (&pane, track_id, "file_refused"),
            (&other, track_id, "file_unknown"),
            (&pane, deleted_id, "file_gone"),
        ] {
            let reply = request_file(method, owner, id, track_version);
            assert_eq!(reply["error"]["code"], code, "{method}: {reply}");
        }
    }
    assert_eq!(
        fixture.request("pane.file.ticket", renew.clone())["error"]["code"],
        "file_refused"
    );
    for _ in 0..2 {
        let drop = fixture.request("pane.file.ticket.drop", json!({"ticket":token}));
        assert_eq!(drop["result"]["type"], "ok", "{drop}");
    }
    assert_eq!(
        fixture.request("pane.file.ticket", renew)["error"]["code"],
        "ticket_unknown"
    );
    let events = fs::read_to_string(trace).unwrap();
    let events: Vec<_> = events
        .lines()
        .skip(before)
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect();
    assert!(events.iter().any(|event| event["event"] == "ticket"));
    assert!(!events
        .iter()
        .any(|event| event.get("path").is_some_and(|path| {
            path.as_str()
                .is_some_and(|path| path.ends_with("track.mp3"))
        })));
}

#[test]
fn change_review_change_marks_capability_and_wire_artifacts() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&root);
    let named = fixture.request("ping", json!({}))["result"]["capabilities"]["named_files"].clone();
    assert_eq!(named["change_marks"], true);
    assert_eq!(named["change_marks"], named["changes"]);
    let list = listed(&fixture, &pane);
    let id = &file(&list, "base.txt")["id"];
    let other = fixture.pane_at(&root);
    assert_eq!(
        hunks_reply(&fixture, &other, id)["error"]["code"],
        "change_unknown"
    );
    fixture.reload("extra_secrets = ['base.txt']");
    assert_eq!(
        hunks_reply(&fixture, &pane, id)["error"]["code"],
        "change_refused"
    );
    fixture.reload("enabled = false");
    let ping = fixture.request("ping", json!({}));
    assert!(ping["result"]["capabilities"].get("named_files").is_none());
    assert_eq!(
        hunks_reply(&fixture, &pane, id)["error"]["code"],
        "named_files_off"
    );

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema: Value = serde_json::from_slice(
        &fs::read(root.join("docs/next/api/herdr-api.schema.json")).unwrap(),
    )
    .unwrap();
    let request_schema = &schema["schemas"]["request"];
    let method = request_schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|method| method["properties"]["method"]["const"] == "pane.change.hunks")
        .expect("hunks request");
    let params = method["properties"]["params"]["$ref"].as_str().unwrap();
    let params = schema.pointer(params.strip_prefix('#').unwrap()).unwrap();
    let fields = params["properties"].as_object().unwrap();
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["id", "pane_id"]
    );
    let drop = &request_schema["$defs"]["PaneFileTicketDropParams"];
    assert_eq!(drop["properties"].as_object().unwrap().len(), 1);
    assert_eq!(drop["required"], json!(["ticket"]));

    let result = &schema["schemas"]["success_response"];
    let defs = &result["$defs"];
    assert_eq!(
        defs["NamedFilesCapability"]["properties"]["change_marks"]["type"],
        "boolean"
    );
    assert!(defs["ChangedFile"]["properties"]["hash"]["type"].is_array());
    assert!(result.to_string().contains("\"pane_change_hunks\""));
    let doc =
        fs::read_to_string(root.join("docs/next/website/src/content/docs/socket-api.mdx")).unwrap();
    for term in [
        "capabilities.named_files.change_marks",
        "pane.change.hunks",
        "pane_change_hunks",
        "old_no_newline",
        "removed_cut",
        "removed_bytes",
        "2,000 hunks",
        "changed-file id",
    ] {
        assert!(
            doc.contains(term),
            "socket API documentation is missing {term}"
        );
    }
}
