use super::checkouts::{card, code, commits, complete, lane_calls, name_file, stand_in};
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "named_commits/measure.rs"]
mod measure;

fn checkout(fixture: &NamedFileServer, name: &str) -> PathBuf {
    let root = fixture.home.join(name);
    repo(&root, "main");
    root
}

fn tip(root: &Path) -> String {
    git(root, &["rev-parse", "HEAD"]).trim().to_owned()
}

pub(super) fn print(fixture: &NamedFileServer, pane: &str, text: &str) {
    static NEXT_PRINT: AtomicUsize = AtomicUsize::new(0);
    let marker = format!("shown {} ready", NEXT_PRINT.fetch_add(1, Ordering::Relaxed));
    fs::write(fixture.home.join("rows.pty"), format!("{text}\n{marker}\n")).unwrap();
    let reply = fixture.request(
        "pane.send_text",
        json!({"pane_id":pane,"text":"stty -echo; clear; cat \"$HOME/rows.pty\""}),
    );
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    fixture.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    let reply = fixture.request(
        "pane.wait_for_output",
        json!({"pane_id":pane,"source":"recent","lines":8,"timeout_ms":4000,
            "match":{"type":"substring","value":marker}}),
    );
    assert_eq!(reply["result"]["type"], "output_matched", "{reply}");
}

fn read(fixture: &NamedFileServer, pane: &str, enabled: bool, lines: usize) -> Value {
    let reply = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":lines,
            "named_files":true,"named_commits":enabled}),
    );
    assert_eq!(reply["result"]["type"], "pane_read", "{reply}");
    reply["result"]["read"].clone()
}

fn marks(read: &Value) -> &[Value] {
    read["commits"]
        .as_array()
        .unwrap_or_else(|| panic!("no commit marks array: {read}"))
}

fn mark_text(mark: &Value) -> String {
    mark["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| part["text"].as_str().unwrap())
        .collect()
}

fn named(fixture: &NamedFileServer, pane: &str) -> Value {
    let reply = fixture.request("pane.commits.named", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["type"], "pane_named_commits", "{reply}");
    let result = reply["result"].clone();
    assert_eq!(
        result.get("retry_ms").is_some(),
        result["pending"].as_u64().unwrap() > 0
    );
    result
}

fn poll<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < end, "NOT complete after 20 s");
        thread::sleep(Duration::from_millis(50));
    }
}

fn marked(fixture: &NamedFileServer, pane: &str, hash: &str) -> Value {
    poll(|| {
        marks(&read(fixture, pane, true, 24))
            .iter()
            .find(|mark| mark_text(mark) == hash)
            .map(|mark| mark["id"].clone())
    })
}

fn show(fixture: &NamedFileServer, pane: &str, hash: &str) -> Value {
    print(fixture, pane, hash);
    marked(fixture, pane, hash)
}

fn files(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    let reply = complete(
        fixture,
        "pane.commit.files",
        json!({"pane_id":pane,"id":id}),
    );
    assert_eq!(reply["result"]["type"], "pane_commit_files", "{reply}");
    reply["result"].clone()
}

fn file_read(fixture: &NamedFileServer, method: &str, params: Value) -> Value {
    poll(|| {
        let (reply, _, _) = socket(fixture, method, params.clone());
        (reply["error"]["code"] != "file_busy").then_some(reply)
    })
}

fn socket(fixture: &NamedFileServer, method: &str, params: Value) -> (Value, u128, u128) {
    let path = &fixture.server.as_ref().unwrap().socket_path;
    let mut stream = UnixStream::connect(path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let start = Instant::now();
    writeln!(stream, "{}", request(method, params)).unwrap();
    let mut reader = BufReader::new(stream);
    assert!(!reader.fill_buf().unwrap().is_empty());
    let first = start.elapsed().as_micros();
    let mut text = String::new();
    reader.read_line(&mut text).unwrap();
    let reply = serde_json::from_str(&text).unwrap();
    (reply, first, start.elapsed().as_micros())
}

#[test]
fn full_and_short_hashes_open_the_same_landed_commit_card() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let hash = (0..64)
        .find_map(|index| {
            let oid = tip(&root);
            let prefix = &oid[..7];
            if prefix.bytes().any(|b| b.is_ascii_digit())
                && prefix.bytes().any(|b| b.is_ascii_lowercase())
            {
                return Some(oid);
            }
            fs::write(root.join("subject.txt"), index.to_string()).unwrap();
            commit(&root);
            None
        })
        .expect("fixture needs a candidate with both letters and digits");
    let short = &hash[..7];
    let stall = stand_in.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    print(fixture, &pane, &format!("{hash} {short}"));
    assert!(read(fixture, &pane, false, 24).get("commits").is_none());
    assert!(marks(&read(fixture, &pane, true, 24)).is_empty());
    fs::remove_file(stall).unwrap();
    let id = marked(fixture, &pane, &hash);
    assert_eq!(marked(fixture, &pane, short), id);
    assert_eq!(commits(fixture, &pane)["landed"][0]["id"], id);
    assert_eq!(card(fixture, &pane, &id)["result"]["subject"], "snapshot");
}

#[test]
fn a_second_repository_groups_its_commit_under_its_checkout() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let other = fixture.home.join("other");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-qb", "main", "--object-format=sha256"]);
    git(&other, &["config", "user.name", "Test"]);
    git(&other, &["config", "user.email", "test@example.invalid"]);
    fs::write(other.join("base.txt"), "base\n").unwrap();
    fs::write(other.join("other.txt"), "second\n").unwrap();
    commit(&other);
    let pane = fixture.pane_at(&own);
    name_file(fixture, &pane, &other.join("base.txt"));
    let hash = tip(&other);
    assert_eq!(hash.len(), 64);
    let id = show(fixture, &pane, &hash[..40]);
    let list = poll(|| {
        let list = named(fixture, &pane);
        (list["pending"] == 0 && list["groups"][0]["commits"][0]["id"] == id).then_some(list)
    });
    assert_eq!(list["groups"][0]["checkout"]["name"], "other", "{list}");
    assert_eq!(list["groups"][0]["checkout"]["default_branch"], "main");
}

#[test]
fn a_settled_unknown_word_stays_plain_on_rereads() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let absent = "b123abc";
    let control = tip(&root);
    print(fixture, &pane, &format!("{control} {absent}"));
    marked(fixture, &pane, &control);
    assert_eq!(named(fixture, &pane)["pending"], 0);
    let before = lane_calls(&stand_in).len();
    let end = Instant::now() + Duration::from_millis(2200);
    while Instant::now() < end {
        assert_eq!(marks(&read(fixture, &pane, true, 24)).len(), 1);
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(lane_calls(&stand_in).len(), before);
}

#[test]
fn an_ambiguous_prefix_stays_plain_even_with_a_confirmed_hash() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let mut pair = Vec::new();
    for index in [10906, 14771] {
        let raw = format!(
            "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
             author Test <test@example.invalid> 1 +0000\n\
             committer Test <test@example.invalid> 1 +0000\n\nfixture {index}\n"
        );
        fs::write(root.join("object"), raw).unwrap();
        let oid = git(&root, &["hash-object", "-t", "commit", "-w", "object"]);
        assert!(oid.starts_with("cf1b4ab"), "{oid}");
        pair.push(oid.trim().to_owned());
    }
    assert_eq!(
        git(&root, &["rev-parse", "--disambiguate=cf1b4ab"])
            .lines()
            .count(),
        2
    );
    let pane = fixture.pane_at(&root);
    print(fixture, &pane, &format!("cf1b4ab {} {}", pair[0], pair[1]));
    marked(fixture, &pane, &pair[0]);
    marked(fixture, &pane, &pair[1]);
    assert_eq!(marks(&read(fixture, &pane, true, 24)).len(), 2);
}

#[test]
fn unreached_hashes_and_foreign_commit_ids_are_refused() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let other = checkout(fixture, "other");
    fs::write(other.join("other.txt"), "other\n").unwrap();
    commit(&other);
    let pane = fixture.pane_at(&own);
    let foreign_pane = fixture.pane_at(&other);
    let foreign_hash = tip(&other);
    let foreign_id = show(fixture, &foreign_pane, &foreign_hash);
    let hash = tip(&own);
    print(fixture, &pane, &format!("{foreign_hash}\n{hash}"));
    let own_id = marked(fixture, &pane, &hash);
    assert_eq!(marks(&read(fixture, &pane, true, 24)).len(), 1);
    for id in [&foreign_id, &json!("k_unissued")] {
        assert_eq!(code(&card(fixture, &pane, id)), "commit_unknown");
        let reply = fixture.request("pane.commit.files", json!({"pane_id":pane,"id":id}));
        assert_eq!(code(&reply), "commit_unknown");
    }
    let foreign_files = files(fixture, &foreign_pane, &foreign_id);
    let foreign_file = &file(&foreign_files, "other.txt")["id"];
    for file_id in [foreign_file, &json!("g_commit_unissued")] {
        for (method, params) in [
            ("pane.file.open", json!({"pane_id":pane,"file_id":file_id})),
            (
                "pane.file.chunk",
                json!({"pane_id":pane,"file_id":file_id,"version":"v_unknown","offset":0}),
            ),
            ("pane.change.hunks", json!({"pane_id":pane,"id":file_id})),
            ("pane.change.open", json!({"pane_id":pane,"id":file_id})),
            ("pane.file.stat", json!({"pane_id":pane,"file_id":file_id})),
            (
                "pane.file.ticket",
                json!({"pane_id":pane,"file_id":file_id,"version":"v_unknown"}),
            ),
            (
                "pane.file.related",
                json!({"pane_id":pane,"file_id":file_id}),
            ),
            (
                "pane.file.history",
                json!({"pane_id":pane,"file_id":file_id}),
            ),
            (
                "pane.line.change",
                json!({"pane_id":pane,"file_id":file_id,"line":1,"version":"v_unknown"}),
            ),
            (
                "pane.name.find",
                json!({"pane_id":pane,"file_id":file_id,"name":"other"}),
            ),
            (
                "pane.commit.change",
                json!({"pane_id":pane,"id":own_id,"file_id":file_id}),
            ),
        ] {
            let reply = fixture.request(method, params);
            assert_eq!(code(&reply), "change_unknown", "{method}: {reply}");
        }
    }
}

#[test]
fn stalled_git_keeps_reads_fast_and_preserves_held_marks() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let hash = tip(&root);
    let id = show(fixture, &pane, &hash);
    fs::write(root.join("another.txt"), "new commit\n").unwrap();
    commit(&root);
    let new_hash = tip(&root);
    let stall = stand_in.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    let before = lane_calls(&stand_in).len();
    print(fixture, &pane, &format!("{hash}\n{new_hash}"));
    read(fixture, &pane, true, 24);
    let child = poll(|| {
        read(fixture, &pane, true, 24);
        lane_calls(&stand_in)
            .into_iter()
            .skip(before)
            .find(|line| line.contains(" cat-file "))
            .and_then(|line| line.split('\t').next()?.parse().ok())
    });
    assert!(alive(child), "confirmation git should still be stalled");
    let calls = lane_calls(&stand_in).len();
    let mut control = Vec::new();
    let mut enabled = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        read(fixture, &pane, false, 24);
        control.push(start.elapsed());
        let start = Instant::now();
        assert_eq!(marks(&read(fixture, &pane, true, 24))[0]["id"], id);
        enabled.push(start.elapsed());
    }
    control.sort_unstable();
    enabled.sort_unstable();
    assert!(enabled[10] <= control[10] + Duration::from_millis(25));
    assert!(enabled[18] < Duration::from_millis(250));
    assert_eq!(lane_calls(&stand_in).len(), calls);
    fs::remove_file(stall).unwrap();
}

fn many_commits(root: &Path, count: usize) -> Vec<String> {
    use std::process::Stdio;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for index in 1..=count {
        let message = format!("fixture commit {index}\n");
        write!(
            input,
            "commit refs/heads/fixtures\ncommitter Test <test@example.invalid> {index} +0000\ndata {}\n{message}\n",
            message.len(),
        )
        .unwrap();
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    git(root, &["rev-list", "--reverse", "refs/heads/fixtures"])
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn sixty_four_candidates_across_three_repositories_take_six_processes_at_most() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let middle = checkout(fixture, "middle");
    let last = checkout(fixture, "last");
    let hashes = many_commits(&last, 64);
    let pane = fixture.pane_at(&own);
    name_file(fixture, &pane, &last.join("base.txt"));
    name_file(fixture, &pane, &middle.join("base.txt"));
    let before = lane_calls(&stand_in).len();
    print(fixture, &pane, &hashes.join("\n"));
    poll(|| {
        let reply = read(fixture, &pane, true, 80);
        (marks(&reply).len() == 64).then_some(())
    });
    let calls = lane_calls(&stand_in);
    let batch = &calls[before..];
    assert!(batch.len() <= 6, "{batch:?}");
    for repo in [own, middle, last] {
        assert!(
            batch
                .iter()
                .any(|line| line.contains(repo.to_str().unwrap())),
            "{batch:?}"
        );
    }
}

#[test]
fn commit_files_include_renames_binary_deletions_merges_roots_and_the_cap() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let initial = tip(&root);
    fs::write(root.join("deleted.txt"), "gone\n").unwrap();
    commit(&root);
    git(&root, &["checkout", "-qb", "side"]);
    fs::rename(root.join("base.txt"), root.join("renamed.txt")).unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();
    fs::write(root.join("binary.dat"), [0, 1, 0, 2]).unwrap();
    commit(&root);
    git(&root, &["checkout", "-q", "main"]);
    fs::write(
        root.join("main-only.txt"),
        "first parent already has this\n",
    )
    .unwrap();
    commit(&root);
    fs::rename(root.join("base.txt"), root.join("renamed.txt")).unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();
    fs::write(root.join("binary.dat"), [0, 1, 0, 2]).unwrap();
    git(&root, &["add", "-A"]);
    let tree = git(&root, &["write-tree"]);
    let merge = git(
        &root,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            "HEAD",
            "-p",
            "side",
            "-m",
            "merge",
        ],
    );
    let merge = merge.trim();
    git(&root, &["update-ref", "HEAD", merge]);
    for index in 0..201 {
        fs::write(root.join(format!("new-{index:03}.txt")), "added\n").unwrap();
    }
    commit(&root);
    let large = tip(&root);
    let pane = fixture.pane_at(&root);
    print(fixture, &pane, &format!("{initial}\n{merge}\n{large}"));
    let first = files(fixture, &pane, &marked(fixture, &pane, &initial));
    assert_eq!(first["total"], 1);
    assert_eq!(file(&first, "base.txt")["kind"], "new");
    let merged = files(fixture, &pane, &marked(fixture, &pane, merge));
    assert_eq!(merged["total"], 3, "{merged}");
    assert_eq!(file(&merged, "renamed.txt")["kind"], "renamed");
    assert_eq!(file(&merged, "renamed.txt")["from"], "base.txt");
    assert_eq!(file(&merged, "binary.dat")["binary"], true);
    assert_eq!(file(&merged, "deleted.txt")["kind"], "deleted");
    let deleted = &file(&merged, "deleted.txt")["id"];
    assert_eq!(
        code(&file_read(
            fixture,
            "pane.file.open",
            json!({"pane_id":pane,"file_id":deleted})
        )),
        "file_gone"
    );
    let binary = &file(&merged, "binary.dat")["id"];
    let patch = complete(
        fixture,
        "pane.change.open",
        json!({"pane_id":pane,"id":binary}),
    );
    assert_eq!(patch["result"]["binary"], true, "{patch}");
    assert!(patch["result"].get("patch").is_none());
    let capped = files(fixture, &pane, &marked(fixture, &pane, &large));
    assert_eq!(capped["total"], 201);
    assert_eq!(capped["more"], true);
    assert_eq!(capped["files"].as_array().unwrap().len(), 200);
}

#[test]
fn commit_file_bytes_and_hunks_survive_working_tree_edits_and_deletion() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let parent = tip(&root);
    fs::write(root.join("base.txt"), "committed\n").unwrap();
    commit(&root);
    let hash = tip(&root);
    let pane = fixture.pane_at(&root);
    let commit_id = show(fixture, &pane, &hash);
    let listed = files(fixture, &pane, &commit_id);
    let id = &file(&listed, "base.txt")["id"];
    let args = json!({"pane_id":pane,"file_id":id});
    let open = || file_read(fixture, "pane.file.open", args.clone());
    fs::write(root.join("base.txt"), "working text\n").unwrap();
    let stall = stand_in.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    let before = lane_calls(&stand_in).len();
    let (pending, _, elapsed) = socket(fixture, "pane.file.open", args.clone());
    assert!(elapsed < 300_000, "stalled commit open took {elapsed} us");
    assert_eq!(code(&pending), "file_busy");
    assert!(alive(
        stand_in.child_matching(before, |line| line.contains(" cat-file "))
    ));
    fs::remove_file(&stall).unwrap();
    let first = open();
    assert_eq!(lane_calls(&stand_in).len() - before, 1);
    fs::remove_file(root.join("base.txt")).unwrap();
    let after = open();
    let version = &first["result"]["file"]["version"];
    assert!(version.is_string(), "{first}");
    assert_eq!(&after["result"]["file"]["version"], version);
    let chunk = file_read(
        fixture,
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":id,"version":version,"offset":0}),
    );
    let bytes = STANDARD
        .decode(chunk["result"]["bytes_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes, b"committed\n");
    let hunks = complete(
        fixture,
        "pane.change.hunks",
        json!({"pane_id":pane,"id":id}),
    );
    assert_eq!(&hunks["result"]["version"], version);
    assert_eq!(hunks["result"]["hunks"][0]["removed"], "original\n");
    let from = hunks["result"]["from_commit"].as_str().unwrap();
    let to = hunks["result"]["to_commit"].as_str().unwrap();
    assert!(!from.is_empty() && parent.starts_with(from));
    assert!(!to.is_empty() && hash.starts_with(to));
    let patch = complete(fixture, "pane.change.open", json!({"pane_id":pane,"id":id}));
    assert!(
        patch["result"]["patch"]
            .as_str()
            .unwrap()
            .contains("-original\n+committed\n"),
        "{patch}"
    );
    assert_eq!(patch["result"]["hash"], hunks["result"]["hash"]);
    let mut large = vec![0; 9 * 1024 * 1024];
    fs::write(root.join("first.bin"), &large).unwrap();
    large[1] = 1;
    fs::write(root.join("second.bin"), &large).unwrap();
    drop(large);
    commit(&root);
    let large = files(fixture, &pane, &show(fixture, &pane, &tip(&root)));
    let first_id = &file(&large, "first.bin")["id"];
    let second_id = &file(&large, "second.bin")["id"];
    let first_large = file_read(
        fixture,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":first_id}),
    );
    let first_version = &first_large["result"]["file"]["version"];
    assert!(first_version.is_string(), "{first_large}");
    let second_large = file_read(
        fixture,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":second_id}),
    );
    assert_eq!(second_large["result"]["file"]["size"], 9 * 1024 * 1024);
    fs::write(&stall, "").unwrap();
    let chunk = json!({"pane_id":pane,"file_id":first_id,"version":first_version,"offset":0});
    assert_eq!(
        code(&fixture.request("pane.file.chunk", chunk.clone())),
        "file_busy"
    );
    fs::remove_file(&stall).unwrap();
    let resumed = file_read(fixture, "pane.file.chunk", chunk);
    let bytes = STANDARD
        .decode(resumed["result"]["bytes_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes.len(), 783_360);
    assert!(bytes.iter().all(|&byte| byte == 0));

    assert_eq!(
        code(&fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}))),
        "invalid_params"
    );
    assert_eq!(
        code(&fixture.request(
            "pane.file.bytes",
            json!({"pane_id":pane,"file_id":first_id,"version":first_version,"offset":0})
        )),
        "invalid_params"
    );
    fs::remove_file(root.join(".git/objects").join(&hash[..2]).join(&hash[2..])).unwrap();
    assert_eq!(code(&open()), "commit_gone");
    assert_eq!(
        code(&complete(
            fixture,
            "pane.commit.files",
            json!({"pane_id":pane,"id":commit_id})
        )),
        "commit_gone"
    );
}

#[test]
fn commit_files_git_fails_to_read_are_gone_only_when_their_commit_is() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    fs::write(root.join("base.txt"), "first\n").unwrap();
    commit(&root);
    fs::write(root.join("base.txt"), "second\n").unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    // The files of the first commit are not asked for yet.
    let oid = |revision: &str| git(&root, &["rev-parse", revision]).trim().to_owned();
    let unread = show(&fixture, &pane, &oid("HEAD~1"));
    let read = show(&fixture, &pane, &oid("HEAD"));
    let id = file(&files(&fixture, &pane, &read), "base.txt")["id"].clone();
    let object = |revision: &str| {
        let oid = oid(revision);
        root.join(".git/objects").join(&oid[..2]).join(&oid[2..])
    };
    // What each request answers while git does not hold `object`.
    let without = |object: &Path, method: &str| {
        let params = match method {
            "pane.commit.files" => json!({"pane_id":pane,"id":unread}),
            "pane.file.open" => json!({"pane_id":pane,"file_id":id}),
            _ => json!({"pane_id":pane,"id":id}),
        };
        let away = root.join(".git/object-away");
        fs::rename(object, &away).unwrap();
        let reply = match method {
            "pane.file.open" => file_read(&fixture, method, params),
            _ => complete(&fixture, method, params),
        };
        fs::rename(&away, object).unwrap();
        (method.to_owned(), code(&reply).to_owned())
    };
    let answers = [
        without(&object("HEAD~1^{tree}"), "pane.commit.files"),
        without(&object("HEAD^{tree}"), "pane.change.open"),
        without(&object("HEAD^{tree}"), "pane.change.hunks"),
        without(&object("HEAD:base.txt"), "pane.file.open"),
    ];
    let gone = [
        without(&object("HEAD~1"), "pane.commit.files"),
        without(&object("HEAD"), "pane.change.open"),
        without(&object("HEAD"), "pane.change.hunks"),
        without(&object("HEAD"), "pane.file.open"),
    ];
    let all = |code: &str| answers.clone().map(|(method, _)| (method, code.to_owned()));
    assert_eq!(gone, all("commit_gone"));
    assert_eq!(answers, all("git_failed"));
}

#[test]
fn commit_files_remain_readable_when_a_directory_replaces_the_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    let path = root.join("base.txt");
    fs::write(&path, "committed\n").unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    let commit_id = show(&fixture, &pane, &tip(&root));
    let before = files(&fixture, &pane, &commit_id);
    let id = &file(&before, "base.txt")["id"];

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let listed = files(&fixture, &pane, &commit_id);
    assert_eq!(listed["hidden"], 0, "{listed}");
    assert_eq!(&file(&listed, "base.txt")["id"], id);

    let opened = file_read(
        &fixture,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id}),
    );
    assert_eq!(
        opened["result"]["text"]["content"], "committed\n",
        "{opened}"
    );
    let args = json!({"pane_id":pane,"id":id});
    let hunks = complete(&fixture, "pane.change.hunks", args.clone());
    assert_eq!(
        hunks["result"]["hunks"][0]["removed"], "original\n",
        "{hunks}"
    );
    let patch = complete(&fixture, "pane.change.open", args);
    assert!(
        patch["result"]["patch"]
            .as_str()
            .is_some_and(|patch| patch.contains("-original\n+committed\n")),
        "{patch}"
    );
}

#[test]
fn commit_diffs_use_commit_attributes_when_git_supports_them() {
    let _lock = test_lock();
    let path = std::env::var("PATH").unwrap();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[("PATH", &path)]);
    let root = checkout(&fixture, "own");
    let attrs = root.join(".gitattributes");
    fs::write(&attrs, "base.txt diff\n").unwrap();
    fs::write(root.join("base.txt"), "committed\n").unwrap();
    commit(&root);
    let revision = tip(&root);
    let pane = fixture.pane_at(&root);
    let commit_id = show(&fixture, &pane, &revision);
    fs::write(&attrs, "base.txt -diff\n").unwrap();

    let probe = git_command(&root)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ATTR_SOURCE", &revision)
        .args(["check-attr", "diff", "--", "base.txt"])
        .output()
        .unwrap();
    assert!(probe.status.success(), "{probe:?}");
    let binary = match probe.stdout.as_slice() {
        b"base.txt: diff: set\n" => false,
        b"base.txt: diff: unset\n" => true,
        _ => panic!("unexpected Git attribute: {probe:?}"),
    };

    let listing = files(&fixture, &pane, &commit_id);
    let row = file(&listing, "base.txt");
    assert_eq!(row["binary"] == true, binary, "{listing}");
    let args = json!({"pane_id":pane,"id":row["id"]});
    let hunks = complete(&fixture, "pane.change.hunks", args.clone());
    assert_eq!(hunks["result"]["binary"] == true, binary, "{hunks}");
    if binary {
        assert!(hunks["result"].get("hunks").is_none(), "{hunks}");
    } else {
        assert_eq!(
            hunks["result"]["hunks"][0]["removed"], "original\n",
            "{hunks}"
        );
    }
    let patch = complete(&fixture, "pane.change.open", args);
    let found = complete(
        &fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":"base.txt"}),
    );
    let work_file = file(&found["result"], "base.txt");
    let change = complete(
        &fixture,
        "pane.commit.change",
        json!({"pane_id":pane,"id":commit_id,"file_id":work_file["id"]}),
    );
    for reply in [patch, change] {
        let result = &reply["result"];
        assert_eq!(result["binary"] == true, binary, "{reply}");
        if binary {
            assert!(result.get("patch").is_none(), "{reply}");
        } else {
            assert!(
                result["patch"]
                    .as_str()
                    .is_some_and(|patch| patch.contains("-original\n+committed\n")),
                "{reply}"
            );
        }
    }
}

#[test]
fn stalled_commit_files_answer_pending_then_return_the_cached_listing() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let id = show(fixture, &pane, &tip(&root));
    let stall = root.join(".git/stall-diff-tree");
    fs::write(&stall, "").unwrap();
    let before = lane_calls(&stand_in).len();
    let (reply, _, elapsed) = socket(
        fixture,
        "pane.commit.files",
        json!({"pane_id":pane,"id":id}),
    );
    if elapsed >= 300_000 {
        eprintln!("error: stalled commit files took {elapsed} us");
    }
    assert!(elapsed < 300_000, "stalled commit files took {elapsed} us");
    assert_eq!(reply["result"]["type"], "pane_commit_files", "{reply}");
    assert_eq!(reply["result"]["pending"], true, "{reply}");
    assert_eq!(reply["result"]["retry_ms"], 500);
    assert!(alive(
        stand_in.child_matching(before, |line| line.contains(" diff-tree "))
    ));
    fs::remove_file(stall).unwrap();
    let ready = files(fixture, &pane, &id);
    let calls = lane_calls(&stand_in).len();
    assert_eq!(calls - before, 1);
    assert_eq!(files(fixture, &pane, &id), ready);
    assert_eq!(lane_calls(&stand_in).len(), calls);
}

#[test]
fn reach_loss_refuses_ids_and_drops_the_group_before_the_mark_expires() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let other = checkout(fixture, "other");
    fs::write(other.join("other.txt"), "other\n").unwrap();
    commit(&other);
    let pane = fixture.pane_at(&own);
    let anchor = other.join("base.txt");
    name_file(fixture, &pane, &anchor);
    let id = show(fixture, &pane, &tip(&other));
    let listed = files(fixture, &pane, &id);
    let file_id = &file(&listed, "other.txt")["id"];
    let groups = named(fixture, &pane);
    assert_eq!(groups["groups"].as_array().unwrap().len(), 1);
    let change_id =
        door::valid_change_file(fixture, &pane, &groups["groups"][0]["checkout"]["id"], &id);
    let version = door::warm_commit_file(fixture, &pane, file_id);

    fs::remove_file(anchor).unwrap();
    let started = Instant::now();
    let before = lane_calls(&stand_in).len();
    // A read uses the last completed reach judgment. The requests that
    // open the id below must apply the new reach immediately.
    assert_eq!(marks(&read(fixture, &pane, true, 24))[0]["id"], id);
    for (method, args) in [
        ("pane.commit.files", json!({"pane_id":pane,"id":id})),
        ("pane.commit.card", json!({"pane_id":pane,"id":id})),
        (
            "pane.commit.change",
            json!({"pane_id":pane,"id":id,"file_id":change_id}),
        ),
        ("pane.file.open", json!({"pane_id":pane,"file_id":file_id})),
        (
            "pane.file.chunk",
            json!({"pane_id":pane,"file_id":file_id,"version":version,"offset":0}),
        ),
        ("pane.change.hunks", json!({"pane_id":pane,"id":file_id})),
        ("pane.change.open", json!({"pane_id":pane,"id":file_id})),
    ] {
        let reply = fixture.request(method, args);
        assert_eq!(code(&reply), "commit_unknown", "{method}: {reply}");
        assert!(reply.get("result").is_none(), "{method}: {reply}");
    }
    assert_eq!(named(fixture, &pane)["groups"], json!([]));
    loop {
        if marks(&read(fixture, &pane, true, 24)).is_empty() {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "mark outlived reach"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(lane_calls(&stand_in).len(), before);
}

#[test]
fn a_commit_file_has_no_info_and_its_open_names_no_format() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let program = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/file-info/macho/libanswer.dylib");
    fs::copy(program, root.join("lib.dylib")).unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    let commit_id = show(fixture, &pane, &tip(&root));
    let listed = files(fixture, &pane, &commit_id);
    let id = &file(&listed, "lib.dylib")["id"];

    let mut params = json!({"pane_id":pane,"file_id":id,"preview":2});
    let plain = file_read(fixture, "pane.file.open", params.clone());
    assert_eq!(plain["result"]["file"]["kind"], "other", "{plain}");
    assert!(plain["result"]["file"].get("format").is_none());
    params["accept"] = json!(["info"]);
    assert_eq!(file_read(fixture, "pane.file.open", params), plain);
    let version = &plain["result"]["file"]["version"];
    let reply = file_read(
        fixture,
        "pane.file.info",
        json!({"pane_id":pane,"file_id":id,"version":version}),
    );
    assert_eq!(code(&reply), "invalid_params");
}

#[test]
fn a_commit_file_keeps_the_flat_archive_index() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let bytes = super::super::open::preview_kinds::fixtures::zip(&[b"docs/a.txt"], 0);
    fs::write(root.join("bundle.zip"), &bytes).unwrap();
    fs::write(root.join("app.apk"), &bytes).unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    let commit_id = show(fixture, &pane, &tip(&root));
    let listed = files(fixture, &pane, &commit_id);
    for (name, kind) in [("bundle.zip", "archive"), ("app.apk", "other")] {
        let id = &file(&listed, name)["id"];
        let mut params = json!({"pane_id":pane,"file_id":id,"preview":2});
        let plain = file_read(fixture, "pane.file.open", params.clone());
        assert_eq!(plain["result"]["file"]["kind"], kind, "{plain}");
        let index = plain["result"].get("archive");
        assert_eq!(index.is_some(), kind == "archive", "{plain}");
        params["accept"] = json!(["entries"]);
        assert_eq!(file_read(fixture, "pane.file.open", params), plain);
        let version = &plain["result"]["file"]["version"];
        let reply = file_read(
            fixture,
            "pane.file.entries",
            json!({"pane_id":pane,"file_id":id,"version":version}),
        );
        assert_eq!(code(&reply), "invalid_params");
    }
}

#[test]
fn a_hash_inside_a_named_file_mark_is_excluded() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let hash = tip(&root);
    show(fixture, &pane, &hash);
    let filename = format!("{hash}.txt");
    fs::write(root.join(&filename), "file\n").unwrap();
    print(fixture, &pane, &format!("{filename}\n{hash}"));
    let reply = read(fixture, &pane, true, 24);
    assert!(
        reply["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|mark| mark_text(mark) == filename),
        "{reply}"
    );
    assert_eq!(
        marks(&reply).iter().map(mark_text).collect::<Vec<_>>(),
        [hash]
    );
}

#[test]
fn windows_take_sixty_four_candidates_and_the_oldest_naming_is_evicted_at_513() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    let pane = fixture.pane_at(&root);
    let hashes = many_commits(&root, 513);
    print(fixture, &pane, &hashes[..65].join("\n"));
    let window = poll(|| {
        let reply = read(fixture, &pane, true, 80);
        (marks(&reply).len() == 64).then_some(reply)
    });
    assert!(!marks(&window)
        .iter()
        .any(|mark| mark_text(mark) == hashes[0]));
    for batch in hashes[65..].chunks(64) {
        print(fixture, &pane, &batch.join("\n"));
        poll(|| {
            let reply = read(fixture, &pane, true, batch.len() + 3);
            let count = marks(&reply)
                .iter()
                .filter(|mark| batch.contains(&mark_text(mark)))
                .count();
            (count == batch.len()).then_some(())
        });
    }
    show(fixture, &pane, &hashes[0]);
    let stall = stand_in.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    print(fixture, &pane, &hashes[1..65].join("\n"));
    let reply = read(fixture, &pane, true, 67);
    assert_eq!(marks(&reply).len(), 63);
    assert!(!marks(&reply)
        .iter()
        .any(|mark| mark_text(mark) == hashes[1]));
    fs::remove_file(stall).unwrap();
    let group = &named(fixture, &pane)["groups"][0];
    assert_eq!(group["commits"].as_array().unwrap().len(), 30);
    assert_eq!(group["more"], true);
}

#[path = "named_commits/door.rs"]
mod door;
#[path = "named_commits/review.rs"]
mod review;

#[test]
fn named_commits_keep_a_group_reached_through_an_opened_named_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let own = checkout(&fixture, "own");
    let other = checkout(&fixture, "other");
    fs::create_dir(other.join("src")).unwrap();
    fs::write(other.join("src/file.txt"), "tracked\n").unwrap();
    commit(&other);
    let pane = fixture.pane_at(&own);

    print(&fixture, &pane, "~/other/src/");
    let answer = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane,"source":"recent","lines":24,"named_files":true,"named_folders":true,
        }),
    );
    let folder = answer["result"]["read"]["folders"][0]["id"].clone();
    assert!(folder.is_string(), "{answer}");
    let tree = complete(
        &fixture,
        "pane.tree",
        json!({"pane_id":pane,"folder_id":folder}),
    );
    assert_eq!(tree["result"]["checkout"]["name"], "other");

    let hash = tip(&other);
    let marked = show(&fixture, &pane, &hash);
    poll(|| {
        let list = named(&fixture, &pane);
        list["groups"]
            .as_array()?
            .iter()
            .any(|group| {
                group["checkout"]["name"] == "other"
                    && group["commits"]
                        .as_array()
                        .is_some_and(|commits| commits.iter().any(|commit| commit["id"] == marked))
            })
            .then_some(())
    });
}

#[test]
fn named_commits_files_ignore_the_parts_a_client_accepts() {
    let _lock = test_lock();
    let stand = stand_in(&[]);
    let fixture = &stand.fixture;
    let root = checkout(fixture, "models");
    fs::write(root.join("shape.obj"), "v 0 0 0\n").unwrap();
    let mut part = vec![b' '; 80];
    part.extend(1_u32.to_le_bytes());
    part.resize(84 + 50, 0);
    fs::write(root.join("part.stl"), part).unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    let id = show(fixture, &pane, &tip(&root));
    let list = files(fixture, &pane, &id);
    for (name, kind) in [("shape.obj", "text"), ("part.stl", "other")] {
        let plain = json!({"pane_id":pane,"file_id":file(&list, name)["id"],"preview":2});
        let mut accepting = plain.clone();
        accepting["accept"] = json!(["info", "entries", "model"]);
        // The first open renders the file and later ones can reuse the reply.
        let first = file_read(fixture, "pane.file.open", accepting);
        assert_eq!(first["result"]["file"]["kind"], kind, "{first}");
        assert_eq!(first["result"]["file"].get("model"), None, "{first}");
        assert_eq!(file_read(fixture, "pane.file.open", plain), first);
    }

    // The same bytes in the checkout do answer to it.
    name_file(fixture, &pane, &root.join("shape.obj"));
    let reply = read(fixture, &pane, true, 24);
    let mark = reply["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|mark| mark_text(mark).ends_with("shape.obj"))
        .unwrap();
    let opened = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":mark["id"],"preview":2,"accept":["model"]}),
    );
    assert_eq!(opened["result"]["file"]["model"], "model/obj", "{opened}");
}
