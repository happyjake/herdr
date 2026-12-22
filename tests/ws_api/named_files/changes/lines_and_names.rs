//! A line's last change, a file's history, one file in one commit, and Find
//! name.
use super::checkouts::{
    card, code, commits, complete, data_commands, lane_calls, lane_quiet, move_pane, name_file,
    name_files, sample, settled_calls, stand_in,
};
use super::*;

/// The id a file search gives the tracked file at `path`.
fn found(fixture: &NamedFileServer, pane: &str, path: &str) -> Value {
    let reply = complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":path}),
    );
    reply["result"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == path)
        .unwrap_or_else(|| panic!("{path} was not found: {reply}"))["id"]
        .clone()
}

fn version(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    let reply = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
    let version = reply["result"]["version"].clone();
    assert!(version.is_string(), "{reply}");
    version
}

fn line_change(fixture: &NamedFileServer, pane: &str, id: &Value, line: u64) -> Value {
    let version = version(fixture, pane, id);
    complete(
        fixture,
        "pane.line.change",
        json!({"pane_id":pane,"file_id":id,"line":line,"version":version}),
    )
}

fn history(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    complete(
        fixture,
        "pane.file.history",
        json!({"pane_id":pane,"file_id":id}),
    )
}

fn commit_change(fixture: &NamedFileServer, pane: &str, commit: &Value, file: &Value) -> Value {
    complete(
        fixture,
        "pane.commit.change",
        json!({"pane_id":pane,"id":commit,"file_id":file}),
    )
}

fn find(fixture: &NamedFileServer, pane: &str, name: &str, file: &Value) -> Value {
    complete(
        fixture,
        "pane.name.find",
        json!({"pane_id":pane,"name":name,"file_id":file}),
    )
}

fn rev(root: &Path, revision: &str, format: &str) -> String {
    git(
        root,
        &["log", "-1", &format!("--format={format}"), revision],
    )
    .trim()
    .to_owned()
}

fn commit_all(root: &Path, subject: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", subject]);
}

/// A checkout on `feature` whose `story.txt` was created on `main`, then had
/// its second line edited and two lines added above it on `feature`.
fn story(fixture: &NamedFileServer) -> (PathBuf, String) {
    let root = fixture.home.join("proj/story");
    repo(&root, "main");
    fs::write(root.join("story.txt"), "alpha\nbeta\ngamma\n").unwrap();
    commit_all(&root, "create story");
    git(&root, &["switch", "-q", "-c", "feature"]);
    fs::write(root.join("story.txt"), "alpha\nBETA\ngamma\n").unwrap();
    commit_all(&root, "edit beta");
    fs::write(
        root.join("story.txt"),
        "top one\ntop two\nalpha\nBETA\ngamma\n",
    )
    .unwrap();
    commit_all(&root, "add a top");
    let pane = fixture.pane_at(&root);
    (root.canonicalize().unwrap(), pane)
}

fn expected_commit(root: &Path, revision: &str, landed: bool) -> Value {
    json!({
        "short": rev(root, revision, "%h"),
        "subject": rev(root, revision, "%s"),
        "at": rev(root, revision, "%ct").parse::<i64>().unwrap(),
        "landed": landed,
    })
}

fn without_id(commit: &Value) -> Value {
    let mut commit = commit.clone();
    let id = commit.as_object_mut().unwrap().remove("id").unwrap();
    assert!(id.as_str().unwrap().starts_with("k_"), "{id}");
    commit
}

#[test]
fn a_line_names_the_commit_that_last_changed_it_and_its_number_then() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    for (line, revision, line_then, landed) in [
        // From the first commit, moved down by the two lines added above.
        (3, "HEAD~2", 1, true),
        (4, "HEAD~1", 2, false),
        (1, "HEAD", 1, false),
        (5, "HEAD~2", 3, true),
    ] {
        let reply = line_change(fixture, &pane, &id, line);
        let result = &reply["result"];
        assert_eq!(result["type"], "pane_line_change", "{reply}");
        assert_eq!(result["line"], line, "{reply}");
        assert_eq!(result["line_then"], line_then, "{reply}");
        assert_eq!(
            without_id(&result["commit"]),
            expected_commit(&root, revision, landed),
            "{reply}"
        );
        assert_eq!(result.as_object().unwrap().len(), 4, "{reply}");
        // The id is a commit id of the pane's table: its card opens.
        let opened = card(fixture, &pane, &result["commit"]["id"]);
        assert_eq!(
            opened["result"]["subject"], result["commit"]["subject"],
            "{opened}"
        );
        assert_eq!(opened["result"]["landed"], landed, "{opened}");
    }
    // A named file's id answers the same.
    name_file(fixture, &pane, &root.join("story.txt"));
    let named = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
    )["result"]["read"]["files"][0]["id"]
        .clone();
    assert!(named.as_str().unwrap().starts_with("f_"), "{named}");
    let reply = line_change(fixture, &pane, &named, 4);
    assert_eq!(reply["result"]["line_then"], 2, "{reply}");
}

#[test]
fn uncommitted_new_and_untracked_lines_answer_as_the_contract_says() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::write(
        root.join("story.txt"),
        "top one\ntop two\nalpha\nBETA\nGAMMA\n",
    )
    .unwrap();
    fs::write(root.join("staged.txt"), "staged\n").unwrap();
    git(&root, &["add", "staged.txt"]);
    fs::write(root.join("untracked.txt"), "untracked\n").unwrap();
    let list = listed(fixture, &pane);
    let story = file(&list, "story.txt")["id"].clone();
    let reply = line_change(fixture, &pane, &story, 5);
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","line":5,"uncommitted":true}),
        "{reply}"
    );
    let reply = line_change(fixture, &pane, &story, 4);
    assert_eq!(reply["result"]["line_then"], 2, "{reply}");
    let staged = file(&list, "staged.txt")["id"].clone();
    let reply = line_change(fixture, &pane, &staged, 1);
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","line":1,"uncommitted":true}),
        "{reply}"
    );
    // A new file not yet added is not committed yet either.
    let untracked = file(&list, "untracked.txt")["id"].clone();
    let reply = line_change(fixture, &pane, &untracked, 1);
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","line":1,"uncommitted":true}),
        "{reply}"
    );
    let current = version(fixture, &pane, &story);
    for line in [0, 6, 99] {
        let reply = fixture.request(
            "pane.line.change",
            json!({"pane_id":pane,"file_id":story,"line":line,"version":current}),
        );
        assert_eq!(code(&reply), "invalid_params", "line {line}: {reply}");
    }
}

#[test]
fn a_line_of_a_file_written_since_it_was_read_answers_file_changed() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let read = version(fixture, &pane, &id);
    // Written between the phone's read and the request.
    fs::write(
        root.join("story.txt"),
        "top one\ntop two\nalpha\nBETA\ngamma\nmore\n",
    )
    .unwrap();
    let before = lane_calls(&stand_in).len();
    let reply = fixture.request(
        "pane.line.change",
        json!({"pane_id":pane,"file_id":id,"line":3,"version":read}),
    );
    assert_eq!(code(&reply), "file_changed", "{reply}");
    let calls = settled_calls(&stand_in, before);
    assert!(
        !calls.iter().any(|line| line.contains(" blame ")),
        "git ran for a file that changed: {calls:?}"
    );
    // Written while git runs.
    fs::write(root.join(".git/edit-during-blame"), "story.txt").unwrap();
    let current = version(fixture, &pane, &id);
    let reply = complete(
        fixture,
        "pane.line.change",
        json!({"pane_id":pane,"file_id":id,"line":3,"version":current}),
    );
    assert_eq!(code(&reply), "file_changed", "{reply}");
    assert!(!root.join(".git/edit-during-blame").exists());
    let reply = line_change(fixture, &pane, &id, 3);
    assert_eq!(reply["result"]["line_then"], 1, "{reply}");
}

/// `story` with the file renamed to `tale.txt` in a fourth commit.
fn renamed_story(fixture: &NamedFileServer) -> (PathBuf, String) {
    let (root, pane) = story(fixture);
    git(&root, &["mv", "story.txt", "tale.txt"]);
    commit_all(&root, "rename story");
    (root, pane)
}

#[test]
fn history_follows_a_rename_newest_first_with_landed_per_commit() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = renamed_story(fixture);
    let id = found(fixture, &pane, "tale.txt");
    let reply = history(fixture, &pane, &id);
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_file_history", "{reply}");
    let commits: Vec<_> = result["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(without_id)
        .collect();
    assert_eq!(
        commits,
        [
            expected_commit(&root, "HEAD", false),
            expected_commit(&root, "HEAD~1", false),
            expected_commit(&root, "HEAD~2", false),
            expected_commit(&root, "HEAD~3", true),
        ],
        "{reply}"
    );
    assert_eq!(result["more"], false, "{reply}");
    assert_eq!(result["partial"], false, "{reply}");
    assert!(result.get("checkout").is_none(), "{reply}");
}

#[test]
fn history_stops_at_fifty_and_says_there_are_more() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/long");
    repo(&root, "main");
    for n in 0..53 {
        fs::write(root.join("long.txt"), format!("version {n}\n")).unwrap();
        commit_all(&root, &format!("version {n}"));
    }
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "long.txt");
    let reply = history(fixture, &pane, &id);
    let commits = reply["result"]["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 50, "{reply}");
    assert_eq!(commits[0]["subject"], "version 52");
    assert_eq!(commits[49]["subject"], "version 3");
    assert!(commits.iter().all(|commit| commit["landed"] == true));
    assert_eq!(reply["result"]["more"], true);
}

#[test]
fn a_staged_or_untracked_file_with_no_commits_has_an_empty_history() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::write(root.join("staged.txt"), "staged\n").unwrap();
    git(&root, &["add", "staged.txt"]);
    fs::write(root.join("untracked.txt"), "untracked\n").unwrap();
    let list = listed(fixture, &pane);
    let reply = history(fixture, &pane, &file(&list, "staged.txt")["id"]);
    assert_eq!(reply["result"]["commits"], json!([]), "{reply}");
    assert_eq!(reply["result"]["more"], false, "{reply}");
    assert!(reply["result"].get("reason").is_none(), "{reply}");
    let reply = history(fixture, &pane, &file(&list, "untracked.txt")["id"]);
    assert_eq!(reply["result"]["type"], "pane_file_history", "{reply}");
    assert_eq!(reply["result"]["commits"], json!([]), "{reply}");
    assert_eq!(reply["result"]["more"], false, "{reply}");
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert!(reply["result"].get("reason").is_none(), "{reply}");
    assert!(reply["result"].get("checkout").is_none(), "{reply}");
}

/// A line of a file git holds no commit for, and that file's history.
fn assert_not_committed_yet(fixture: &NamedFileServer, pane: &str, id: &Value) {
    let reply = line_change(fixture, pane, id, 1);
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","line":1,"uncommitted":true}),
        "{reply}"
    );
    let reply = history(fixture, pane, id);
    assert_eq!(reply["result"]["type"], "pane_file_history", "{reply}");
    assert_eq!(reply["result"]["commits"], json!([]), "{reply}");
    assert_eq!(reply["result"]["more"], false, "{reply}");
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert!(reply["result"].get("reason").is_none(), "{reply}");
}

#[test]
fn a_new_file_answers_alike_before_and_after_it_is_added() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    fs::write(root.join("fresh.txt"), "fresh\n").unwrap();
    let id = file(&listed(fixture, &pane), "fresh.txt")["id"].clone();
    let before = version(fixture, &pane, &id);
    assert_not_committed_yet(fixture, &pane, &id);
    git(&root, &["add", "fresh.txt"]);
    assert_eq!(version(fixture, &pane, &id), before);
    assert_not_committed_yet(fixture, &pane, &id);
}

#[test]
fn a_staged_file_before_the_first_commit_is_not_committed_yet() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/unborn");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("first.txt"), "first\n").unwrap();
    git(&root, &["add", "first.txt"]);
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "first.txt");
    assert_not_committed_yet(fixture, &pane, &id);
}

#[test]
fn a_named_file_outside_every_repository_has_no_checkout() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = story(fixture);
    let loose = fixture.home.join("loose");
    fs::create_dir_all(&loose).unwrap();
    fs::write(loose.join("note.txt"), "note\n").unwrap();
    name_file(fixture, &pane, &loose.join("note.txt"));
    let read = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
    );
    let id = read["result"]["read"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file.to_string().contains("note.txt"))
        .unwrap_or_else(|| panic!("{read}"))["id"]
        .clone();
    let reply = line_change(fixture, &pane, &id, 1);
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","checkout":null,"reason":"no_checkout"}),
        "{reply}"
    );
    let reply = history(fixture, &pane, &id);
    assert_eq!(reply["result"]["reason"], "no_checkout", "{reply}");
    assert_eq!(reply["result"]["checkout"], Value::Null, "{reply}");
}

fn command_count(stand_in: &StandIn, offset: usize, word: &str) -> usize {
    data_commands(&settled_calls(stand_in, offset))
        .iter()
        .filter(|command| **command == word)
        .count()
}

#[test]
fn history_is_kept_until_head_or_the_default_tip_moves() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let before = lane_calls(&stand_in).len();
    let first = history(fixture, &pane, &id);
    // The file's commits and which of them the default branch holds.
    assert_eq!(command_count(&stand_in, before, "log"), 2, "{first}");
    let before = lane_calls(&stand_in).len();
    let again = history(fixture, &pane, &id);
    assert_eq!(settled_calls(&stand_in, before), Vec::<String>::new());
    assert_eq!(again["result"]["commits"], first["result"]["commits"]);
    // HEAD moves.
    fs::write(root.join("other.txt"), "other\n").unwrap();
    commit_all(&root, "other file");
    let before = lane_calls(&stand_in).len();
    history(fixture, &pane, &id);
    assert!(command_count(&stand_in, before, "log") >= 1);
    // The default branch's tip moves.
    git(&root, &["branch", "-f", "main", "HEAD~2"]);
    let before = lane_calls(&stand_in).len();
    let moved = history(fixture, &pane, &id);
    assert!(command_count(&stand_in, before, "log") >= 1);
    let landed: Vec<_> = moved["result"]["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["landed"].clone())
        .collect();
    assert_eq!(landed, [false, true, true], "{moved}");
}

#[test]
fn a_merged_side_edit_whose_version_was_not_kept_is_not_landed() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/sides");
    repo(&root, "main");
    fs::write(root.join("shared.txt"), "base\n").unwrap();
    commit_all(&root, "base");
    git(&root, &["switch", "-q", "-c", "other"]);
    fs::write(root.join("shared.txt"), "other version\n").unwrap();
    commit_all(&root, "other edit");
    git(&root, &["switch", "-q", "main"]);
    git(&root, &["switch", "-q", "-c", "topic"]);
    fs::write(root.join("shared.txt"), "topic version\n").unwrap();
    commit_all(&root, "topic edit");
    // The topic merges the other side and keeps its own version.
    git(
        &root,
        &["merge", "-q", "-s", "ours", "-m", "merge other", "other"],
    );
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "shared.txt");
    let reply = history(fixture, &pane, &id);
    let landed: Vec<(String, bool)> = reply["result"]["commits"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|commit| {
            (
                commit["subject"].as_str().unwrap().to_owned(),
                commit["landed"] == true,
            )
        })
        .collect();
    assert!(
        landed.contains(&("other edit".to_owned(), false)),
        "{reply}"
    );
    assert!(
        landed.contains(&("topic edit".to_owned(), false)),
        "{reply}"
    );
    assert!(landed.contains(&("base".to_owned(), true)), "{reply}");
}

fn history_ids(reply: &Value) -> Vec<Value> {
    reply["result"]["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["id"].clone())
        .collect()
}

#[test]
fn one_file_in_one_commit_edit_creation_rename_and_untouched() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = renamed_story(fixture);
    let tale = found(fixture, &pane, "tale.txt");
    let ids = history_ids(&history(fixture, &pane, &tale));
    let [rename, top, edit, create] = &ids[..] else {
        panic!("{ids:?}")
    };
    let reply = commit_change(fixture, &pane, rename, &tale);
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_commit_change", "{reply}");
    assert_eq!(result["id"], *rename);
    assert_eq!(result["kind"], "renamed", "{reply}");
    assert_eq!(result["path"], "tale.txt", "{reply}");
    assert_eq!(result["from"], "story.txt", "{reply}");
    assert!(result.get("hash").is_none(), "{reply}");
    // Edits before the rename are found under the name the file had then.
    let reply = commit_change(fixture, &pane, edit, &tale);
    let result = &reply["result"];
    assert_eq!(result["kind"], "edited", "{reply}");
    assert_eq!(result["path"], "story.txt", "{reply}");
    let patch = result["patch"].as_str().unwrap();
    assert!(patch.contains("\n-beta\n+BETA\n"), "{reply}");
    assert_eq!(result["bytes"], patch.len(), "{reply}");
    assert_eq!(result["truncated"], false, "{reply}");
    let reply = commit_change(fixture, &pane, top, &tale);
    assert!(reply["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+top one\n+top two\n"));
    let reply = commit_change(fixture, &pane, create, &tale);
    assert_eq!(reply["result"]["kind"], "new", "{reply}");
    assert!(reply["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+alpha\n+beta\n+gamma\n"));
    // A commit this pane was given for another file has no path kept for
    // this one: it is looked up under today's name, where it did nothing.
    let landed = commits(fixture, &pane)["landed"].clone();
    let base = landed
        .as_array()
        .unwrap()
        .iter()
        .find(|commit| commit["subject"] == "snapshot")
        .unwrap()["id"]
        .clone();
    let reply = commit_change(fixture, &pane, &base, &tale);
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_commit_change","id":base,"path":"tale.txt","kind":"none",
            "bytes":0,"truncated":false
        }),
        "{reply}"
    );
}

#[test]
fn one_file_in_a_merge_against_its_first_parent_a_cut_patch_and_a_binary() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/merged");
    repo(&root, "main");
    fs::write(root.join("merged.txt"), "one\ntwo\n").unwrap();
    commit_all(&root, "add merged");
    git(&root, &["switch", "-q", "-c", "side"]);
    fs::write(root.join("merged.txt"), "one\nTWO\n").unwrap();
    commit_all(&root, "side edit");
    git(&root, &["switch", "-q", "main"]);
    fs::write(root.join("main.txt"), "main\n").unwrap();
    commit_all(&root, "main edit");
    git(
        &root,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    let big: String = (0..30_000).map(|n| format!("line {n:040}\n")).collect();
    assert!(big.len() > 1_048_576);
    fs::write(root.join("big.txt"), &big).unwrap();
    fs::write(root.join("blob.bin"), b"\0\x01binary\0").unwrap();
    commit_all(&root, "big and binary");
    let pane = fixture.pane_at(&root);
    let landed = commits(fixture, &pane)["landed"].clone();
    let by_subject = |subject: &str| {
        landed
            .as_array()
            .unwrap()
            .iter()
            .find(|commit| commit["subject"] == subject)
            .unwrap_or_else(|| panic!("{subject}: {landed}"))["id"]
            .clone()
    };
    let merged = found(fixture, &pane, "merged.txt");
    let reply = commit_change(fixture, &pane, &by_subject("merge side"), &merged);
    let result = &reply["result"];
    assert_eq!(result["kind"], "edited", "{reply}");
    assert!(
        result["patch"].as_str().unwrap().contains("\n-two\n+TWO\n"),
        "{reply}"
    );
    let big_id = found(fixture, &pane, "big.txt");
    // A reply of a megabyte is read over the websocket.
    let server = fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let big_commit = by_subject("big and binary");
    let reply = until(|| {
        let reply = ws.request(&request(
            "pane.commit.change",
            json!({"pane_id":pane,"id":big_commit,"file_id":big_id}),
        ));
        (reply["result"]["pending"] != true).then_some(reply)
    });
    let result = &reply["result"];
    assert_eq!(result["kind"], "new", "{reply}");
    assert_eq!(result["truncated"], true, "{reply}");
    let patch = result["patch"].as_str().unwrap();
    assert!(
        patch.len() <= 1_048_576 && patch.ends_with('\n'),
        "{}",
        patch.len()
    );
    assert!(result["bytes"].as_u64().unwrap() > big.len() as u64);
    let blob = found(fixture, &pane, "blob.bin");
    let reply = commit_change(fixture, &pane, &by_subject("big and binary"), &blob);
    let result = &reply["result"];
    assert_eq!(result["binary"], true, "{reply}");
    assert!(result.get("patch").is_none(), "{reply}");
}

#[test]
fn a_path_then_refused_now_is_file_refused_and_a_rename_from_it_answers_new() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = renamed_story(fixture);
    let tale = found(fixture, &pane, "tale.txt");
    let ids = history_ids(&history(fixture, &pane, &tale));
    fixture.reload("extra_secrets = ['story.txt']");
    let ask = |id: &Value| {
        let reply = fixture.request(
            "pane.commit.change",
            json!({"pane_id":pane,"id":id,"file_id":tale}),
        );
        if reply["result"]["pending"] == true {
            commit_change(fixture, &pane, id, &tale)
        } else {
            reply
        }
    };
    // An id given before the rule changed, for a commit under the name
    // refused now.
    let reply = ask(&ids[2]);
    assert_eq!(code(&reply), "file_refused", "{reply}");
    // The rename from it answers the file as that commit made it.
    let reply = ask(&ids[0]);
    assert_additions_only(
        &reply,
        "tale.txt",
        "story.txt",
        "top one\ntop two\nalpha\nBETA\ngamma\n",
    );
}

/// The lines of a near copy: `secret` takes the place of the one line the
/// copy changes.
fn settings(secret: &str) -> String {
    let mut text: String = (1..=12)
        .map(|n| format!("SETTING_{n}=value {n}\n"))
        .collect();
    text.push_str(&format!("PASSWORD={secret}\n"));
    text
}

/// A checkout where `original` is committed first with the line
/// `PASSWORD=<secret>`, then `copy` is added as a near copy of it.
fn copies(
    fixture: &NamedFileServer,
    original: &str,
    secret: &str,
    copy: &str,
    value: &str,
) -> (PathBuf, String) {
    let root = fixture.home.join("proj/copies");
    repo(&root, "main");
    fs::create_dir_all(root.join("conf")).unwrap();
    fs::write(root.join(original), settings(secret)).unwrap();
    commit_all(&root, "settings");
    fs::write(root.join(copy), settings(value)).unwrap();
    commit_all(&root, "samples");
    let pane = fixture.pane_at(&root);
    (root.canonicalize().unwrap(), pane)
}

/// A patch that adds every line of a new file and names no other path.
fn assert_additions_only(reply: &Value, path: &str, other: &str, lines: &str) {
    let result = &reply["result"];
    assert_eq!(result["kind"], "new", "{reply}");
    assert_eq!(result["path"], path, "{reply}");
    assert!(result.get("from").is_none(), "{reply}");
    let patch = result["patch"].as_str().unwrap();
    assert!(!patch.contains(other), "{patch}");
    assert!(!patch.contains("copy from"), "{patch}");
    assert!(patch.contains("--- /dev/null\n"), "{patch}");
    let added: String = lines.lines().map(|line| format!("+{line}\n")).collect();
    assert!(patch.contains(&added), "{patch}");
    for line in patch.lines() {
        assert!(
            !line.starts_with('-') || line == "--- /dev/null",
            "{line}: {patch}"
        );
        assert!(!line.starts_with(' '), "{line}: {patch}");
    }
}

#[test]
fn a_commit_that_adds_a_near_copy_of_a_refused_file_answers_new_with_its_own_lines() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = copies(
        fixture,
        "conf/.env",
        "hunter2-real",
        "sample.conf",
        "changeme",
    );
    let sample = found(fixture, &pane, "sample.conf");
    let ids = history_ids(&history(fixture, &pane, &sample));
    let reply = commit_change(fixture, &pane, &ids[0], &sample);
    assert_additions_only(&reply, "sample.conf", "conf/.env", &settings("changeme"));
    assert!(!reply.to_string().contains("hunter2-real"), "{reply}");
}

#[test]
fn a_commit_that_adds_a_near_copy_of_an_allowed_file_answers_new_with_its_own_lines() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = copies(fixture, "base.conf", "base-only", "copy.conf", "copied");
    let copy = found(fixture, &pane, "copy.conf");
    let ids = history_ids(&history(fixture, &pane, &copy));
    let reply = commit_change(fixture, &pane, &ids[0], &copy);
    assert_additions_only(&reply, "copy.conf", "base.conf", &settings("copied"));
    assert!(!reply.to_string().contains("base-only"), "{reply}");
}

/// The history of a near copy is the commit that made it: a copy is never
/// followed into the file it was copied from, also when that file changes
/// later on a branch the default branch does not hold.
fn assert_history_ends_at_the_copy(original: &str, secret: &str, copy: &str, value: &str) {
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = copies(fixture, original, secret, copy, value);
    git(&root, &["switch", "-q", "-c", "feature"]);
    fs::write(root.join(original), settings("rotated-later")).unwrap();
    commit_all(&root, "rotate the original");
    let id = found(fixture, &pane, copy);
    let reply = history(fixture, &pane, &id);
    let result = &reply["result"];
    let subjects: Vec<&str> = result["commits"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|commit| commit["subject"].as_str().unwrap())
        .collect();
    assert_eq!(subjects, ["samples"], "{reply}");
    assert_eq!(result["more"], false, "{reply}");
    let ids = history_ids(&reply);
    let reply = commit_change(fixture, &pane, &ids[0], &id);
    assert_additions_only(&reply, copy, original, &settings(value));
    // No id was given for the original's commits.
    let reply = card(fixture, &pane, &json!("k_2"));
    assert_eq!(code(&reply), "commit_unknown", "{reply}");
}

#[test]
fn the_history_of_a_near_copy_of_a_refused_file_ends_at_the_copy() {
    let _lock = test_lock();
    assert_history_ends_at_the_copy("conf/.env", "hunter2-real", "sample.conf", "changeme");
}

#[test]
fn the_history_of_a_near_copy_of_an_allowed_file_ends_at_the_copy() {
    let _lock = test_lock();
    assert_history_ends_at_the_copy("base.conf", "base-only", "copy.conf", "copied");
}

#[test]
fn a_renamed_file_edited_later_lists_every_commit_across_both_names() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = renamed_story(fixture);
    fs::write(root.join("tale.txt"), "the end\n").unwrap();
    commit_all(&root, "edit the tale");
    let id = found(fixture, &pane, "tale.txt");
    let reply = history(fixture, &pane, &id);
    let subjects: Vec<&str> = reply["result"]["commits"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|commit| commit["subject"].as_str().unwrap())
        .collect();
    assert_eq!(
        subjects,
        [
            "edit the tale",
            "rename story",
            "add a top",
            "edit beta",
            "create story"
        ],
        "{reply}"
    );
}

#[test]
fn a_rename_with_an_edit_answers_the_patch_between_the_two_names_with_its_context() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/moved");
    repo(&root, "main");
    let lines: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    fs::write(root.join("old.txt"), &lines).unwrap();
    commit_all(&root, "old");
    git(&root, &["mv", "old.txt", "new.txt"]);
    fs::write(root.join("new.txt"), lines.replace("line 5\n", "LINE 5\n")).unwrap();
    commit_all(&root, "move and edit");
    let pane = fixture.pane_at(&root);
    let moved = found(fixture, &pane, "new.txt");
    let ids = history_ids(&history(fixture, &pane, &moved));
    let reply = commit_change(fixture, &pane, &ids[0], &moved);
    let result = &reply["result"];
    assert_eq!(result["kind"], "renamed", "{reply}");
    assert_eq!(result["path"], "new.txt", "{reply}");
    assert_eq!(result["from"], "old.txt", "{reply}");
    let patch = result["patch"].as_str().unwrap();
    assert!(patch.contains("--- a/old.txt\n+++ b/new.txt\n"), "{patch}");
    // Three lines of context on each side of the edit.
    assert!(
        patch
            .contains("\n line 2\n line 3\n line 4\n-line 5\n+LINE 5\n line 6\n line 7\n line 8\n"),
        "{patch}"
    );
    // The name it came from, refused now: the commit made the file, with
    // its own lines.
    fixture.reload("extra_secrets = ['old.txt']");
    let reply = fixture.request(
        "pane.commit.change",
        json!({"pane_id":pane,"id":ids[0],"file_id":moved}),
    );
    let reply = if reply["result"]["pending"] == true {
        commit_change(fixture, &pane, &ids[0], &moved)
    } else {
        reply
    };
    assert_additions_only(
        &reply,
        "new.txt",
        "old.txt",
        &lines.replace("line 5\n", "LINE 5\n"),
    );
}

#[test]
fn a_file_that_replaced_a_folder_answers_its_own_lines_and_nothing_of_the_folder() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/pages");
    repo(&root, "main");
    fs::create_dir_all(root.join("pages")).unwrap();
    fs::write(root.join("pages/one"), "first child\n").unwrap();
    fs::write(root.join("pages/two"), "second child\n").unwrap();
    fs::write(root.join("pages/.env"), "SECRET=leaked-value\n").unwrap();
    commit_all(&root, "folder");
    fs::remove_dir_all(root.join("pages")).unwrap();
    fs::write(root.join("pages"), "page text\nmore text\n").unwrap();
    commit_all(&root, "file");
    let pane = fixture.pane_at(&root);
    let landed = commits(fixture, &pane)["landed"].clone();
    let file_commit = landed
        .as_array()
        .unwrap()
        .iter()
        .find(|commit| commit["subject"] == "file")
        .unwrap_or_else(|| panic!("{landed}"))["id"]
        .clone();
    let pages = found(fixture, &pane, "pages");
    let reply = commit_change(fixture, &pane, &file_commit, &pages);
    assert_additions_only(&reply, "pages", "pages/", "page text\nmore text\n");
    let text = reply.to_string();
    assert!(!text.contains("\\u0000"), "{reply}");
    assert!(!text.contains("child"), "{reply}");
    assert!(
        !text.contains("leaked-value") && !text.contains(".env"),
        "{reply}"
    );
    let patch = reply["result"]["patch"].as_str().unwrap();
    assert_eq!(reply["result"]["bytes"], patch.len(), "{reply}");
}

/// The subjects of a history reply, newest first; the history must say
/// there is no more.
fn whole_history(reply: &Value) -> Vec<String> {
    let result = &reply["result"];
    assert_eq!(result["more"], false, "{reply}");
    result["commits"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|commit| commit["subject"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_near_copy_git_pairs_with_a_refused_file_renamed_beside_it_lists_only_its_own_commit() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/paired");
    repo(&root, "main");
    fs::create_dir_all(root.join("conf")).unwrap();
    fs::write(root.join("conf/.env"), settings("hunter2-real")).unwrap();
    commit_all(&root, "settings");
    fs::write(root.join("conf/.env"), settings("rotated-real")).unwrap();
    commit_all(&root, "rotate");
    git(&root, &["mv", "conf/.env", "conf/prod.env"]);
    fs::write(root.join("sample_a.conf"), settings("changeme")).unwrap();
    commit_all(&root, "samples");
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "sample_a.conf");
    let reply = history(fixture, &pane, &id);
    assert_eq!(whole_history(&reply), ["samples"], "{reply}");
    let ids = history_ids(&reply);
    let reply = commit_change(fixture, &pane, &ids[0], &id);
    assert_additions_only(&reply, "sample_a.conf", ".env", &settings("changeme"));
    assert!(!reply.to_string().contains("real"), "{reply}");
    // No id was given for the refused file's commits.
    let reply = card(fixture, &pane, &json!("k_2"));
    assert_eq!(code(&reply), "commit_unknown", "{reply}");
}

#[test]
fn a_file_where_a_folder_stood_lists_its_own_commits_only() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/gap");
    repo(&root, "main");
    fs::create_dir_all(root.join("gap_dir")).unwrap();
    fs::write(root.join("gap_dir/.env"), "SECRET=leaked-value\n").unwrap();
    fs::write(root.join("gap_dir/one"), "a child\n").unwrap();
    commit_all(&root, "folder");
    fs::write(root.join("gap_dir/.env"), "SECRET=other-value\n").unwrap();
    commit_all(&root, "edit a child");
    fs::remove_dir_all(root.join("gap_dir")).unwrap();
    commit_all(&root, "remove the folder");
    fs::write(root.join("gap_dir"), "gap text\n").unwrap();
    commit_all(&root, "file");
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "gap_dir");
    let reply = history(fixture, &pane, &id);
    assert_eq!(whole_history(&reply), ["file"], "{reply}");
}

#[test]
fn a_file_that_replaced_a_folder_in_one_commit_lists_that_commit_and_answers_it() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/pages");
    repo(&root, "main");
    fs::create_dir_all(root.join("pages")).unwrap();
    fs::write(root.join("pages/one"), "first child\n").unwrap();
    fs::write(root.join("pages/.env"), "SECRET=leaked-value\n").unwrap();
    commit_all(&root, "folder");
    fs::remove_dir_all(root.join("pages")).unwrap();
    fs::write(root.join("pages"), "page text\nmore text\n").unwrap();
    commit_all(&root, "file");
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "pages");
    let reply = history(fixture, &pane, &id);
    assert_eq!(whole_history(&reply), ["file"], "{reply}");
    let ids = history_ids(&reply);
    let reply = commit_change(fixture, &pane, &ids[0], &id);
    assert_additions_only(&reply, "pages", "pages/", "page text\nmore text\n");
}

#[test]
fn the_history_of_a_file_renamed_from_a_refused_name_ends_at_the_rename_which_answers_new() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = renamed_story(fixture);
    fixture.reload("extra_secrets = ['story.txt']");
    let tale = found(fixture, &pane, "tale.txt");
    let reply = history(fixture, &pane, &tale);
    let reply = if reply["result"]["partial"] == true {
        history(fixture, &pane, &tale)
    } else {
        reply
    };
    assert_eq!(whole_history(&reply), ["rename story"], "{reply}");
    let ids = history_ids(&reply);
    let reply = commit_change(fixture, &pane, &ids[0], &tale);
    assert_additions_only(
        &reply,
        "tale.txt",
        "story.txt",
        "top one\ntop two\nalpha\nBETA\ngamma\n",
    );
}

#[test]
fn a_file_deleted_and_made_again_lists_both_lives() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/lives");
    repo(&root, "main");
    fs::write(root.join("life.txt"), "first life\n").unwrap();
    commit_all(&root, "first life");
    fs::remove_file(root.join("life.txt")).unwrap();
    commit_all(&root, "delete");
    fs::write(root.join("life.txt"), "second life\n").unwrap();
    commit_all(&root, "second life");
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "life.txt");
    let reply = history(fixture, &pane, &id);
    assert_eq!(
        whole_history(&reply),
        ["second life", "delete", "first life"],
        "{reply}"
    );
}

/// The id the pane's landed list gives the commit `subject`.
fn landed_id(fixture: &NamedFileServer, pane: &str, subject: &str) -> Value {
    let landed = commits(fixture, pane)["landed"].clone();
    landed
        .as_array()
        .unwrap()
        .iter()
        .find(|commit| commit["subject"] == subject)
        .unwrap_or_else(|| panic!("{subject}: {landed}"))["id"]
        .clone()
}

/// Git's own patch of `path` in `revision`.
fn own_patch(root: &Path, revision: &str, path: &str) -> String {
    git(
        root,
        &[
            "show",
            "--format=",
            "--patch",
            "--root",
            "--abbrev=64",
            "-U3",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            revision,
            "--",
            path,
        ],
    )
}

/// `entry` was `before` and became `after` in the commit `change kind`:
/// its change is both of git's sections for it, the old kind's removal and
/// the new kind's creation, and nothing else.
fn assert_both_kinds(before: impl Fn(&Path), after: impl Fn(&Path), removed: &str, added: &str) {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/kinds");
    repo(&root, "main");
    fs::write(root.join("target.txt"), "the target\n").unwrap();
    before(&root.join("entry"));
    commit_all(&root, "first kind");
    fs::remove_file(root.join("entry")).unwrap();
    after(&root.join("entry"));
    commit_all(&root, "change kind");
    let pane = fixture.pane_at(&root);
    let entry = found(fixture, &pane, "entry");
    let commit = landed_id(fixture, &pane, "change kind");
    let reply = commit_change(fixture, &pane, &commit, &entry);
    let own = own_patch(&root, "HEAD", "entry");
    assert_eq!(
        own.matches("diff --git a/entry b/entry\n").count(),
        2,
        "{own}"
    );
    assert!(own.contains(removed) && own.contains(added), "{own}");
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_commit_change","id":commit,"path":"entry","kind":"edited",
            "patch":own,"bytes":own.len(),"truncated":false
        }),
        "{reply}"
    );
}

#[test]
fn a_link_that_became_a_regular_file_answers_the_links_removal_and_the_files_lines() {
    assert_both_kinds(
        |entry| std::os::unix::fs::symlink("target.txt", entry).unwrap(),
        |entry| fs::write(entry, "its own line\n").unwrap(),
        "\n-target.txt\n",
        "\n+its own line\n",
    );
}

#[test]
fn a_regular_file_that_became_a_link_answers_the_files_removal_and_the_links_target() {
    assert_both_kinds(
        |entry| fs::write(entry, "its own line\n").unwrap(),
        |entry| std::os::unix::fs::symlink("target.txt", entry).unwrap(),
        "\n-its own line\n",
        "\n+target.txt\n",
    );
}

/// The lane's commands of `word` since `offset`.
fn commands_of(stand_in: &StandIn, offset: usize, word: &str) -> Vec<String> {
    settled_calls(stand_in, offset)
        .into_iter()
        .filter(|line| line.contains(&format!(" {word} ")))
        .collect()
}

/// A repository whose own config holds `settings`: one file in one commit
/// still answers a patch whose header names `a/` and `b/`.
fn assert_prefixes_pinned(settings: &[(&str, &str)]) {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/prefixed");
    repo(&root, "main");
    for (key, value) in settings {
        git(&root, &["config", key, value]);
    }
    fs::write(root.join("base.txt"), "original\nedited\n").unwrap();
    commit_all(&root, "edit");
    let pane = fixture.pane_at(&root);
    let base = found(fixture, &pane, "base.txt");
    let commit = landed_id(fixture, &pane, "edit");
    let before = lane_calls(&stand_in).len();
    let reply = commit_change(fixture, &pane, &commit, &base);
    let own = own_patch(&root, "HEAD", "base.txt");
    assert!(own.contains("\n--- a/base.txt\n+++ b/base.txt\n"), "{own}");
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_commit_change","id":commit,"path":"base.txt","kind":"edited",
            "patch":own,"bytes":own.len(),"truncated":false
        }),
        "{reply}"
    );
    let shows = commands_of(&stand_in, before, "show");
    assert!(!shows.is_empty());
    for show in shows {
        assert!(
            show.contains(" --src-prefix=a/ ") && show.contains(" --dst-prefix=b/ "),
            "{show}"
        );
    }
}

#[test]
fn a_repository_without_diff_prefixes_answers_a_commits_patch_with_a_and_b() {
    assert_prefixes_pinned(&[("diff.noprefix", "true")]);
}

#[test]
fn a_repository_with_its_own_diff_prefixes_answers_a_commits_patch_with_a_and_b() {
    assert_prefixes_pinned(&[("diff.srcPrefix", "x/"), ("diff.dstPrefix", "y/")]);
}

#[test]
fn a_repository_that_hides_its_root_commits_diff_still_answers_the_files_creation() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/rootless");
    repo(&root, "main");
    git(&root, &["config", "log.showRoot", "false"]);
    fs::write(root.join("base.txt"), "original\nedited\n").unwrap();
    commit_all(&root, "edit");
    let pane = fixture.pane_at(&root);
    let base = found(fixture, &pane, "base.txt");
    let before = lane_calls(&stand_in).len();
    let ids = history_ids(&history(fixture, &pane, &base));
    let [_edit, create] = &ids[..] else {
        panic!("{ids:?}")
    };
    let reply = commit_change(fixture, &pane, create, &base);
    let own = own_patch(&root, "HEAD~1", "base.txt");
    assert!(own.contains("\n+original\n"), "{own}");
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_commit_change","id":create,"path":"base.txt","kind":"new",
            "patch":own,"bytes":own.len(),"truncated":false
        }),
        "{reply}"
    );
    // The file's log and the commit's show.
    let commands: Vec<String> = commands_of(&stand_in, before, "log")
        .into_iter()
        .filter(|command| command.contains(" --follow "))
        .chain(commands_of(&stand_in, before, "show"))
        .collect();
    assert_eq!(commands.len(), 2, "{commands:?}");
    for command in commands {
        assert!(command.contains(" --root "), "{command}");
    }
}

// A named file is read in the checkout it lies in.

/// The id of a file the pane printed.
fn named_id(fixture: &NamedFileServer, pane: &str, path: &Path) -> Value {
    name_file(fixture, pane, path);
    let read = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
    );
    let printed = path.display().to_string();
    read["result"]["read"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file.to_string().contains(&printed))
        .unwrap_or_else(|| panic!("{printed}: {read}"))["id"]
        .clone()
}

/// A repository at `root` with `file` committed as `subject`; `file` holds
/// the name `gizmo` once.
fn gizmo_repository(root: &Path, file: &str, subject: &str) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    fs::write(root.join(file), "a gizmo here\n").unwrap();
    git(root, &["add", file]);
    git(root, &["commit", "-qm", subject]);
}

/// The line, history, commit change, Find name and related calls all read
/// the named file in the checkout named `checkout`.
fn assert_read_where_it_lies(
    fixture: &NamedFileServer,
    pane: &str,
    id: &Value,
    file: &str,
    subject: &str,
    checkout: &str,
) {
    let reply = line_change(fixture, pane, id, 1);
    assert_eq!(reply["result"]["commit"]["subject"], subject, "{reply}");
    let reply = history(fixture, pane, id);
    let commits = reply["result"]["commits"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(commits[0]["subject"], subject, "{reply}");
    let ids = history_ids(&reply);
    let reply = commit_change(fixture, pane, &ids[0], id);
    assert_eq!(reply["result"]["path"], file, "{reply}");
    assert!(
        reply["result"]["patch"]
            .as_str()
            .is_some_and(|patch| patch.contains("+a gizmo here\n")),
        "{reply}"
    );
    let reply = find(fixture, pane, "gizmo", id);
    assert_eq!(rows(&reply), [(file.to_owned(), 1, false)], "{reply}");
    assert_eq!(reply["result"]["total"], 1, "{reply}");
    assert_eq!(reply["result"]["checkout"]["name"], checkout, "{reply}");
    let reply = complete(
        fixture,
        "pane.file.related",
        json!({"pane_id":pane,"file_id":id}),
    );
    assert_eq!(reply["result"]["checkout"]["name"], checkout, "{reply}");
    assert!(reply["result"].get("reason").is_none(), "{reply}");
}

#[test]
fn a_named_file_in_a_linked_worktree_is_read_in_that_worktree() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/main");
    repo(&root, "main");
    let worktree = fixture.home.join("proj/main-wt");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            worktree.to_str().unwrap(),
        ],
    );
    fs::write(worktree.join("topic.txt"), "a gizmo here\n").unwrap();
    git(&worktree, &["add", "topic.txt"]);
    git(&worktree, &["commit", "-qm", "topic work"]);
    let pane = fixture.pane_at(&root);
    let worktree = worktree.canonicalize().unwrap();
    let id = named_id(fixture, &pane, &worktree.join("topic.txt"));
    assert_read_where_it_lies(fixture, &pane, &id, "topic.txt", "topic work", "main-wt");
}

#[test]
fn a_named_file_in_a_repository_reached_only_through_it_is_read_there() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = story(fixture);
    let second = fixture.home.join("proj/second");
    gizmo_repository(&second, "second.txt", "second work");
    let second = second.canonicalize().unwrap();
    let id = named_id(fixture, &pane, &second.join("second.txt"));
    assert_read_where_it_lies(fixture, &pane, &id, "second.txt", "second work", "second");
}

#[test]
fn a_named_file_in_a_repository_nested_in_the_panes_checkout_is_read_in_the_nearest() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let outer = fixture.home.join("proj/outer");
    repo(&outer, "main");
    let inner = outer.join("inner");
    gizmo_repository(&inner, "inner.txt", "inner work");
    let pane = fixture.pane_at(&outer);
    let inner = inner.canonicalize().unwrap();
    let id = named_id(fixture, &pane, &inner.join("inner.txt"));
    assert_read_where_it_lies(fixture, &pane, &id, "inner.txt", "inner work", "inner");
}

#[test]
fn a_named_file_in_a_repository_whose_git_folder_is_refused_has_no_checkout() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = story(fixture);
    let hidden = fixture.home.join("proj/hidden");
    fs::create_dir_all(&hidden).unwrap();
    fs::create_dir_all(fixture.home.join(".ssh")).unwrap();
    let store = fixture.home.join(".ssh/hidden.git");
    git(
        &hidden,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            store.to_str().unwrap(),
        ],
    );
    git(&hidden, &["config", "user.name", "Test"]);
    git(&hidden, &["config", "user.email", "test@example.invalid"]);
    fs::write(hidden.join("hidden.txt"), "a gizmo here\n").unwrap();
    git(&hidden, &["add", "hidden.txt"]);
    git(&hidden, &["commit", "-qm", "hidden work"]);
    let hidden = hidden.canonicalize().unwrap();
    let id = named_id(fixture, &pane, &hidden.join("hidden.txt"));
    let reply = line_change(fixture, &pane, &id, 1);
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","checkout":null,"reason":"no_checkout"}),
        "{reply}"
    );
    let reply = history(fixture, &pane, &id);
    assert_eq!(reply["result"]["reason"], "no_checkout", "{reply}");
    assert!(!reply.to_string().contains("hidden work"), "{reply}");
}

#[test]
#[ignore = "manual timing sample"]
fn measure_a_named_file_in_another_checkout_against_one_in_the_panes_own() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/main");
    gizmo_repository(&root, "own.txt", "own work");
    let worktree = fixture.home.join("proj/main-wt");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            worktree.to_str().unwrap(),
        ],
    );
    fs::write(worktree.join("topic.txt"), "a gizmo here\n").unwrap();
    git(&worktree, &["add", "topic.txt"]);
    git(&worktree, &["commit", "-qm", "topic work"]);
    let pane = fixture.pane_at(&root);
    let root = root.canonicalize().unwrap();
    let worktree = worktree.canonicalize().unwrap();
    for (label, path) in [
        ("own checkout", root.join("own.txt")),
        ("linked worktree", worktree.join("topic.txt")),
    ] {
        let id = named_id(fixture, &pane, &path);
        let version = version(fixture, &pane, &id);
        sample(
            &stand_in,
            "pane.line.change",
            json!({"pane_id":pane,"file_id":id,"line":1,"version":version}),
            &format!("{label} line change cold"),
        );
        sample(
            &stand_in,
            "pane.file.history",
            json!({"pane_id":pane,"file_id":id}),
            &format!("{label} history cold"),
        );
        sample(
            &stand_in,
            "pane.name.find",
            json!({"pane_id":pane,"name":"gizmo","file_id":id}),
            &format!("{label} find name cold"),
        );
        sample(
            &stand_in,
            "pane.file.related",
            json!({"pane_id":pane,"file_id":id}),
            &format!("{label} related cold"),
        );
        sample(
            &stand_in,
            "pane.file.history",
            json!({"pane_id":pane,"file_id":id}),
            &format!("{label} history warm"),
        );
    }
}

// Find name.

/// A checkout with lines that hold `widget` in the ways the ranking tells
/// apart. The pane names it in `use.txt`.
fn widgets(fixture: &NamedFileServer) -> (PathBuf, String) {
    let root = fixture.home.join("proj/widgets");
    repo(&root, "main");
    let keywords = [
        "function",
        "fn",
        "def",
        "class",
        "struct",
        "enum",
        "trait",
        "interface",
        "type",
        "const",
        "let",
        "var",
        "static",
        "impl",
        "func",
        "fun",
        "object",
        "module",
        "mod",
        "macro_rules!",
    ];
    let mut defs: String = keywords
        .iter()
        .map(|keyword| format!("    {keyword}  widget\n"))
        .collect();
    defs.push_str("widget(1)\n");
    defs.push_str("  export widget: number\n");
    defs.push_str("pub async widget = 1\n");
    defs.push_str("\tpublic private protected default widget(\n");
    // Not definitions by the rule.
    defs.push_str("call widget here\n");
    defs.push_str("widget=1\n");
    defs.push_str("export call widget(\n");
    fs::create_dir_all(root.join("lib")).unwrap();
    fs::write(root.join("lib/defs.txt"), defs).unwrap();
    fs::write(
        root.join("use.txt"),
        "first widget\nnothing\nsecond widget\n",
    )
    .unwrap();
    fs::write(root.join("a.txt"), "(widget)\nwidget.\n").unwrap();
    // Not whole words or another case.
    fs::write(
        root.join("b.txt"),
        "Widget\nwidgets\nmy_widget\nwidget2\nxwidget\n",
    )
    .unwrap();
    commit_all(&root, "widgets");
    let pane = fixture.pane_at(&root);
    (root.canonicalize().unwrap(), pane)
}

fn rows(reply: &Value) -> Vec<(String, u64, bool)> {
    reply["result"]["matches"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|row| {
            (
                row["path"].as_str().unwrap().to_owned(),
                row["line"].as_u64().unwrap(),
                row["definition"] == true,
            )
        })
        .collect()
}

#[test]
fn find_name_ranks_definitions_then_the_tapped_file_then_path_and_line() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = widgets(fixture);
    let tapped = found(fixture, &pane, "use.txt");
    let reply = find(fixture, &pane, "widget", &tapped);
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_name_find", "{reply}");
    assert_eq!(result["checkout"]["name"], "widgets", "{reply}");
    let mut expected: Vec<_> = (1..=24)
        .map(|line| ("lib/defs.txt".to_owned(), line, true))
        .collect();
    expected.extend([
        ("use.txt".to_owned(), 1, false),
        ("use.txt".to_owned(), 3, false),
        ("a.txt".to_owned(), 1, false),
        ("a.txt".to_owned(), 2, false),
        ("lib/defs.txt".to_owned(), 25, false),
        ("lib/defs.txt".to_owned(), 26, false),
        ("lib/defs.txt".to_owned(), 27, false),
    ]);
    assert_eq!(rows(&reply), expected, "{reply}");
    assert_eq!(result["total"], expected.len(), "{reply}");
    assert!(result.get("total_capped").is_none(), "{reply}");
    assert_eq!(result["partial"], false);
    let first = &result["matches"][0];
    assert_eq!(first["text"], "    function  widget", "{reply}");
    assert!(first["id"].as_str().unwrap().starts_with("g_"), "{first}");
    assert_eq!(first["printed"], "lib/defs.txt");
    assert!(result["matches"][24].get("definition").is_none(), "{reply}");
    // A row opens its file by the id it carries.
    let opened = fixture.request(
        "pane.file.stat",
        json!({"pane_id":pane,"file_id":first["id"]}),
    );
    assert_eq!(opened["result"]["type"], "pane_file_stat", "{opened}");
    // The letter case is kept.
    let reply = find(fixture, &pane, "Widget", &tapped);
    assert_eq!(rows(&reply), [("b.txt".to_owned(), 1, false)], "{reply}");
}

#[test]
fn find_name_keeps_a_refused_file_out_of_the_search_the_rows_and_the_count() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    fs::create_dir_all(root.join("vault")).unwrap();
    for n in 0..3 {
        fs::write(root.join(format!("vault/key{n}.txt")), "widget\n").unwrap();
    }
    fs::write(root.join("hidden.txt"), "widget\nwidget\n").unwrap();
    commit_all(&root, "secrets");
    fixture.reload("extra_secrets = ['hidden.txt', 'vault']");
    let tapped = found(fixture, &pane, "use.txt");
    let before = lane_calls(&stand_in).len();
    let reply = find(fixture, &pane, "widget", &tapped);
    assert_eq!(reply["result"]["total"], 31, "{reply}");
    assert!(
        rows(&reply)
            .iter()
            .all(|(path, ..)| path != "hidden.txt" && !path.starts_with("vault")),
        "{reply}"
    );
    let calls = settled_calls(&stand_in, before);
    let grep: Vec<_> = calls
        .iter()
        .filter(|line| line.contains(" grep "))
        .collect();
    assert_eq!(grep.len(), 1, "{calls:?}");
    // The refused file and the folder whose every file is refused are left
    // out of what git is asked to search.
    assert!(grep[0].contains(" :(top,exclude)hidden.txt"), "{grep:?}");
    assert!(grep[0].contains(" :(top,exclude)vault"), "{grep:?}");
    assert!(!grep[0].contains("key0"), "{grep:?}");
    // With no refused file nothing is left out.
    fixture.reload("");
    let before = lane_calls(&stand_in).len();
    let reply = find(fixture, &pane, "widget", &tapped);
    assert_eq!(reply["result"]["total"], 36, "{reply}");
    let calls = settled_calls(&stand_in, before);
    assert!(
        calls
            .iter()
            .any(|line| line.contains(" grep ") && !line.contains("exclude")),
        "{calls:?}"
    );
}

#[test]
fn find_name_counts_to_its_bound_and_says_the_count_was_capped() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_FIND_COUNT_LIMIT", "5")]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    let tapped = found(fixture, &pane, "use.txt");
    let reply = find(fixture, &pane, "widget", &tapped);
    assert_eq!(reply["result"]["total"], 5, "{reply}");
    assert_eq!(reply["result"]["total_capped"], true, "{reply}");
    assert!(rows(&reply).len() <= 5, "{reply}");
    // A count at the bound is whole.
    fs::write(root.join("few.txt"), "gadget\n".repeat(5)).unwrap();
    commit_all(&root, "few");
    let reply = find(fixture, &pane, "gadget", &tapped);
    assert_eq!(reply["result"]["total"], 5, "{reply}");
    assert!(reply["result"].get("total_capped").is_none(), "{reply}");
}

#[test]
fn find_name_lists_two_hundred_rows_with_the_true_total() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    fs::write(root.join("many.txt"), "gizmo here\n".repeat(250)).unwrap();
    commit_all(&root, "many");
    let tapped = found(fixture, &pane, "use.txt");
    let reply = find(fixture, &pane, "gizmo", &tapped);
    assert_eq!(rows(&reply).len(), 200, "{reply}");
    assert_eq!(reply["result"]["total"], 250);
    assert!(reply["result"].get("total_capped").is_none());
}

#[test]
fn find_name_takes_each_allowed_character_and_refuses_other_shapes() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    fs::write(
        root.join("names.txt"),
        "use $el here\nuse a_b here\nuse data-id here\nuse x.y here\nuse xzy here\n\
         use ab9 here\nuse héllo here\n",
    )
    .unwrap();
    commit_all(&root, "names");
    let tapped = found(fixture, &pane, "use.txt");
    for (name, line) in [
        ("$el", 1),
        ("a_b", 2),
        ("data-id", 3),
        ("x.y", 4),
        ("ab9", 6),
        ("héllo", 7),
    ] {
        let reply = find(fixture, &pane, name, &tapped);
        assert_eq!(
            rows(&reply),
            [("names.txt".to_owned(), line, false)],
            "{name}: {reply}"
        );
    }
    let long = "a".repeat(129);
    for name in [
        "", "a", &long, "-x", ".x", "a b", "a/b", "a*b", "a(b", "a\"b", "a'b", "a\nb", "a\u{7}b",
        "a\\b", "a:b",
    ] {
        let before = lane_calls(&stand_in).len();
        let reply = fixture.request(
            "pane.name.find",
            json!({"pane_id":pane,"name":name,"file_id":tapped}),
        );
        assert_eq!(code(&reply), "invalid_params", "{name:?}: {reply}");
        assert_eq!(settled_calls(&stand_in, before), Vec::<String>::new());
    }
    let exact = "a".repeat(128);
    let reply = find(fixture, &pane, &exact, &tapped);
    assert_eq!(reply["result"]["total"], 0, "{reply}");
}

#[test]
fn find_name_never_searches_a_binary_or_an_untracked_file() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    fs::write(root.join("blob.bin"), b"\0sprocket\nsprocket\n").unwrap();
    fs::write(root.join("text.txt"), "sprocket\n").unwrap();
    commit_all(&root, "blob");
    fs::write(root.join("loose.txt"), "sprocket\n").unwrap();
    let tapped = found(fixture, &pane, "use.txt");
    let reply = find(fixture, &pane, "sprocket", &tapped);
    assert_eq!(rows(&reply), [("text.txt".to_owned(), 1, false)], "{reply}");
    assert_eq!(reply["result"]["total"], 1);
}

#[test]
fn find_name_cuts_a_long_line_around_the_name_on_a_character() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    let mut line = b"x".repeat(2000);
    line.extend_from_slice(b" \xff\xfe\xe2\x82 cog \xe9");
    line.extend_from_slice(&"é".repeat(1000).into_bytes());
    line.push(b'\n');
    fs::write(root.join("long.txt"), &line).unwrap();
    fs::write(root.join("short.txt"), b"a \xff cog\n").unwrap();
    commit_all(&root, "long");
    let tapped = found(fixture, &pane, "use.txt");
    let reply = find(fixture, &pane, "cog", &tapped);
    let matches = reply["result"]["matches"].as_array().unwrap();
    let text = matches[0]["text"].as_str().unwrap();
    assert_eq!(matches[0]["path"], "long.txt", "{reply}");
    assert!(text.len() <= 240, "{}", text.len());
    assert!(text.contains(" cog "), "{text}");
    assert!(text.starts_with('…') && text.ends_with('…'), "{text}");
    assert!(text.contains('\u{fffd}'), "{text}");
    let short = matches[1]["text"].as_str().unwrap();
    assert_eq!(short, "a \u{fffd} cog", "{reply}");
}

/// Where a tracked folder's link leads in the linked-folder fixtures.
#[derive(Clone, Copy)]
enum LinkTo {
    /// A folder outside the area the server allows.
    Outside,
    /// A folder inside the allowed area, outside the checkout: the file's
    /// real path is not its spelling.
    Inside,
}

struct Linked {
    stand_in: StandIn,
    root: PathBuf,
    pane: String,
    tapped: Value,
    target: PathBuf,
}

/// A checkout with `deep/inner.txt` (the name `widget` on two lines and
/// `sprocket` on one), `x.txt` and `y.txt` (`widget` on three lines in all)
/// and a tracked `link.txt`. The folder `deep` sorts first, so its lines
/// would be read before the allowed ones. Nothing is linked yet.
fn linked(link_to: LinkTo, extra_env: &[(&str, &str)]) -> Linked {
    let mut env = vec![("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")];
    env.extend_from_slice(extra_env);
    let stand_in = stand_in(&env);
    let fixture = &stand_in.fixture;
    let inner = "widget\nwidget here\nsprocket\n";
    let target = match link_to {
        LinkTo::Outside => fixture.home.parent().unwrap().join("outside"),
        LinkTo::Inside => fixture.home.join("elsewhere"),
    };
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("inner.txt"), inner).unwrap();
    let root = fixture.home.join("proj/linked");
    repo(&root, "main");
    fs::create_dir_all(root.join("deep")).unwrap();
    fs::write(root.join("deep/inner.txt"), inner).unwrap();
    fs::write(root.join("x.txt"), "widget one\nwidget two\n").unwrap();
    fs::write(root.join("y.txt"), "the widget\n").unwrap();
    fs::write(root.join("link.txt"), "plain\n").unwrap();
    commit_all(&root, "linked");
    let pane = fixture.pane_at(&root);
    let root = root.canonicalize().unwrap();
    let tapped = found(fixture, &pane, "y.txt");
    Linked {
        stand_in,
        root,
        pane,
        tapped,
        target,
    }
}

impl Linked {
    /// Replaces the tracked folder `deep` by a link to the target folder,
    /// and the tracked file `link.txt` by a link to the target's file.
    fn link(&self) {
        fs::remove_dir_all(self.root.join("deep")).unwrap();
        std::os::unix::fs::symlink(&self.target, self.root.join("deep")).unwrap();
        fs::remove_file(self.root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(self.target.join("inner.txt"), self.root.join("link.txt"))
            .unwrap();
    }

    fn find(&self, name: &str) -> Value {
        find(&self.stand_in.fixture, &self.pane, name, &self.tapped)
    }
}

fn allowed_rows() -> Vec<(String, u64, bool)> {
    // The tapped file's row comes first.
    vec![
        ("y.txt".to_owned(), 1, false),
        ("x.txt".to_owned(), 1, false),
        ("x.txt".to_owned(), 2, false),
    ]
}

/// A file reached through a linked folder adds neither rows nor lines: the
/// name that stands only there answers nothing at all.
fn assert_linked_file_counts_nothing(linked: &Linked) {
    let reply = linked.find("widget");
    assert_eq!(rows(&reply), allowed_rows(), "{reply}");
    assert_eq!(reply["result"]["total"], 3, "{reply}");
    assert!(reply["result"].get("total_capped").is_none(), "{reply}");
    let reply = linked.find("sprocket");
    assert_eq!(rows(&reply), [], "{reply}");
    assert_eq!(reply["result"]["total"], 0, "{reply}");
    assert!(reply["result"].get("total_capped").is_none(), "{reply}");
    assert_eq!(reply["result"]["partial"], false, "{reply}");
}

#[test]
fn find_name_counts_no_line_of_a_file_behind_a_folder_linked_out_of_the_area() {
    let _lock = test_lock();
    let linked = linked(LinkTo::Outside, &[]);
    linked.link();
    assert_linked_file_counts_nothing(&linked);
}

#[test]
fn find_name_counts_no_line_of_a_file_whose_real_path_is_not_its_spelling() {
    let _lock = test_lock();
    let linked = linked(LinkTo::Inside, &[]);
    linked.link();
    assert_linked_file_counts_nothing(&linked);
}

#[test]
fn find_name_spends_its_count_bound_on_allowed_lines_only() {
    let _lock = test_lock();
    let linked = linked(LinkTo::Outside, &[("HERDR_TEST_FIND_COUNT_LIMIT", "3")]);
    linked.link();
    let reply = linked.find("widget");
    assert_eq!(rows(&reply), allowed_rows(), "{reply}");
    assert_eq!(reply["result"]["total"], 3, "{reply}");
    assert!(reply["result"].get("total_capped").is_none(), "{reply}");
    // More lines of the refused file than rows are kept, each ranked ahead
    // of the allowed line as a definition: the allowed row stays.
    fs::write(linked.target.join("inner.txt"), "fn gizmo\n".repeat(600)).unwrap();
    fs::write(linked.root.join("y.txt"), "the widget\na gizmo\n").unwrap();
    let reply = linked.find("gizmo");
    assert_eq!(rows(&reply), [("y.txt".to_owned(), 2, false)], "{reply}");
    assert_eq!(reply["result"]["total"], 1, "{reply}");
}

#[test]
fn find_name_served_again_drops_the_rows_of_a_file_refused_since_and_keeps_its_count() {
    let _lock = test_lock();
    let linked = linked(LinkTo::Outside, &[]);
    let reply = linked.find("widget");
    let searched = Instant::now();
    assert_eq!(reply["result"]["total"], 5, "{reply}");
    assert_eq!(rows(&reply).len(), 5, "{reply}");
    let before = lane_calls(&linked.stand_in).len();
    linked.link();
    // Asked again inside the time a search is kept: the kept search is
    // served. Its count speaks of the lines of files allowed when they
    // were read; the rows of the file refused now are gone.
    let reply = linked.find("widget");
    assert_eq!(rows(&reply), allowed_rows(), "{reply}");
    assert_eq!(reply["result"]["total"], 5, "{reply}");
    assert!(reply["result"]["age_ms"].as_u64().unwrap() > 0, "{reply}");
    let calls = settled_calls(&linked.stand_in, before);
    assert!(
        !calls.iter().any(|line| line.contains(" grep ")),
        "{calls:?}"
    );
    // Once the kept time is over, a new search counts nothing of it.
    if let Some(left) = Duration::from_millis(10_500).checked_sub(searched.elapsed()) {
        thread::sleep(left);
    }
    let reply = linked.find("widget");
    assert_eq!(rows(&reply), allowed_rows(), "{reply}");
    assert_eq!(reply["result"]["total"], 3, "{reply}");
    assert!(reply["result"].get("total_capped").is_none(), "{reply}");
}

#[test]
fn find_name_rows_of_crlf_lines_hold_no_line_end() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    fs::write(root.join("crlf.txt"), "h\u{e9} doohickey\r\ndoohickey\r\n").unwrap();
    commit_all(&root, "crlf");
    let tapped = found(fixture, &pane, "use.txt");
    let reply = find(fixture, &pane, "doohickey", &tapped);
    let texts: Vec<&str> = reply["result"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["h\u{e9} doohickey", "doohickey"], "{reply}");
    assert_eq!(reply["result"]["total"], 2, "{reply}");
}

/// The older question's git ends well before the 5-second lease of its
/// pane would have ended it.
fn gone_before_the_lease_ends(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the older git outlived the newer question"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_newest_find_of_a_pane_wins_and_the_older_git_is_gone() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = widgets(fixture);
    let tapped = found(fixture, &pane, "use.txt");
    // Learn the checkout and the tracked paths first.
    find(fixture, &pane, "widget", &tapped);
    fs::write(root.join(".git/stall-grep"), "").unwrap();
    let before = lane_calls(&stand_in).len();
    let first = fixture.request(
        "pane.name.find",
        json!({"pane_id":pane,"name":"nothing","file_id":tapped}),
    );
    assert_eq!(first["result"]["partial"], true, "{first}");
    let older = stand_in.child_matching(before, |line| line.contains(" grep "));
    assert!(alive(older));
    let second = fixture.request(
        "pane.name.find",
        json!({"pane_id":pane,"name":"second","file_id":tapped}),
    );
    assert_eq!(second["result"]["partial"], true, "{second}");
    gone_before_the_lease_ends(older);
    fs::remove_file(root.join(".git/stall-grep")).unwrap();
    let reply = find(fixture, &pane, "second", &tapped);
    assert_eq!(rows(&reply), [("use.txt".to_owned(), 3, false)], "{reply}");
}

#[test]
fn the_newest_line_question_of_a_pane_wins_and_the_older_git_is_gone() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    line_change(fixture, &pane, &id, 1);
    let current = version(fixture, &pane, &id);
    fs::write(root.join(".git/stall-blame"), "").unwrap();
    let before = lane_calls(&stand_in).len();
    let ask = |line: u64| {
        fixture.request(
            "pane.line.change",
            json!({"pane_id":pane,"file_id":id,"line":line,"version":current}),
        )
    };
    assert_eq!(ask(3)["result"]["pending"], true);
    let older = stand_in.child_matching(before, |line| line.contains(" blame "));
    assert!(alive(older));
    assert_eq!(ask(4)["result"]["pending"], true);
    gone_before_the_lease_ends(older);
    fs::remove_file(root.join(".git/stall-blame")).unwrap();
    let reply = line_change(fixture, &pane, &id, 4);
    assert_eq!(reply["result"]["line_then"], 2, "{reply}");
}

#[test]
fn each_pending_and_not_known_yet_reply_is_exact() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = renamed_story(fixture);
    let tale = found(fixture, &pane, "tale.txt");
    let ids = history_ids(&history(fixture, &pane, &tale));
    let current = version(fixture, &pane, &tale);
    let git_dir = root.join(".git");

    fs::write(git_dir.join("stall-blame"), "").unwrap();
    let reply = fixture.request(
        "pane.line.change",
        json!({"pane_id":pane,"file_id":tale,"line":2,"version":current}),
    );
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","line":2,"pending":true,"retry_ms":500})
    );
    fs::remove_file(git_dir.join("stall-blame")).unwrap();

    fs::write(git_dir.join("stall-show"), "").unwrap();
    let reply = fixture.request(
        "pane.commit.change",
        json!({"pane_id":pane,"id":ids[1],"file_id":tale}),
    );
    assert_eq!(
        reply["result"],
        json!({"type":"pane_commit_change","id":ids[1],"pending":true,"retry_ms":500})
    );
    fs::remove_file(git_dir.join("stall-show")).unwrap();

    fs::write(root.join("moved.txt"), "head moves\n").unwrap();
    commit_all(&root, "move head");
    fs::write(git_dir.join("stall-history"), "").unwrap();
    let reply = fixture.request("pane.file.history", json!({"pane_id":pane,"file_id":tale}));
    assert_eq!(
        reply["result"],
        json!({"type":"pane_file_history","partial":true,"age_ms":0,"took_ms":0,"retry_ms":500})
    );
    fs::remove_file(git_dir.join("stall-history")).unwrap();

    let checkout = history(fixture, &pane, &tale);
    assert!(checkout["result"]["commits"].is_array());
    find(fixture, &pane, "alpha", &tale);
    fs::write(git_dir.join("stall-grep"), "").unwrap();
    let reply = fixture.request(
        "pane.name.find",
        json!({"pane_id":pane,"name":"gamma","file_id":tale}),
    );
    let known = reply["result"]["checkout"].clone();
    assert_eq!(known["name"], "story", "{reply}");
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_name_find","checkout":known,"matches":[],"total":0,
            "partial":true,"age_ms":0,"took_ms":0,"retry_ms":500
        })
    );
    fs::remove_file(git_dir.join("stall-grep")).unwrap();

    // Before the checkout's facts are known.
    let other = fixture.home.join("proj/fresh");
    repo(&other, "main");
    let fresh = fixture.pane_at(&other);
    let base = found(fixture, &fresh, "base.txt");
    fs::write(other.join("moved.txt"), "head moves\n").unwrap();
    commit_all(&other, "move head");
    let stall = other.join(".git/stall");
    fs::write(&stall, "").unwrap();
    let reply = fixture.request(
        "pane.name.find",
        json!({"pane_id":fresh,"name":"original","file_id":base}),
    );
    fs::remove_file(stall).unwrap();
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_name_find","checkout":null,"matches":[],"total":0,
            "partial":true,"age_ms":0,"took_ms":0,"retry_ms":500
        })
    );
    let ready = find(fixture, &fresh, "original", &base);
    assert_eq!(ready["result"]["checkout"]["name"], "fresh", "{ready}");
    assert_eq!(ready["result"]["total"], 1, "{ready}");
}

/// The four calls with a file id and a commit id the pane can no longer
/// use answer as ids never given.
fn assert_left(fixture: &NamedFileServer, pane: &str, file_id: &Value, commit: &Value) {
    let reply = fixture.request(
        "pane.line.change",
        json!({"pane_id":pane,"file_id":file_id,"line":1,"version":"v_none"}),
    );
    assert_eq!(
        reply["result"],
        json!({"type":"pane_line_change","checkout":null,"reason":"no_checkout"}),
        "{reply}"
    );
    let reply = fixture.request(
        "pane.file.history",
        json!({"pane_id":pane,"file_id":file_id}),
    );
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_file_history","checkout":null,"commits":[],"more":false,
            "partial":false,"age_ms":0,"took_ms":0,"reason":"no_checkout"
        }),
        "{reply}"
    );
    let reply = fixture.request(
        "pane.name.find",
        json!({"pane_id":pane,"name":"alpha","file_id":file_id}),
    );
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_name_find","checkout":null,"matches":[],"total":0,
            "partial":false,"age_ms":0,"took_ms":0,"reason":"no_checkout"
        }),
        "{reply}"
    );
    let never = fixture.request(
        "pane.commit.change",
        json!({"pane_id":pane,"id":"k_ffffffffffff","file_id":file_id}),
    );
    let reply = fixture.request(
        "pane.commit.change",
        json!({"pane_id":pane,"id":commit,"file_id":file_id}),
    );
    assert_eq!(code(&reply), "commit_unknown", "{reply}");
    assert_eq!(reply["error"], never["error"], "{reply}");
}

#[test]
fn ids_of_a_repository_the_pane_left_answer_as_never_given() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (_root, pane) = story(fixture);
    let id = found(fixture, &pane, "story.txt");
    let commit = history_ids(&history(fixture, &pane, &id))[0].clone();
    let away = fixture.home.join("away");
    fs::create_dir_all(&away).unwrap();
    move_pane(fixture, &pane, &away);
    assert_left(fixture, &pane, &id, &commit);
}

#[test]
fn the_panes_own_checkout_in_a_folder_named_token_answers_every_call() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/token");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "original\nsecond\n").unwrap();
    commit_all(&root, "second line");
    let pane = fixture.pane_at(&root);
    let id = found(fixture, &pane, "base.txt");
    let reply = line_change(fixture, &pane, &id, 2);
    assert_eq!(
        reply["result"]["commit"]["subject"], "second line",
        "{reply}"
    );
    let ids = history_ids(&history(fixture, &pane, &id));
    assert_eq!(ids.len(), 2);
    let reply = commit_change(fixture, &pane, &ids[0], &id);
    assert_eq!(reply["result"]["kind"], "edited", "{reply}");
    let reply = find(fixture, &pane, "second", &id);
    assert_eq!(rows(&reply), [("base.txt".to_owned(), 2, false)], "{reply}");
}

#[test]
fn an_answer_whose_git_work_ends_between_two_asks_is_answered_by_the_next() {
    let _lock = test_lock();
    for delay in ["0.3", "0.45"] {
        let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
        let fixture = &stand_in.fixture;
        let (root, pane) = renamed_story(fixture);
        let tale = found(fixture, &pane, "tale.txt");
        let current = version(fixture, &pane, &tale);
        // Learn the checkout's facts before git is slowed.
        complete(fixture, "pane.commits", json!({"pane_id":pane}));
        let gate = stand_in.log.parent().unwrap().join("delay-every");
        fs::write(&gate, delay).unwrap();
        let ids = history_ids(&history(fixture, &pane, &tale));
        for (method, params, command) in [
            (
                "pane.line.change",
                json!({"pane_id":pane,"file_id":tale,"line":3,"version":current}),
                " blame ",
            ),
            (
                "pane.commit.change",
                json!({"pane_id":pane,"id":ids[2],"file_id":tale}),
                " show ",
            ),
            (
                "pane.name.find",
                json!({"pane_id":pane,"name":"alpha","file_id":tale}),
                " grep ",
            ),
        ] {
            let before = lane_calls(&stand_in).len();
            let reply = complete(fixture, method, params);
            assert!(reply.get("result").is_some(), "{reply}");
            let calls = settled_calls(&stand_in, before);
            let runs = calls.iter().filter(|line| line.contains(command)).count();
            assert_eq!(runs, 1, "{delay} {method}: {calls:?}");
        }
        fs::write(root.join("moved.txt"), "moved\n").unwrap();
        commit_all(&root, "move head");
        let before = lane_calls(&stand_in).len();
        history(fixture, &pane, &tale);
        let calls = settled_calls(&stand_in, before);
        let logs = calls.iter().filter(|line| line.contains(" log ")).count();
        assert_eq!(logs, 2, "{delay} history: {calls:?}");
        fs::remove_file(&gate).unwrap();
        lane_quiet(&stand_in);
    }
}

#[test]
fn the_new_calls_leave_the_index_file_byte_for_byte() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = renamed_story(fixture);
    let tale = found(fixture, &pane, "tale.txt");
    fs::File::open(root.join("tale.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000)))
        .unwrap();
    let index = root.join(".git/index");
    let before = fs::read(&index).unwrap();
    line_change(fixture, &pane, &tale, 3);
    let ids = history_ids(&history(fixture, &pane, &tale));
    commit_change(fixture, &pane, &ids[1], &tale);
    find(fixture, &pane, "alpha", &tale);
    assert!(
        fs::read(&index).unwrap() == before,
        "the index file changed"
    );
}

#[test]
fn the_new_calls_wire_artifacts_capabilities_and_trace_keep_texts_private() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/private-folder-token");
    repo(&root, "main");
    fs::write(
        root.join("private-path-token.txt"),
        "private-line-token privatenametoken\n",
    )
    .unwrap();
    commit_all(&root, "private-subject-token");
    let pane = fixture.pane_at(&root);
    let pong = fixture.request("ping", json!({}));
    let caps = &pong["result"]["capabilities"]["named_files"];
    assert_eq!(caps["history"], true, "{pong}");
    assert_eq!(caps["find_name"], true, "{pong}");
    assert_eq!(caps["history"], caps["changes"]);
    let id = found(fixture, &pane, "private-path-token.txt");
    line_change(fixture, &pane, &id, 1);
    let ids = history_ids(&history(fixture, &pane, &id));
    commit_change(fixture, &pane, &ids[0], &id);
    let reply = find(fixture, &pane, "privatenametoken", &id);
    assert_eq!(reply["result"]["total"], 1, "{reply}");
    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    for file in [log.with_file_name("named-files.log"), log] {
        let log = fs::read_to_string(file).unwrap_or_default();
        for text in [
            "private-folder-token",
            "private-path-token",
            "private-line-token",
            "privatenametoken",
            "private-subject-token",
        ] {
            assert!(!log.contains(text), "a text was logged: {text}");
        }
    }

    fixture.reload("enabled = false");
    for (method, params) in [
        (
            "pane.line.change",
            json!({"pane_id":pane,"file_id":id,"line":1,"version":"v"}),
        ),
        ("pane.file.history", json!({"pane_id":pane,"file_id":id})),
        (
            "pane.commit.change",
            json!({"pane_id":pane,"id":ids[0],"file_id":id}),
        ),
        (
            "pane.name.find",
            json!({"pane_id":pane,"name":"widget","file_id":id}),
        ),
    ] {
        assert_eq!(code(&fixture.request(method, params)), "named_files_off");
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema: Value = serde_json::from_slice(
        &fs::read(root.join("docs/next/api/herdr-api.schema.json")).unwrap(),
    )
    .unwrap();
    let request = &schema["schemas"]["request"];
    let params = |method: &str| {
        let method = request["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["properties"]["method"]["const"] == method)
            .unwrap_or_else(|| panic!("{method} is not in the schema"));
        let target = method["properties"]["params"]["$ref"].as_str().unwrap();
        schema.pointer(target.strip_prefix('#').unwrap()).unwrap()["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        params("pane.line.change"),
        ["file_id", "line", "pane_id", "version"]
    );
    assert_eq!(params("pane.commit.change"), ["file_id", "id", "pane_id"]);
    assert_eq!(params("pane.file.history"), ["file_id", "pane_id"]);
    assert_eq!(params("pane.name.find"), ["file_id", "name", "pane_id"]);
    let success = &schema["schemas"]["success_response"];
    for flag in ["history", "find_name"] {
        assert_eq!(
            success["$defs"]["NamedFilesCapability"]["properties"][flag]["type"],
            "boolean"
        );
    }
    for kind in [
        "pane_line_change",
        "pane_commit_change",
        "pane_file_history",
        "pane_name_find",
    ] {
        assert!(
            success.to_string().contains(&format!("\"{kind}\"")),
            "missing response type {kind}"
        );
    }
    let doc =
        fs::read_to_string(root.join("docs/next/website/src/content/docs/socket-api.mdx")).unwrap();
    for term in [
        "capabilities.named_files.history",
        "capabilities.named_files.find_name",
        "pane.line.change",
        "pane.commit.change",
        "pane.file.history",
        "pane.name.find",
        "line_then",
        "total_capped",
        "file_changed",
    ] {
        assert!(
            doc.contains(term),
            "socket API documentation is missing {term}"
        );
    }
}

#[test]
#[ignore = "manual timing sample"]
fn measure_lines_history_and_find_name_on_a_big_repository() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("big");
    repo(&root, "main");
    for n in 0..22_000 {
        let path = root.join(format!(
            "pkg/mod_{:02}/sub_{}/component_{n:05}.ts",
            n / 1000,
            (n / 100) % 10
        ));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let rare = if n % 7_500 == 3 { "rareName();\n" } else { "" };
        fs::write(path, format!("export const common = {n};\n{rare}")).unwrap();
    }
    commit(&root);
    // A file with 300 commits of history.
    let mut text = String::new();
    for n in 0..300 {
        text.push_str(&format!("line {n}\n"));
        fs::write(root.join("pkg/busy.ts"), &text).unwrap();
        commit_all(&root, &format!("busy {n}"));
    }
    let pane = fixture.pane_at(&root);
    let busy = found(fixture, &pane, "pkg/busy.ts");
    let current = version(fixture, &pane, &busy);
    for label in ["cold", "warm"] {
        sample(
            &stand_in,
            "pane.line.change",
            json!({"pane_id":pane,"file_id":busy,"line":5,"version":current}),
            &format!("line change {label}"),
        );
    }
    for label in ["cold", "warm"] {
        sample(
            &stand_in,
            "pane.file.history",
            json!({"pane_id":pane,"file_id":busy}),
            &format!("history {label}"),
        );
    }
    for (name, label) in [("rareName", "3 matches"), ("common", "22,000 matches")] {
        let start = Instant::now();
        let first = fixture.request(
            "pane.name.find",
            json!({"pane_id":pane,"name":name,"file_id":busy}),
        );
        eprintln!(
            "MEASURE find {label}: first reply {} ms partial {}",
            start.elapsed().as_millis(),
            first["result"]["partial"]
        );
        let whole = sample(
            &stand_in,
            "pane.name.find",
            json!({"pane_id":pane,"name":name,"file_id":busy}),
            &format!("find {label} until whole"),
        );
        eprintln!(
            "MEASURE find {label}: total {} capped {} rows {}",
            whole["result"]["total"],
            whole["result"]["total_capped"],
            whole["result"]["matches"].as_array().map_or(0, Vec::len)
        );
        // A repeat inside the time a search is kept.
        sample(
            &stand_in,
            "pane.name.find",
            json!({"pane_id":pane,"name":name,"file_id":busy}),
            &format!("find {label} repeat"),
        );
    }
    // Warm asks with 4,096 named files in the pane's table.
    let mut paths = Vec::new();
    for n in 0..4096 {
        let folder = root.join(format!("named/d{n:04}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("f.txt"), "named\n").unwrap();
        paths.push(format!("named/d{n:04}/f.txt"));
    }
    name_files(fixture, &pane, &paths);
    let ids = history_ids(&history(fixture, &pane, &busy));
    for (method, params) in [
        (
            "pane.line.change",
            json!({"pane_id":pane,"file_id":busy,"line":5,"version":current}),
        ),
        ("pane.file.history", json!({"pane_id":pane,"file_id":busy})),
        (
            "pane.commit.change",
            json!({"pane_id":pane,"id":ids[3],"file_id":busy}),
        ),
        (
            "pane.name.find",
            json!({"pane_id":pane,"name":"rareName","file_id":busy}),
        ),
    ] {
        complete(fixture, method, params.clone());
        let start = Instant::now();
        let reply = fixture.request(method, params);
        let result = &reply["result"];
        eprintln!(
            "MEASURE {method} warm with 4,096 named files: first reply {} ms, {}",
            start.elapsed().as_millis(),
            if result["partial"] == true || result["pending"] == true {
                "NOT complete"
            } else {
                "complete"
            }
        );
    }
}

#[path = "past_fixes.rs"]
mod past_fixes;
