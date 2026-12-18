//! The checkouts a pane reaches, landed commits and one commit's card.
use super::*;
use std::collections::HashSet;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

const EVERY_CHECKOUT: (&str, &str) = ("CHANGE_TEST_EVERY_CHECKOUT", "1");

/// A stand-in git that logs and stalls the lane's commands in every checkout
/// of the test's tree, not only in folders named `checkout`.
pub(super) fn stand_in(extra_env: &[(&str, &str)]) -> StandIn {
    let mut env = vec![EVERY_CHECKOUT];
    env.extend_from_slice(extra_env);
    StandIn::with_env(&env)
}

pub(super) fn base(stand_in: &StandIn) -> PathBuf {
    stand_in.log.parent().unwrap().canonicalize().unwrap()
}

pub(super) fn lane_calls(stand_in: &StandIn) -> Vec<String> {
    stand_in
        .calls()
        .lines()
        .filter(|line| line.contains("--no-optional-locks"))
        .map(str::to_owned)
        .collect()
}

/// The lane commands that started after `offset`, once the lane is quiet.
pub(super) fn settled_calls(stand_in: &StandIn, offset: usize) -> Vec<String> {
    let mut seen = lane_calls(stand_in).len();
    loop {
        thread::sleep(Duration::from_millis(300));
        let now = lane_calls(stand_in);
        if now.len() == seen {
            return now[offset..].to_vec();
        }
        seen = now.len();
    }
}

/// The data command of each lane call, the lane's own check left out.
pub(super) fn data_commands(calls: &[String]) -> Vec<&'static str> {
    calls
        .iter()
        .filter(|line| !line.contains("--git-common-dir --git-path objects"))
        .map(|line| {
            let command = line.split('\t').nth(3).unwrap_or_default();
            [
                "worktree",
                "for-each-ref",
                "ls-files",
                "status",
                "diff",
                "log",
                "cat-file",
                "merge-base",
                "config",
                "symbolic-ref",
            ]
            .into_iter()
            .find(|word| command.contains(&format!(" {word} ")))
            .unwrap_or("other")
        })
        .collect()
}

/// Asks again every 500 ms while the reply is partial or pending, for at
/// most 20 s.
pub(super) fn complete(fixture: &NamedFileServer, method: &str, params: Value) -> Value {
    let start = Instant::now();
    loop {
        let reply = fixture.request(method, params.clone());
        let result = &reply["result"];
        if result["partial"] != true && result["pending"] != true {
            return reply;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "NOT complete after 20 s: {reply}"
        );
        thread::sleep(Duration::from_millis(500));
    }
}

pub(super) fn checkouts(fixture: &NamedFileServer, pane: &str) -> Value {
    let reply = complete(fixture, "pane.checkouts", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["type"], "pane_checkouts", "{reply}");
    reply["result"].clone()
}

pub(super) fn commits(fixture: &NamedFileServer, pane: &str) -> Value {
    let reply = complete(fixture, "pane.commits", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["type"], "pane_commits", "{reply}");
    reply["result"].clone()
}

pub(super) fn card(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    complete(fixture, "pane.commit.card", json!({"pane_id":pane,"id":id}))
}

pub(super) fn raw(fixture: &NamedFileServer, method: &str, params: Value) -> String {
    let mut socket = UnixStream::connect(&fixture.server.as_ref().unwrap().socket_path).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(socket, "{}", request(method, params)).unwrap();
    let mut reply = String::new();
    BufReader::new(socket).read_line(&mut reply).unwrap();
    reply.trim_end().to_owned()
}

fn entries(list: &Value) -> &[Value] {
    list["checkouts"].as_array().unwrap()
}

pub(super) fn entry<'a>(list: &'a Value, name: &str) -> &'a Value {
    entries(list)
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("missing {name}: {list}"))
}

fn names(list: &Value) -> Vec<String> {
    entries(list)
        .iter()
        .map(|entry| {
            format!(
                "{}/{}",
                entry["repo"].as_str().unwrap(),
                entry["name"].as_str().unwrap()
            )
        })
        .collect()
}

fn without_ids(list: &Value) -> Vec<Value> {
    entries(list)
        .iter()
        .map(|entry| {
            let mut entry = entry.clone();
            let id = entry.as_object_mut().unwrap().remove("id").unwrap();
            assert!(id.as_str().unwrap().starts_with("c_"), "{id}");
            entry.as_object_mut().unwrap().remove("work");
            entry
        })
        .collect()
}

/// Makes the pane name `path`: prints it and reads the pane with named files.
pub(super) fn name_file(fixture: &NamedFileServer, pane: &str, path: &Path) {
    static PRINTS: AtomicUsize = AtomicUsize::new(0);
    let marker = format!("printed {} ready", PRINTS.fetch_add(1, Ordering::Relaxed));
    fs::write(
        fixture.home.join("rows.pty"),
        format!("{}\n{marker}\n", path.display()),
    )
    .unwrap();
    let sent = fixture.request(
        "pane.send_text",
        json!({"pane_id": pane, "text": "stty -echo; clear; cat \"$HOME/rows.pty\""}),
    );
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    fixture.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    let waited = fixture.request(
        "pane.wait_for_output",
        json!({
            "pane_id": pane, "source":"recent", "lines": 24,
            "match":{"type":"substring","value":marker},"timeout_ms":4000
        }),
    );
    assert_eq!(waited["result"]["type"], "output_matched", "{waited}");
    let read = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
    );
    let printed = path.display().to_string();
    assert!(
        read["result"]["read"]["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|file| file.to_string().contains(&printed))),
        "{printed} was not named: {read}"
    );
}

fn commit_as(root: &Path, subject: &str) {
    static COMMITS: AtomicUsize = AtomicUsize::new(0);
    let n = COMMITS.fetch_add(1, Ordering::Relaxed);
    fs::write(root.join(format!("log-{n}.txt")), format!("{subject}\n")).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", subject]);
}

fn commit_message(root: &Path, message: &[u8]) {
    static COMMITS: AtomicUsize = AtomicUsize::new(0);
    let n = COMMITS.fetch_add(1, Ordering::Relaxed);
    fs::write(root.join("log.txt"), format!("commit {n}\n")).unwrap();
    let file = root.join(format!("../message-{n}"));
    git(root, &["add", "-A"]);
    // The object is written as given: `git commit` can re-encode a message
    // that is not UTF-8.
    let tree = git(root, &["write-tree"]);
    let parent = git(root, &["rev-parse", "HEAD"]);
    let at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut object = format!(
        "tree {}\nparent {}\nauthor Test <test@example.invalid> {at} +0000\n\
         committer Test <test@example.invalid> {at} +0000\n\n",
        tree.trim(),
        parent.trim()
    )
    .into_bytes();
    object.extend_from_slice(message);
    fs::write(&file, object).unwrap();
    let id = git(
        root,
        &["hash-object", "-t", "commit", "-w", file.to_str().unwrap()],
    );
    git(root, &["update-ref", "HEAD", id.trim()]);
}

/// A repository with two linked worktrees: `landed`, whose branch the
/// default branch holds, and `work`, with a commit and an edit it does not.
struct Siblings {
    main: PathBuf,
    landed: PathBuf,
    work: PathBuf,
}

fn siblings(home: &Path) -> Siblings {
    let main = home.join("proj/repo");
    repo(&main, "main");
    git(&main, &["worktree", "add", "-q", "-b", "done", "../landed"]);
    let landed = home.join("proj/landed");
    fs::write(landed.join("landed.txt"), "landed\n").unwrap();
    commit(&landed);
    git(&main, &["merge", "-q", "--ff-only", "done"]);
    git(
        &main,
        &["worktree", "add", "-q", "-b", "feature", "../work"],
    );
    let work = home.join("proj/work");
    fs::write(work.join("feature.txt"), "feature\n").unwrap();
    commit(&work);
    fs::write(work.join("base.txt"), "edited in work\n").unwrap();
    Siblings {
        main: main.canonicalize().unwrap(),
        landed: landed.canonicalize().unwrap(),
        work: work.canonicalize().unwrap(),
    }
}

pub(super) fn code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
}

#[test]
fn a_repository_lists_its_main_checkout_and_both_worktrees_with_what_has_not_landed() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let pane = fixture.pane_at(&tree.work);
    let list = checkouts(fixture, &pane);
    assert_eq!(list["more"], 0, "{list}");
    assert_eq!(list["partial"], false, "{list}");
    assert_eq!(
        without_ids(&list),
        [
            json!({"repo":"repo","name":"work","branch":"feature","default_branch":"main",
                   "on_default":false,"own":true,"ahead":1,"total":2,"hidden":0}),
            json!({"repo":"repo","name":"repo","branch":"main","default_branch":"main",
                   "on_default":true,"main":true,"ahead":0,"total":0,"hidden":0}),
            json!({"repo":"repo","name":"landed","branch":"done","default_branch":"main",
                   "on_default":false,"ahead":0,"total":0,"hidden":0}),
        ]
    );
    let own = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"count_only":true}),
    );
    assert_eq!(own["result"]["checkout"]["id"], entries(&list)[0]["id"]);
    for entry in entries(&list) {
        let count = complete(
            fixture,
            "pane.changes",
            json!({"pane_id":pane,"count_only":true,"checkout_id":entry["id"]}),
        );
        let count = &count["result"];
        assert_eq!(count["checkout"]["id"], entry["id"], "{count}");
        assert_eq!(count["checkout"]["name"], entry["name"], "{count}");
        assert_eq!(count["checkout"]["branch"], entry["branch"], "{count}");
        assert_eq!(count["total"], entry["total"], "{count}");
        assert_eq!(count["hidden"], entry["hidden"], "{count}");
    }
    let _ = (&tree.main, &tree.landed);
}

#[test]
fn a_named_file_brings_its_repository_and_its_worktrees_into_reach() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("alpha");
    repo(&own, "main");
    let other = fixture.home.join("zeta/repo");
    repo(&other, "main");
    git(&other, &["worktree", "add", "-q", "-b", "side", "../side"]);
    let side = fixture.home.join("zeta/side");
    fs::write(side.join("notes.md"), "notes\n").unwrap();
    let plain = fixture.home.join("plain");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("readme.txt"), "plain\n").unwrap();

    let pane = fixture.pane_at(&own);
    assert_eq!(names(&checkouts(fixture, &pane)), ["alpha/alpha"]);
    name_file(fixture, &pane, &plain.join("readme.txt"));
    assert_eq!(names(&checkouts(fixture, &pane)), ["alpha/alpha"]);
    name_file(fixture, &pane, &side.join("notes.md"));
    let list = checkouts(fixture, &pane);
    assert_eq!(names(&list), ["alpha/alpha", "repo/repo", "repo/side"]);
    assert_eq!(entry(&list, "alpha")["own"], true);
    assert_eq!(entry(&list, "alpha")["main"], true);
    assert_eq!(entry(&list, "repo")["main"], true);
    assert!(entry(&list, "repo").get("own").is_none());
    assert!(entry(&list, "side").get("own").is_none());
    assert!(entry(&list, "side").get("main").is_none());
    assert_eq!(entry(&list, "side")["total"], 1, "{list}");

    // Another pane that named nothing does not reach the second repository.
    let other_pane = fixture.pane_at(&own);
    assert_eq!(names(&checkouts(fixture, &other_pane)), ["alpha/alpha"]);
}

#[test]
fn changes_and_search_answer_for_a_checkout_the_pane_was_given() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let pane = fixture.pane_at(&tree.main);
    let list = checkouts(fixture, &pane);
    let work = entry(&list, "work")["id"].clone();

    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":work}),
    );
    let changes = &changes["result"];
    assert_eq!(changes["checkout"]["id"], work, "{changes}");
    assert_eq!(changes["checkout"]["name"], "work");
    assert_eq!(changes["checkout"]["branch"], "feature");
    assert_eq!(file(changes, "base.txt")["printed"], "~/proj/work/base.txt");
    assert_eq!(
        file(changes, "feature.txt")["printed"],
        "~/proj/work/feature.txt"
    );
    let opened = open(fixture, &pane, &file(changes, "feature.txt")["id"]);
    assert_eq!(opened["result"]["path"], "feature.txt", "{opened}");

    let found = complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":"feature","checkout_id":work}),
    );
    let found = &found["result"];
    assert_eq!(found["checkout"]["id"], work, "{found}");
    assert_eq!(found["files"][0]["path"], "feature.txt", "{found}");
    assert_eq!(found["files"][0]["printed"], "~/proj/work/feature.txt");
    let own = complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":"feature"}),
    );
    assert_eq!(own["result"]["total"], 0, "{own}");

    // A pane in the folder above the checkouts reaches them through a named
    // file and spells their files relative to its own folder.
    let above = fixture.pane_at(&fixture.home.join("proj"));
    name_file(fixture, &above, &tree.work.join("feature.txt"));
    let list = checkouts(fixture, &above);
    assert_eq!(names(&list), ["repo/repo", "repo/landed", "repo/work"]);
    let work = entry(&list, "work")["id"].clone();
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":above,"checkout_id":work}),
    );
    assert_eq!(
        file(&changes["result"], "feature.txt")["printed"],
        "work/feature.txt"
    );
    let found = complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":above,"query":"base","checkout_id":work}),
    );
    assert_eq!(found["result"]["files"][0]["printed"], "work/base.txt");
}

#[test]
fn checkout_ids_are_refused_unless_given_to_this_pane_and_still_reached() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let other = fixture.home.join("other");
    repo(&other, "main");
    let pane = fixture.pane_at(&tree.main);
    let other_pane = fixture.pane_at(&other);
    let list = checkouts(fixture, &pane);
    let other_list = checkouts(fixture, &other_pane);
    let foreign = entries(&other_list)[0]["id"].clone();

    let refused = |pane: &str, id: &Value| {
        for (method, params) in [
            ("pane.changes", json!({"pane_id":pane,"checkout_id":id})),
            (
                "pane.changes",
                json!({"pane_id":pane,"count_only":true,"checkout_id":id}),
            ),
            (
                "pane.file.search",
                json!({"pane_id":pane,"query":"base","checkout_id":id}),
            ),
            ("pane.commits", json!({"pane_id":pane,"checkout_id":id})),
        ] {
            let reply = fixture.request(method, params);
            assert_eq!(code(&reply), "checkout_unknown", "{method} {id}: {reply}");
        }
    };
    for bad in [
        json!(""),
        json!("c_"),
        json!("c_AAAAAAAAAAAAAAAAAAAAAA"),
        json!("not-an-id"),
        json!("g_AAAAAAAAAAAAAAAAAAAAAA"),
        foreign.clone(),
    ] {
        refused(&pane, &bad);
    }
    // Reaching the repository is not enough: the id must have been given
    // to this pane in an answer.
    name_file(fixture, &pane, &other.join("base.txt"));
    refused(&pane, &foreign);
    let reached = checkouts(fixture, &pane);
    assert_eq!(entry(&reached, "other")["id"], foreign);
    let accepted = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"count_only":true,"checkout_id":foreign}),
    );
    assert_eq!(
        accepted["result"]["checkout"]["name"], "other",
        "{accepted}"
    );
    // Files named in fifteen newer repositories push it out of the sixteen in
    // reach, while the checkout itself is still there.
    for n in 0..15 {
        let newer = fixture.home.join(format!("newer-{n}"));
        repo(&newer, "main");
        name_file(fixture, &pane, &newer.join("base.txt"));
    }
    refused(&pane, &foreign);

    let landed = entry(&list, "landed")["id"].clone();
    let work = entry(&list, "work")["id"].clone();
    for id in [&landed, &work] {
        let reply = complete(
            fixture,
            "pane.changes",
            json!({"pane_id":pane,"count_only":true,"checkout_id":id}),
        );
        assert_eq!(reply["result"]["type"], "pane_changes", "{reply}");
    }
    // A checkout that is removed is no longer reached.
    git(&tree.main, &["worktree", "remove", "--force", "../landed"]);
    refused(&pane, &landed);
    // Nor is one whose root the hand-over rule now refuses.
    fixture.reload("extra_secrets = ['work']");
    refused(&pane, &work);
    assert!(!names(&checkouts(fixture, &pane))
        .iter()
        .any(|name| name.ends_with("/work") || name.ends_with("/landed")));
}

#[test]
fn the_first_reply_lists_checkouts_without_waiting_for_counts() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let pane = fixture.pane_at(&tree.work);
    let stall = base(&stand_in).join("stall-status");
    fs::write(&stall, "").unwrap();
    let start = Instant::now();
    let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    assert!(start.elapsed() < Duration::from_millis(2000), "{reply}");
    // The list itself may need a retry on a slow machine; its counts never
    // hold a reply back.
    let reply = until(|| {
        let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
        reply["result"].get("checkouts").is_some().then_some(reply)
    });
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_checkouts", "{reply}");
    assert_eq!(result["partial"], true, "{reply}");
    assert_eq!(result["retry_ms"], 500, "{reply}");
    assert_eq!(result["more"], 0, "{reply}");
    assert_eq!(names(result), ["repo/work", "repo/repo", "repo/landed"]);
    for entry in entries(result) {
        assert!(entry.get("total").is_none(), "{entry}");
        assert!(entry.get("hidden").is_none(), "{entry}");
        assert!(entry.get("ahead").is_some(), "{entry}");
    }
    // The counts are being worked out behind the reply.
    stand_in.child_matching(0, |line| line.contains(" status "));
    fs::remove_file(&stall).unwrap();
    let list = checkouts(fixture, &pane);
    assert_eq!(entry(&list, "work")["total"], 2, "{list}");
    assert_eq!(entry(&list, "repo")["total"], 0, "{list}");
    assert_eq!(entry(&list, "landed")["hidden"], 0, "{list}");
}

#[test]
fn the_reply_before_the_list_is_known_is_exact() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let pane = fixture.pane_at(&tree.work);
    let stall = base(&stand_in).join("stall-worktrees");
    fs::write(&stall, "").unwrap();
    assert_eq!(
        raw(fixture, "pane.checkouts", json!({"pane_id":pane})),
        r#"{"id":"named-file-test","result":{"type":"pane_checkouts","partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}}"#
    );
    fs::remove_file(&stall).unwrap();
    assert_eq!(entries(&checkouts(fixture, &pane)).len(), 3);
}

#[test]
fn more_checkouts_than_the_cap_are_counted_in_more() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_CHECKOUTS_LIMIT", "3")]);
    let fixture = &stand_in.fixture;
    let main = fixture.home.join("proj/repo");
    repo(&main, "main");
    for name in ["w1", "w2", "w3", "w4"] {
        git(
            &main,
            &["worktree", "add", "-q", "-b", name, &format!("../{name}")],
        );
    }
    let pane = fixture.pane_at(&fixture.home.join("proj/w3"));
    let list = checkouts(fixture, &pane);
    assert_eq!(names(&list), ["repo/w3", "repo/repo", "repo/w1"]);
    assert_eq!(list["more"], 2, "{list}");
}

#[test]
fn sixteen_repositories_are_in_reach_the_own_one_and_the_newest_named() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    for n in 1..=17 {
        let root = fixture.home.join(format!("r{n:02}"));
        repo(&root, "main");
        name_file(fixture, &pane, &root.join("base.txt"));
    }
    let list = checkouts(fixture, &pane);
    let expected: Vec<_> = std::iter::once("own/own".to_owned())
        .chain((3..=17).map(|n| format!("r{n:02}/r{n:02}")))
        .collect();
    assert_eq!(names(&list), expected);
    assert_eq!(list["cut"], 2);
    assert_eq!(list["more"], 0);
}

#[test]
fn landed_commits_follow_first_parents_newest_first() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    commit_as(&root, "first on main");
    git(&root, &["checkout", "-q", "-b", "side"]);
    commit_as(&root, "side one");
    commit_as(&root, "side two");
    git(&root, &["checkout", "-q", "main"]);
    commit_as(&root, "second on main");
    git(
        &root,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    commit_as(&root, "third on main");
    git(&root, &["checkout", "-q", "-b", "later"]);
    commit_as(&root, "not landed");
    let pane = fixture.pane_at(&root);
    let result = commits(&fixture, &pane);
    assert_eq!(result["checkout"]["branch"], "later", "{result}");
    assert_eq!(result["checkout"]["default_branch"], "main");
    let landed = result["landed"].as_array().unwrap();
    let subjects: Vec<_> = landed.iter().map(|commit| &commit["subject"]).collect();
    assert_eq!(
        subjects,
        [
            "third on main",
            "merge side",
            "second on main",
            "first on main",
            "snapshot"
        ]
    );
    assert_eq!(result["more"], false);
    let tip = git(&root, &["rev-parse", "main"]);
    assert!(
        tip.starts_with(landed[0]["short"].as_str().unwrap()),
        "{result}"
    );
    let at: i64 = git(&root, &["log", "-1", "--format=%ct", "main"])
        .trim()
        .parse()
        .unwrap();
    assert_eq!(landed[0]["at"], at);
    for commit in landed {
        assert!(commit["id"].as_str().unwrap().starts_with("k_"), "{commit}");
        assert_eq!(commit.as_object().unwrap().len(), 4, "{commit}");
    }
}

#[test]
fn landed_commits_stop_at_thirty_and_say_there_are_more() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    for n in 0..35 {
        commit_as(&root, &format!("commit {n:02}"));
    }
    let long = "a".repeat(250);
    commit_as(&root, &long);
    let pane = fixture.pane_at(&root);
    let result = commits(&fixture, &pane);
    let landed = result["landed"].as_array().unwrap();
    assert_eq!(landed.len(), 30);
    assert_eq!(result["more"], true);
    let subject = landed[0]["subject"].as_str().unwrap();
    assert_eq!(subject.chars().count(), 200);
    assert_eq!(subject, format!("{}…", "a".repeat(199)));
    assert_eq!(landed[1]["subject"], "commit 34");
    assert_eq!(landed[29]["subject"], "commit 06");
}

#[test]
fn a_repository_without_a_default_branch_has_no_landed_commits_and_no_ahead() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "trunk");
    let pane = fixture.pane_at(&root);
    let result = commits(&fixture, &pane);
    assert_eq!(
        result["checkout"]["default_branch"],
        Value::Null,
        "{result}"
    );
    assert_eq!(result["landed"], json!([]));
    assert_eq!(result["more"], false);
    let list = checkouts(&fixture, &pane);
    assert_eq!(
        without_ids(&list),
        [
            json!({"repo":"repo","name":"repo","branch":"trunk","default_branch":null,
                "on_default":false,"own":true,"main":true,"total":0,"hidden":0})
        ]
    );
}

#[test]
fn a_detached_worktree_is_listed_with_no_branch_and_how_far_it_is_ahead() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let main = fixture.home.join("proj/repo");
    repo(&main, "main");
    git(
        &main,
        &["worktree", "add", "-q", "--detach", "../loose", "HEAD"],
    );
    let loose = fixture.home.join("proj/loose");
    commit_as(&loose, "detached work");
    commit_as(&loose, "more detached work");
    let pane = fixture.pane_at(&main);
    let list = checkouts(&fixture, &pane);
    assert_eq!(
        without_ids(&list)[1],
        json!({"repo":"repo","name":"loose","branch":null,"default_branch":"main",
               "on_default":false,"ahead":2,"total":2,"hidden":0})
    );
}

#[test]
fn a_pane_in_no_checkout_with_no_named_file_reaches_nothing() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let result = checkouts(&fixture, &pane);
    assert_eq!(result["checkouts"], json!([]), "{result}");
    assert_eq!(result["more"], 0);
    assert_eq!(result["partial"], false);
    assert!(result.get("retry_ms").is_none(), "{result}");
    let commits = fixture.request("pane.commits", json!({"pane_id":pane}));
    assert_eq!(commits["result"]["checkout"], Value::Null, "{commits}");
    assert_eq!(commits["result"]["reason"], "no_checkout", "{commits}");
}

#[test]
fn landed_commits_are_kept_until_the_default_tip_moves() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = stand_in.checkout("one");
    // The checkout's facts are kept by a count first: the commits then cost
    // the lane's check and one data command.
    let count = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"count_only":true}),
    );
    assert_eq!(
        count["result"]["checkout"]["default_branch"], "main",
        "{count}"
    );
    let before = settled_calls(&stand_in, 0).len();
    let first = commits(fixture, &pane);
    assert_eq!(first["landed"][0]["subject"], "snapshot", "{first}");
    let calls = settled_calls(&stand_in, before);
    assert_eq!(data_commands(&calls), ["log"], "{calls:#?}");
    assert_eq!(calls.len(), 2, "{calls:#?}");

    let before = lane_calls(&stand_in).len();
    let again = commits(fixture, &pane);
    assert_eq!(again["landed"], first["landed"]);
    assert!(settled_calls(&stand_in, before).is_empty());

    commit_as(&root, "moved the tip");
    let before = lane_calls(&stand_in).len();
    let moved = commits(fixture, &pane);
    assert_eq!(moved["landed"][0]["subject"], "moved the tip", "{moved}");
    assert_eq!(
        moved["landed"][1]["id"], first["landed"][0]["id"],
        "{moved}"
    );
    let calls = settled_calls(&stand_in, before);
    let data = data_commands(&calls);
    assert_eq!(
        data.iter().filter(|command| **command == "log").count(),
        1,
        "{calls:#?}"
    );
    assert!(
        !data.contains(&"ls-files") && !data.contains(&"diff"),
        "{calls:#?}"
    );
}

#[test]
fn the_reply_before_landed_commits_are_known_is_exact() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join(".git/stall"), "").unwrap();
    assert_eq!(
        raw(fixture, "pane.commits", json!({"pane_id":pane})),
        r#"{"id":"named-file-test","result":{"type":"pane_commits","checkout":null,"partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}}"#
    );
    fs::remove_file(root.join(".git/stall")).unwrap();
    let count = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"count_only":true}),
    );
    let checkout = count["result"]["checkout"].clone();
    fs::write(root.join(".git/stall-history"), "").unwrap();
    let reply: Value =
        serde_json::from_str(&raw(fixture, "pane.commits", json!({"pane_id":pane}))).unwrap();
    assert_eq!(
        reply["result"],
        json!({"type":"pane_commits","checkout":checkout,"partial":true,
               "age_ms":0,"took_ms":0,"retry_ms":500})
    );
    fs::remove_file(root.join(".git/stall-history")).unwrap();
    assert_eq!(commits(fixture, &pane)["landed"][0]["subject"], "snapshot");
}

#[test]
fn commit_cards_carry_the_whole_message_and_whether_it_landed() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    let body = "Subject with body\n\nThe first body line.\nSee #12 and #34.\n";
    commit_message(&root, body.as_bytes());
    let mut long = b"Long message\n\n".to_vec();
    for n in 0..1100 {
        long.extend_from_slice(format!("{n:05} {}\n", "x".repeat(57)).as_bytes());
    }
    commit_message(&root, &long);
    commit_message(
        &root,
        b"Bad \xff byte in a subject\n\nand \xfe in the body\n",
    );
    let pane = fixture.pane_at(&root);
    let landed = commits(&fixture, &pane)["landed"].clone();
    let [odd, long_commit, with_body] = [&landed[0], &landed[1], &landed[2]];

    let reply = card(&fixture, &pane, &with_body["id"]);
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_commit", "{reply}");
    assert_eq!(result["id"], with_body["id"]);
    assert_eq!(result["short"], with_body["short"]);
    assert_eq!(result["subject"], "Subject with body");
    assert_eq!(result["message"], body);
    assert_eq!(result["at"], with_body["at"]);
    assert_eq!(result["landed"], true);
    assert!(result.get("truncated").is_none(), "{reply}");
    assert!(result.get("issue_base").is_none(), "{reply}");
    let fields: Vec<_> = result.as_object().unwrap().keys().cloned().collect();
    assert_eq!(fields.len(), 7, "{fields:?}");

    let reply = card(&fixture, &pane, &long_commit["id"]);
    let message = reply["result"]["message"].as_str().unwrap();
    assert_eq!(reply["result"]["truncated"], true);
    assert!(
        message.len() <= 65_536 && message.len() > 65_536 - 64,
        "{}",
        message.len()
    );
    assert!(message.ends_with('\n'));
    assert!(long.starts_with(message.as_bytes()));

    let reply = card(&fixture, &pane, &odd["id"]);
    assert_eq!(reply["result"]["subject"], "Bad \u{fffd} byte in a subject");
    assert_eq!(
        reply["result"]["message"],
        "Bad \u{fffd} byte in a subject\n\nand \u{fffd} in the body\n"
    );
    assert_eq!(odd["subject"], "Bad \u{fffd} byte in a subject");

    // Moving the default branch back leaves the commit but not its landing.
    git(&root, &["reset", "-q", "--hard", "HEAD~1"]);
    let reply = card(&fixture, &pane, &odd["id"]);
    assert_eq!(reply["result"]["landed"], false, "{reply}");
    // Once the repository no longer has the commit it is gone.
    git(&root, &["reflog", "expire", "--expire=now", "--all"]);
    git(&root, &["gc", "-q", "--prune=now"]);
    let reply = card(&fixture, &pane, &odd["id"]);
    assert_eq!(code(&reply), "commit_gone", "{reply}");

    let other = fixture.pane_at(&root);
    for id in [
        with_body["id"].clone(),
        json!("k_AAAAAAAAAAAAAAAAAAAAAA"),
        json!("nope"),
    ] {
        let reply = fixture.request("pane.commit.card", json!({"pane_id":other,"id":id}));
        assert_eq!(code(&reply), "commit_unknown", "{reply}");
    }
}

#[test]
fn commit_cards_name_an_issue_base_only_for_a_github_origin() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    let pane = fixture.pane_at(&root);
    let id = commits(&fixture, &pane)["landed"][0]["id"].clone();
    let issue_base = || card(&fixture, &pane, &id)["result"]["issue_base"].clone();
    assert_eq!(issue_base(), Value::Null);
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/name.git",
        ],
    );
    let expected = json!("https://github.com/owner/name/issues/");
    for url in [
        "https://github.com/owner/name.git",
        "https://github.com/owner/name",
        "https://github.com/owner/name/",
        "http://github.com/owner/name.git",
        "https://user:secret-token@github.com:443/owner/name.git",
        "https://GitHub.COM/owner/name.git",
        "git@github.com:owner/name.git",
        "git@github.com:owner/name",
        "github.com:owner/name.git",
        "ssh://git@github.com/owner/name.git",
        "ssh://git@github.com:22/owner/name.git",
        "git+ssh://git@github.com/owner/name.git",
        "ssh+git://git@github.com/owner/name.git",
        "git://github.com/owner/name.git",
    ] {
        git(&root, &["remote", "set-url", "origin", url]);
        assert_eq!(issue_base(), expected, "{url}");
    }
    git(
        &root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/Some-Owner/name.with.dots_1.git",
        ],
    );
    assert_eq!(
        issue_base(),
        json!("https://github.com/Some-Owner/name.with.dots_1/issues/")
    );
    for url in [
        "https://gitlab.com/owner/name.git",
        "https://github.com.example.com/owner/name.git",
        "https://example.com/github.com/owner/name.git",
        "https://github.com/owner",
        "https://github.com/owner/name/tree/main",
        "https://github.com/owner/name?query=1",
        "https://github.com/../name.git",
        "git@gitlab.com:owner/name.git",
        "/srv/git/github.com/owner/name.git",
        "file:///github.com/owner/name.git",
    ] {
        git(&root, &["remote", "set-url", "origin", url]);
        assert_eq!(issue_base(), Value::Null, "{url}");
    }
}

#[test]
fn the_new_calls_leave_every_index_file_byte_for_byte() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let tree = siblings(&fixture.home);
    let index = |root: &Path| {
        let path = git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        );
        PathBuf::from(path.trim())
    };
    let roots = [&tree.main, &tree.landed, &tree.work];
    // A touched tracked file is what makes a status refresh want to write.
    for root in roots {
        fs::File::open(root.join("base.txt"))
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000)),
            )
            .unwrap();
    }
    let before: Vec<_> = roots
        .iter()
        .map(|root| fs::read(index(root)).unwrap())
        .collect();
    let pane = fixture.pane_at(&tree.main);
    let list = checkouts(&fixture, &pane);
    assert_eq!(entry(&list, "landed")["total"], 0, "{list}");
    let landed = commits(&fixture, &pane)["landed"].clone();
    assert_eq!(
        card(&fixture, &pane, &landed[0]["id"])["result"]["landed"],
        true
    );
    for entry in entries(&list) {
        complete(
            &fixture,
            "pane.commits",
            json!({"pane_id":pane,"checkout_id":entry["id"]}),
        );
    }
    let after: Vec<_> = roots
        .iter()
        .map(|root| fs::read(index(root)).unwrap())
        .collect();
    assert!(before == after, "an index file changed");
}

#[test]
fn checkouts_wire_artifacts_capability_and_trace_keep_names_private() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("private-folder-token");
    repo(&root, "main");
    commit_as(&root, "private-subject-token");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "private-branch-token",
            "../private-worktree-token",
        ],
    );
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://private-user-token@github.com/private-owner-token/name.git",
        ],
    );
    let pane = fixture.pane_at(&root);
    let pong = fixture.request("ping", json!({}));
    let caps = &pong["result"]["capabilities"]["named_files"];
    assert_eq!(caps["checkouts"], true, "{pong}");
    assert_eq!(caps["checkouts"], caps["changes"]);
    let list = checkouts(&fixture, &pane);
    assert_eq!(entries(&list).len(), 2);
    let landed = commits(&fixture, &pane)["landed"].clone();
    let reply = card(&fixture, &pane, &landed[0]["id"]);
    assert_eq!(
        reply["result"]["issue_base"],
        "https://github.com/private-owner-token/name/issues/"
    );
    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    for file in [log.with_file_name("named-files.log"), log] {
        let log = fs::read_to_string(file).unwrap_or_default();
        for text in [
            "private-folder-token",
            "private-subject-token",
            "private-branch-token",
            "private-worktree-token",
            "private-user-token",
            "private-owner-token",
        ] {
            assert!(!log.contains(text), "checkout text was logged: {text}");
        }
    }

    fixture.reload("enabled = false");
    for (method, params) in [
        ("pane.checkouts", json!({"pane_id":pane})),
        ("pane.commits", json!({"pane_id":pane})),
        (
            "pane.commit.card",
            json!({"pane_id":pane,"id":landed[0]["id"]}),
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
    assert_eq!(params("pane.checkouts"), ["pane_id"]);
    assert_eq!(params("pane.commits"), ["checkout_id", "pane_id"]);
    assert_eq!(params("pane.commit.card"), ["id", "pane_id"]);
    assert!(params("pane.changes").contains(&"checkout_id".to_owned()));
    assert!(params("pane.file.search").contains(&"checkout_id".to_owned()));
    let success = &schema["schemas"]["success_response"];
    assert_eq!(
        success["$defs"]["NamedFilesCapability"]["properties"]["checkouts"]["type"],
        "boolean"
    );
    for kind in ["pane_checkouts", "pane_commits", "pane_commit"] {
        assert!(
            success.to_string().contains(&format!("\"{kind}\"")),
            "missing response type {kind}"
        );
    }
    let doc =
        fs::read_to_string(root.join("docs/next/website/src/content/docs/socket-api.mdx")).unwrap();
    for term in [
        "capabilities.named_files.checkouts",
        "pane.checkouts",
        "pane.commits",
        "pane.commit.card",
        "checkout_unknown",
        "commit_unknown",
        "commit_gone",
        "issue_base",
        "65,536",
    ] {
        assert!(
            doc.contains(term),
            "socket API documentation is missing {term}"
        );
    }
}

/// Asks every 500 ms until a reply is neither partial nor pending, for at
/// most 20 s, and prints the time, the replies and the lane's git processes.
pub(super) fn sample(stand_in: &StandIn, method: &str, params: Value, label: &str) -> Value {
    let fixture = &stand_in.fixture;
    let before = lane_calls(stand_in).len();
    let start = Instant::now();
    let mut replies = Vec::new();
    loop {
        let asked = Instant::now();
        let reply = fixture.request(method, params.clone());
        let result = &reply["result"];
        let open = result["partial"] == true || result["pending"] == true;
        replies.push(format!(
            "{}ms{}",
            asked.elapsed().as_millis(),
            if open { "(partial)" } else { "" }
        ));
        let took = start.elapsed().as_millis();
        if !open || start.elapsed() >= Duration::from_secs(20) {
            let calls = settled_calls(stand_in, before);
            let data = data_commands(&calls);
            let state = if open {
                "NOT complete after 20 s".to_owned()
            } else {
                format!("complete after {took} ms")
            };
            eprintln!(
                "MEASURE {label}: {state}, replies [{}], lane git processes {} (data {data:?})",
                replies.join(", "),
                calls.len()
            );
            return reply;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "manual timing sample"]
fn measure_checkouts_commits_and_cards_on_a_big_repository() {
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
        fs::write(path, "tracked\n").unwrap();
    }
    commit(&root);
    for n in 0..40 {
        commit_as(&root, &format!("landed {n}"));
    }
    let mut worktrees = Vec::new();
    for n in 0..12 {
        let name = format!("../big-wt-{n:02}");
        git(
            &root,
            &["worktree", "add", "-q", "-b", &format!("wt-{n:02}"), &name],
        );
        let worktree = root.join(&name).canonicalize().unwrap();
        fs::write(worktree.join("pkg/edit.ts"), format!("edit {n}\n")).unwrap();
        worktrees.push(worktree);
    }
    let pane = fixture.pane_at(&root);

    let before = lane_calls(&stand_in).len();
    let start = Instant::now();
    let first = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    let took = start.elapsed().as_millis();
    // The list's own commands, read before the count jobs start below.
    let listing: Vec<_> = lane_calls(&stand_in)[before..].to_vec();
    eprintln!(
        "MEASURE checkouts cold first reply: {took} ms, entries {}, lane git processes \
         when it was sent {} (data {:?})",
        first["result"]["checkouts"].as_array().map_or(0, Vec::len),
        listing.len(),
        data_commands(&listing)
    );
    let cold = sample(
        &stand_in,
        "pane.checkouts",
        json!({"pane_id":pane}),
        "checkouts cold until every count is in",
    );
    let listed = cold["result"]["checkouts"].as_array().unwrap();
    assert_eq!(listed.len(), 13, "{cold}");
    assert!(
        listed.iter().all(|entry| entry.get("total").is_some()),
        "{cold}"
    );
    sample(
        &stand_in,
        "pane.checkouts",
        json!({"pane_id":pane}),
        "checkouts warm",
    );

    sample(
        &stand_in,
        "pane.commits",
        json!({"pane_id":pane}),
        "commits cold",
    );
    let warm = sample(
        &stand_in,
        "pane.commits",
        json!({"pane_id":pane}),
        "commits warm",
    );
    let id = warm["result"]["landed"][3]["id"].clone();
    assert!(id.is_string(), "{warm}");
    sample(
        &stand_in,
        "pane.commit.card",
        json!({"pane_id":pane,"id":id}),
        "card cold",
    );
    sample(
        &stand_in,
        "pane.commit.card",
        json!({"pane_id":pane,"id":id}),
        "card warm",
    );

    // Named files in distinct folders: the reach walk each request makes.
    let mut paths = Vec::new();
    for n in 0..4096 {
        let folder = root.join(format!("named/d{n:04}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("f.txt"), "named\n").unwrap();
        paths.push(format!("named/d{n:04}/f.txt"));
    }
    let list = checkouts(fixture, &pane);
    let checkout = entry(&list, "big")["id"].clone();
    let search = json!({"pane_id":pane,"query":"component_00001","checkout_id":checkout});
    for (named, upto) in [("1000", 1000), ("4096", 4096)] {
        let already = if upto == 1000 { 0 } else { 1000 };
        name_files(fixture, &pane, &paths[already..upto]);
        sample(
            &stand_in,
            "pane.checkouts",
            json!({"pane_id":pane}),
            &format!("checkouts settling, {named} named files"),
        );
        sample(
            &stand_in,
            "pane.checkouts",
            json!({"pane_id":pane}),
            &format!("checkouts warm, {named} named files"),
        );
        sample(
            &stand_in,
            "pane.file.search",
            search.clone(),
            &format!("search with a checkout id settling, {named} named files"),
        );
        sample(
            &stand_in,
            "pane.file.search",
            search.clone(),
            &format!("search with a checkout id warm, {named} named files"),
        );
    }
}

/// Moves the pane's shell to `folder` and waits until it is there.
pub(super) fn move_pane(fixture: &NamedFileServer, pane: &str, folder: &Path) {
    static MOVES: AtomicUsize = AtomicUsize::new(0);
    let marker = format!("moved {}", MOVES.fetch_add(1, Ordering::Relaxed));
    let sent = fixture.request(
        "pane.send_text",
        // The typed line never holds the marker as the output spells it.
        json!({"pane_id": pane, "text": format!(
            "cd '{}' && clear && echo '{marker}' 'ready'",
            folder.display()
        )}),
    );
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    fixture.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
    let waited = fixture.request(
        "pane.wait_for_output",
        json!({
            "pane_id": pane, "source":"recent", "lines": 24,
            "match":{"type":"substring","value":format!("{marker} ready")},"timeout_ms":4000
        }),
    );
    assert_eq!(waited["result"]["type"], "output_matched", "{waited}");
}

/// Makes the pane name each of `paths`, spelled relative to its folder,
/// four hundred to a read.
pub(super) fn name_files(fixture: &NamedFileServer, pane: &str, paths: &[String]) {
    static BATCHES: AtomicUsize = AtomicUsize::new(0);
    for batch in paths.chunks(400) {
        let marker = format!("batch {} ready", BATCHES.fetch_add(1, Ordering::Relaxed));
        let mut rows = batch.join("\n");
        rows.push_str(&format!("\n{marker}\n"));
        fs::write(fixture.home.join("rows.pty"), rows).unwrap();
        let sent = fixture.request(
            "pane.send_text",
            json!({"pane_id": pane, "text": "stty -echo; clear; cat \"$HOME/rows.pty\""}),
        );
        assert_eq!(sent["result"]["type"], "ok", "{sent}");
        fixture.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
        let waited = fixture.request(
            "pane.wait_for_output",
            json!({
                "pane_id": pane, "source":"recent", "lines": 24,
                "match":{"type":"substring","value":marker},"timeout_ms":8000
            }),
        );
        assert_eq!(waited["result"]["type"], "output_matched", "{waited}");
        let read = fixture.request(
            "pane.read",
            json!({"pane_id":pane,"source":"recent","lines":600,"named_files":true}),
        );
        let named = read["result"]["read"]["files"]
            .as_array()
            .map_or(0, Vec::len);
        assert_eq!(named, batch.len(), "{read}");
    }
}

/// The calls a pane may make with a changed-file id and a commit id, each
/// with the code it answers once the pane may not use that checkout.
fn assert_withheld(fixture: &NamedFileServer, pane: &str, change: &Value, commit: &Value) {
    // Each answers as an id of the same form that was never given.
    let never = |method: &str, id: &str| {
        fixture.request(method, json!({"pane_id":pane,"id":id}))["error"].clone()
    };
    let reply = fixture.request("pane.commit.card", json!({"pane_id":pane,"id":commit}));
    assert_eq!(code(&reply), "commit_unknown", "{reply}");
    assert_eq!(
        reply["error"],
        never("pane.commit.card", "k_ffffffffffff"),
        "{reply}"
    );
    for method in ["pane.change.open", "pane.change.hunks"] {
        let reply = fixture.request(method, json!({"pane_id":pane,"id":change}));
        assert_eq!(code(&reply), "change_unknown", "{method}: {reply}");
        assert_eq!(
            reply["error"],
            never(method, "g_AAAAAAAAAAAAAAAAAAAAAA"),
            "{method}: {reply}"
        );
    }
    let reply = fixture.request(
        "pane.file.related",
        json!({"pane_id":pane,"file_id":change}),
    );
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_file_related","checkout":null,"pair":[],"together":[],"folder":[],
            "folder_total":0,"partial":false,"age_ms":0,"took_ms":0,"reason":"no_checkout"
        }),
        "{reply}"
    );
}

/// The four calls answer while the pane may use the checkout.
fn assert_answered(fixture: &NamedFileServer, pane: &str, change: &Value, commit: &Value) {
    let reply = card(fixture, pane, commit);
    assert_eq!(reply["result"]["type"], "pane_commit", "{reply}");
    let reply = open(fixture, pane, change);
    assert_eq!(reply["result"]["type"], "pane_change", "{reply}");
    assert_eq!(hunks(fixture, pane, change)["type"], "pane_change_hunks");
    let reply = complete(
        fixture,
        "pane.file.related",
        json!({"pane_id":pane,"file_id":change}),
    );
    assert!(reply["result"]["checkout"].is_object(), "{reply}");
}

fn hunks(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    let reply = complete(
        fixture,
        "pane.change.hunks",
        json!({"pane_id":pane,"id":id}),
    );
    reply["result"].clone()
}

#[test]
fn ids_stop_working_once_their_repository_leaves_the_sixteen_in_reach() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let other = fixture.home.join("other");
    repo(&other, "main");
    fs::write(other.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&own);
    name_file(fixture, &pane, &other.join("base.txt"));
    let list = checkouts(fixture, &pane);
    let id = entry(&list, "other")["id"].clone();
    let landed = complete(
        fixture,
        "pane.commits",
        json!({"pane_id":pane,"checkout_id":id}),
    );
    let commit = landed["result"]["landed"][0]["id"].clone();
    let changes = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":id}),
    );
    let change = file(&changes["result"], "base.txt")["id"].clone();
    assert_answered(fixture, &pane, &change, &commit);

    for n in 0..15 {
        let newer = fixture.home.join(format!("newer-{n}"));
        repo(&newer, "main");
        name_file(fixture, &pane, &newer.join("base.txt"));
    }
    assert!(!names(&checkouts(fixture, &pane)).contains(&"other/other".to_owned()));
    assert_withheld(fixture, &pane, &change, &commit);
}

#[test]
fn ids_stop_working_once_the_pane_moves_to_another_repository() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let first = fixture.home.join("first");
    repo(&first, "main");
    fs::write(first.join("base.txt"), "edited\n").unwrap();
    let second = fixture.home.join("second");
    repo(&second, "main");
    let pane = fixture.pane_at(&first);
    let commit = commits(fixture, &pane)["landed"][0]["id"].clone();
    let change = file(&changes_of(fixture, &pane), "base.txt")["id"].clone();
    assert_answered(fixture, &pane, &change, &commit);
    move_pane(fixture, &pane, &second);
    assert_withheld(fixture, &pane, &change, &commit);
    // Back in the repository, the ids answer again.
    move_pane(fixture, &pane, &first);
    assert_answered(fixture, &pane, &change, &commit);
}

#[test]
fn ids_keep_working_while_the_pane_moves_between_worktrees_of_one_repository() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let pane = fixture.pane_at(&tree.work);
    let commit = commits(fixture, &pane)["landed"][0]["id"].clone();
    let change = file(&changes_of(fixture, &pane), "base.txt")["id"].clone();
    move_pane(fixture, &pane, &tree.landed);
    assert_answered(fixture, &pane, &change, &commit);
}

pub(super) fn changes_of(fixture: &NamedFileServer, pane: &str) -> Value {
    complete(fixture, "pane.changes", json!({"pane_id":pane}))["result"].clone()
}

#[test]
fn a_checkout_id_whose_root_the_rule_refuses_after_a_reload_is_unknown() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let pane = fixture.pane_at(&tree.main);
    let list = checkouts(fixture, &pane);
    let work = entry(&list, "work")["id"].clone();
    let reply = complete(
        fixture,
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":work}),
    );
    assert_eq!(reply["result"]["checkout"]["name"], "work", "{reply}");
    // The pattern matches the checkout's root and nothing under it.
    fixture.reload("extra_secrets = ['**/proj/work']");
    assert_eq!(
        names(&checkouts(fixture, &pane)),
        ["repo/repo", "repo/landed"]
    );
    for (method, params) in [
        ("pane.changes", json!({"pane_id":pane,"checkout_id":work})),
        (
            "pane.file.search",
            json!({"pane_id":pane,"query":"feature","checkout_id":work}),
        ),
        ("pane.commits", json!({"pane_id":pane,"checkout_id":work})),
    ] {
        let reply = fixture.request(method, params);
        assert_eq!(code(&reply), "checkout_unknown", "{method}: {reply}");
    }
}

#[test]
fn a_repository_whose_main_checkout_the_rule_refuses_is_not_listed() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let main = fixture.home.join("proj/refused-main");
    repo(&main, "main");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "feat", "../allowed-wt"],
    );
    let worktree = fixture.home.join("proj/allowed-wt");
    fs::write(worktree.join("base.txt"), "edited\n").unwrap();
    fixture.reload("extra_secrets = ['**/proj/refused-main']");
    let pane = fixture.pane_at(&worktree);
    let reply = until(|| {
        let reply = raw(fixture, "pane.checkouts", json!({"pane_id":pane}));
        reply.contains(r#""checkouts""#).then_some(reply)
    });
    assert!(!reply.contains("refused-main"), "{reply}");
    let value: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(value["result"]["checkouts"], json!([]), "{reply}");
    assert_eq!(value["result"]["more"], 0, "{reply}");
    assert_eq!(value["result"]["partial"], false, "{reply}");
    // The pane's own checkout still answers as before.
    let changes = changes_of(fixture, &pane);
    assert_eq!(changes["checkout"]["name"], "allowed-wt", "{changes}");
    file(&changes, "base.txt");
}

#[test]
fn a_named_file_gives_reach_only_while_the_rule_allows_it() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let own = fixture.home.join("own");
    repo(&own, "main");
    let zeta = fixture.home.join("zeta");
    repo(&zeta, "main");
    fs::write(zeta.join("notes.md"), "notes\n").unwrap();
    fs::write(zeta.join("kept.txt"), "kept\n").unwrap();
    let unreached = fixture.home.join("unreached");
    repo(&unreached, "main");
    let plain = fixture.home.join("plain");
    fs::create_dir_all(plain.join("sub")).unwrap();
    fs::write(plain.join("sub/readme.txt"), "plain\n").unwrap();

    let pane = fixture.pane_at(&own);
    name_file(fixture, &pane, &zeta.join("notes.md"));
    name_file(fixture, &pane, &plain.join("sub/readme.txt"));
    assert_eq!(names(&checkouts(fixture, &pane)), ["own/own", "zeta/zeta"]);
    // One allowed and one refused file of the same repository keep it in
    // reach.
    let both = fixture.pane_at(&own);
    name_file(fixture, &both, &zeta.join("notes.md"));
    name_file(fixture, &both, &zeta.join("kept.txt"));

    fixture.reload("extra_secrets = ['notes.md']");
    fs::remove_dir_all(&plain).unwrap();
    std::os::unix::fs::symlink(&unreached, &plain).unwrap();
    let files = fixture.request("pane.files", json!({"pane_id":pane}));
    assert_eq!(files["result"]["files"], json!([]), "{files}");
    let list = checkouts(fixture, &pane);
    assert_eq!(names(&list), ["own/own"]);
    assert_eq!(names(&checkouts(fixture, &both)), ["own/own", "zeta/zeta"]);
}

#[test]
fn a_thousand_named_files_in_one_checkout_answer_in_the_first_reply() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let main = fixture.home.join("proj/repo");
    repo(&main, "main");
    git(&main, &["worktree", "add", "-q", "-b", "side", "../side"]);
    let side = fixture.home.join("proj/side");
    let mut paths = Vec::new();
    for n in 0..1040 {
        let folder = side.join(format!("d{n:04}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("f.txt"), "named\n").unwrap();
        paths.push(format!("d{n:04}/f.txt"));
    }
    let pane = fixture.pane_at(&side);
    name_files(fixture, &pane, &paths);
    let list = checkouts(fixture, &pane);
    assert_eq!(names(&list), ["repo/side", "repo/repo"]);
    let id = entry(&list, "side")["id"].clone();
    complete(
        fixture,
        "pane.file.search",
        json!({"pane_id":pane,"query":"base","checkout_id":id}),
    );

    let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert_eq!(names(&reply["result"]), ["repo/side", "repo/repo"]);
    let reply = fixture.request(
        "pane.file.search",
        json!({"pane_id":pane,"query":"bas","checkout_id":id}),
    );
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert_eq!(reply["result"]["total"], 1, "{reply}");
}

#[test]
fn a_file_in_a_nested_repository_reaches_the_inner_one_in_either_order() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let outer = fixture.home.join("outer");
    repo(&outer, "main");
    fs::write(outer.join(".gitignore"), "inner/\n").unwrap();
    commit(&outer);
    let inner = outer.join("inner");
    repo(&inner, "main");
    fs::create_dir_all(inner.join("deep")).unwrap();
    fs::write(inner.join("deep/a.txt"), "inner\n").unwrap();
    fs::create_dir_all(outer.join("sib")).unwrap();
    fs::write(outer.join("sib/b.txt"), "outer\n").unwrap();
    for order in [
        ["inner/deep/a.txt", "sib/b.txt"],
        ["sib/b.txt", "inner/deep/a.txt"],
    ] {
        let pane = fixture.pane_at(&fixture.home);
        for path in order {
            name_file(fixture, &pane, &outer.join(path));
        }
        let mut listed = names(&checkouts(fixture, &pane));
        listed.sort();
        assert_eq!(listed, ["inner/inner", "outer/outer"], "{order:?}");
    }
}

/// The lane processes of `command` that ran at once, at most, from the
/// stand-in's log of starts and ends.
pub(super) fn most_at_once(stand_in: &StandIn, command: &str) -> usize {
    let mut running = HashSet::new();
    let mut most = 0;
    for line in stand_in.calls().lines() {
        let mut fields = line.split('\t');
        let pid = fields.next().unwrap_or_default().to_owned();
        if line.ends_with("\tend") {
            running.remove(&pid);
        } else if line.contains("--no-optional-locks") && line.contains(&format!(" {command} ")) {
            running.insert(pid);
            most = most.max(running.len());
        }
    }
    most
}

/// Waits until every lane process the stand-in started has ended.
pub(super) fn lane_quiet(stand_in: &StandIn) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let calls = stand_in.calls();
        let started = calls
            .lines()
            .filter(|line| line.contains("--no-optional-locks"))
            .count();
        let ended = calls.lines().filter(|line| line.ends_with("\tend")).count();
        if started == ended {
            thread::sleep(Duration::from_millis(100));
            if stand_in.calls() == calls {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "NOT complete: the lane is still busy"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_old_count_is_shown_and_counted_again_until_it_is_fresh() {
    let _lock = test_lock();
    // The age holds a whole pass over the thirteen counts even when every
    // git process is slow.
    let stand_in = stand_in(&[
        ("HERDR_TEST_COUNT_REFRESH_MS", "15000"),
        ("CHANGE_TEST_LOG_ENDS", "1"),
    ]);
    let fixture = &stand_in.fixture;
    let main = fixture.home.join("proj/repo");
    repo(&main, "main");
    for n in 1..=12 {
        let name = format!("w{n:02}");
        git(
            &main,
            &["worktree", "add", "-q", "-b", &name, &format!("../{name}")],
        );
    }
    let pane = fixture.pane_at(&main);
    let list = checkouts(fixture, &pane);
    assert_eq!(entries(&list).len(), 13);
    assert!(entries(&list).iter().all(|row| row["total"] == 0), "{list}");
    // Fresh counts: complete, and no git process runs.
    lane_quiet(&stand_in);
    let before = lane_calls(&stand_in).len();
    let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], false, "{reply}");
    assert!(reply["result"].get("retry_ms").is_none(), "{reply}");
    assert_eq!(settled_calls(&stand_in, before), Vec::<String>::new());

    fs::write(fixture.home.join("proj/w12/base.txt"), "changed\n").unwrap();
    thread::sleep(Duration::from_millis(15200));
    let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    let result = &reply["result"];
    assert_eq!(result["partial"], true, "{reply}");
    assert_eq!(result["retry_ms"], 500, "{reply}");
    assert!(
        entries(result)
            .iter()
            .all(|row| row["total"] == 0 && row["hidden"] == 0),
        "{reply}"
    );
    let list = checkouts(fixture, &pane);
    assert_eq!(entry(&list, "w12")["total"], 1, "{list}");
    assert_eq!(list["partial"], false);
    lane_quiet(&stand_in);
    let most = most_at_once(&stand_in, "status");
    assert!((1..=2).contains(&most), "{most} counts at once");
}

#[test]
fn a_failed_count_is_tried_again_only_by_a_request_after_the_age() {
    let _lock = test_lock();
    let stand_in = stand_in(&[
        ("HERDR_TEST_COUNT_REFRESH_MS", "3000"),
        ("CHANGE_TEST_LOG_ENDS", "1"),
    ]);
    let fixture = &stand_in.fixture;
    let tree = siblings(&fixture.home);
    let fail = base(&stand_in).join("fail-status-work");
    fs::write(&fail, "").unwrap();
    let pane = fixture.pane_at(&tree.main);
    let work_counts = || {
        lane_calls(&stand_in)
            .iter()
            .filter(|line| line.contains(" status ") && line.contains("/proj/work "))
            .count()
    };
    let list = checkouts(fixture, &pane);
    let start = Instant::now();
    assert!(entry(&list, "work").get("total").is_none(), "{list}");
    assert!(entry(&list, "work").get("hidden").is_none(), "{list}");
    assert_eq!(entry(&list, "landed")["total"], 0, "{list}");
    lane_quiet(&stand_in);
    let failed = work_counts();
    assert!(failed >= 1);
    // Inside the age the failure is not tried again.
    for _ in 0..3 {
        let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
        assert_eq!(reply["result"]["partial"], false, "{reply}");
        thread::sleep(Duration::from_millis(300));
    }
    lane_quiet(&stand_in);
    assert_eq!(work_counts(), failed);
    assert!(start.elapsed() < Duration::from_millis(3000));

    fs::remove_file(&fail).unwrap();
    thread::sleep(Duration::from_millis(3000).saturating_sub(start.elapsed()));
    let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], true, "{reply}");
    let list = checkouts(fixture, &pane);
    assert_eq!(entry(&list, "work")["total"], 2, "{list}");
    assert_eq!(work_counts(), failed + 1);
}

#[test]
fn a_card_whose_git_work_ends_between_two_asks_is_answered_by_the_next() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("repo");
    repo(&root, "main");
    commit_message(&root, b"Subject\n\nbody\n");
    let pane = fixture.pane_at(&root);
    let landed = commits(fixture, &pane)["landed"].clone();
    let id = landed[0]["id"].clone();
    let delay = base(&stand_in).join("delay-every");
    let ask = |label: &str| {
        lane_quiet(&stand_in);
        let before = lane_calls(&stand_in).len();
        let first = fixture.request("pane.commit.card", json!({"pane_id":pane,"id":id}));
        assert_eq!(first["result"]["pending"], true, "{label}: {first}");
        // The job ends after the reply, before the next ask.
        lane_quiet(&stand_in);
        let second = fixture.request("pane.commit.card", json!({"pane_id":pane,"id":id}));
        assert_eq!(second["result"]["type"], "pane_commit", "{label}: {second}");
        assert!(
            second["result"].get("pending").is_none(),
            "{label}: {second}"
        );
        let calls = lane_calls(&stand_in)[before..].to_vec();
        (second, data_commands(&calls))
    };

    // Each git process takes 100 ms more. The card's reads finish
    // after the first reply and before the next ask.
    fs::write(&delay, "0.1").unwrap();
    let (reply, ran) = ask("cold");
    assert_eq!(reply["result"]["message"], "Subject\n\nbody\n");
    assert_eq!(reply["result"]["landed"], true);
    let (config, card): (Vec<_>, Vec<_>) = ran.into_iter().partition(|call| *call == "config");
    assert_eq!(card, ["cat-file", "merge-base"], "cold");
    assert_eq!(config, ["config", "config"], "cold");

    // The default tip moves: only whether the commit landed is read again.
    fs::remove_file(&delay).unwrap();
    commit_as(&root, "moved the tip");
    assert_eq!(
        commits(fixture, &pane)["landed"][0]["subject"],
        "moved the tip"
    );
    // Two processes, each 200 ms more.
    fs::write(&delay, "0.2").unwrap();
    let (reply, ran) = ask("tip moved");
    assert_eq!(reply["result"]["landed"], true);
    assert_eq!(ran, ["merge-base"], "tip moved");
}

#[test]
fn a_message_of_replaced_bytes_is_cut_on_a_character_and_says_so() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("repo");
    repo(&root, "main");
    let mut no_line_end = b"Subject\n\n".to_vec();
    no_line_end.extend([0xff; 30_000]);
    commit_message(&root, &no_line_end);
    let mut one_line = vec![0xff; 30_000];
    one_line.push(b'\n');
    commit_message(&root, &one_line);
    let pane = fixture.pane_at(&root);
    let landed = commits(&fixture, &pane)["landed"].clone();

    let reply = card(&fixture, &pane, &landed[1]["id"]);
    assert_eq!(reply["result"]["message"], "Subject\n\n", "{reply}");
    assert_eq!(reply["result"]["truncated"], true, "{reply}");
    let reply = card(&fixture, &pane, &landed[0]["id"]);
    let message = reply["result"]["message"].as_str().unwrap();
    assert_eq!(reply["result"]["truncated"], true);
    assert!(
        message.len() <= 65_536 && message.len() > 65_530,
        "{}",
        message.len()
    );
    assert!(message.chars().all(|ch| ch == '\u{fffd}'));
}

#[test]
fn the_panes_own_checkout_at_a_root_the_place_rule_refuses_still_answers_its_ids() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    // The place rule refuses a folder named `token`; files in it are allowed.
    let root = fixture.home.join("proj/token");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&root);
    let changes = changes_of(fixture, &pane);
    let change = file(&changes, "base.txt")["id"].clone();
    let commit = commits(fixture, &pane)["landed"][0]["id"].clone();
    assert_answered(fixture, &pane, &change, &commit);
    let list = checkouts(fixture, &pane);
    assert_eq!(list["checkouts"], json!([]), "{list}");
}

/// A pane that listed the changes and commits of `proj/left`, then moved
/// out of it, with no file named there.
struct Left {
    pane: String,
    root: PathBuf,
    change: Value,
    commit: Value,
}

fn left_repository(fixture: &NamedFileServer) -> Left {
    let root = fixture.home.join("proj/left");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&root);
    let commit = commits(fixture, &pane)["landed"][0]["id"].clone();
    let change = file(&changes_of(fixture, &pane), "base.txt")["id"].clone();
    assert_answered(fixture, &pane, &change, &commit);
    let away = fixture.home.join("away");
    fs::create_dir_all(&away).unwrap();
    move_pane(fixture, &pane, &away);
    Left {
        pane,
        root: root.canonicalize().unwrap(),
        change,
        commit,
    }
}

#[test]
fn an_old_changed_file_replaced_by_a_dangling_link_answers_as_never_given() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let left = left_repository(fixture);
    fs::remove_file(left.root.join("base.txt")).unwrap();
    std::os::unix::fs::symlink(left.root.join("nowhere"), left.root.join("base.txt")).unwrap();
    assert_withheld(fixture, &left.pane, &left.change, &left.commit);
}

#[test]
fn old_ids_of_a_repository_the_rule_refuses_after_a_reload_answer_as_never_given() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let left = left_repository(fixture);
    fixture.reload("extra_secrets = ['**/proj/left']");
    assert_withheld(fixture, &left.pane, &left.change, &left.commit);
}

#[test]
fn old_ids_of_a_removed_repository_answer_as_never_given() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let left = left_repository(fixture);
    fs::remove_dir_all(&left.root).unwrap();
    assert_withheld(fixture, &left.pane, &left.change, &left.commit);
}

#[test]
fn a_changed_file_the_rule_refuses_in_a_checkout_in_use_keeps_its_refusal() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("proj/kept");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&root);
    let change = file(&changes_of(fixture, &pane), "base.txt")["id"].clone();
    fixture.reload("extra_secrets = ['base.txt']");
    let reply = fixture.request("pane.change.open", json!({"pane_id":pane,"id":change}));
    assert_eq!(code(&reply), "change_refused", "{reply}");
    let reply = fixture.request(
        "pane.file.related",
        json!({"pane_id":pane,"file_id":change}),
    );
    assert_eq!(code(&reply), "file_refused", "{reply}");
}

/// A repository `proj/repo` with twelve linked worktrees, `w01` to `w12`.
fn thirteen(fixture: &NamedFileServer) -> Vec<String> {
    let main = fixture.home.join("proj/repo");
    repo(&main, "main");
    let mut names = vec!["repo".to_owned()];
    for n in 1..=12 {
        let name = format!("w{n:02}");
        git(
            &main,
            &["worktree", "add", "-q", "-b", &name, &format!("../{name}")],
        );
        names.push(name);
    }
    names
}

/// How many counts started in each checkout of `names` after `offset`.
fn count_starts(stand_in: &StandIn, offset: usize, names: &[String]) -> Vec<(String, usize)> {
    let calls = lane_calls(stand_in);
    names
        .iter()
        .map(|name| {
            let started = calls[offset..]
                .iter()
                .filter(|line| {
                    line.contains(" status ") && line.contains(&format!("/proj/{name} "))
                })
                .count();
            (name.clone(), started)
        })
        .collect()
}

fn each_once(names: &[String]) -> Vec<(String, usize)> {
    names.iter().map(|name| (name.clone(), 1)).collect()
}

// The fill tests: a count is old after 2 s, and each count takes 0.8 s more,
// so one pass over 13 checkouts two at a time takes 5.6 s, past twice the age.
const FILL_AGE: (&str, &str) = ("HERDR_TEST_COUNT_REFRESH_MS", "2000");
const FILL_AGE_PAST: Duration = Duration::from_millis(2200);
const STATUS_DELAY: &str = "0.8";

/// Asks as the client asks, every 500 ms until the reply is complete.
fn fill(stand_in: &StandIn, pane: &str, names: &[String]) -> (Value, Vec<(String, usize)>) {
    let before = lane_calls(stand_in).len();
    let list = checkouts(&stand_in.fixture, pane);
    assert_eq!(list["partial"], false, "{list}");
    assert!(list.get("retry_ms").is_none(), "{list}");
    lane_quiet(stand_in);
    (list, count_starts(stand_in, before, names))
}

#[test]
fn a_fill_of_old_counts_slower_than_the_age_counts_each_checkout_once() {
    let _lock = test_lock();
    let stand_in = stand_in(&[FILL_AGE, ("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let names = thirteen(fixture);
    let pane = fixture.pane_at(&fixture.home.join("proj/repo"));
    fill(&stand_in, &pane, &names);
    fs::write(base(&stand_in).join("delay-status"), STATUS_DELAY).unwrap();

    thread::sleep(FILL_AGE_PAST);
    let (_, started) = fill(&stand_in, &pane, &names);
    assert_eq!(started, each_once(&names));
    let most = most_at_once(&stand_in, "status");
    assert!((1..=2).contains(&most), "{most} counts at once");

    // A request the age after the fill ended starts the next one, which
    // sees a change made meanwhile.
    fs::write(fixture.home.join("proj/w12/base.txt"), "changed\n").unwrap();
    thread::sleep(FILL_AGE_PAST);
    let (list, started) = fill(&stand_in, &pane, &names);
    assert_eq!(entry(&list, "w12")["total"], 1, "{list}");
    assert_eq!(started, each_once(&names));
}

#[test]
fn a_fill_with_a_failing_count_tries_it_once_and_ends() {
    let _lock = test_lock();
    let stand_in = stand_in(&[FILL_AGE, ("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let names = thirteen(fixture);
    let pane = fixture.pane_at(&fixture.home.join("proj/repo"));
    fill(&stand_in, &pane, &names);
    fs::write(base(&stand_in).join("delay-status"), STATUS_DELAY).unwrap();
    fs::write(base(&stand_in).join("fail-status-w05"), "").unwrap();

    thread::sleep(FILL_AGE_PAST);
    let (list, started) = fill(&stand_in, &pane, &names);
    assert_eq!(started, each_once(&names));
    assert!(entry(&list, "w05").get("total").is_none(), "{list}");
    assert_eq!(entry(&list, "w04")["total"], 0, "{list}");
    assert!(most_at_once(&stand_in, "status") <= 2);
}

#[test]
fn a_cold_fill_slower_than_the_age_counts_each_checkout_once() {
    let _lock = test_lock();
    let stand_in = stand_in(&[FILL_AGE, ("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let names = thirteen(fixture);
    fs::write(base(&stand_in).join("delay-status"), STATUS_DELAY).unwrap();
    let pane = fixture.pane_at(&fixture.home.join("proj/repo"));
    let (list, started) = fill(&stand_in, &pane, &names);
    assert_eq!(entries(&list).len(), 13);
    assert_eq!(started, each_once(&names));
    assert!(most_at_once(&stand_in, "status") <= 2);
}

#[test]
fn a_fill_left_half_done_past_the_age_judges_by_the_clock() {
    let _lock = test_lock();
    let stand_in = stand_in(&[FILL_AGE, ("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let names = thirteen(fixture);
    let pane = fixture.pane_at(&fixture.home.join("proj/repo"));
    fill(&stand_in, &pane, &names);
    fs::write(base(&stand_in).join("delay-status"), STATUS_DELAY).unwrap();

    // One ask starts a fill; its client stops asking.
    thread::sleep(FILL_AGE_PAST);
    let before = lane_calls(&stand_in).len();
    let reply = fixture.request("pane.checkouts", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["partial"], true, "{reply}");
    lane_quiet(&stand_in);
    let half: usize = count_starts(&stand_in, before, &names)
        .iter()
        .map(|(_, started)| started)
        .sum();
    assert!((1..13).contains(&half), "{half} counts in the half fill");

    // Past the age, the counts that half fill made are old too.
    thread::sleep(FILL_AGE_PAST);
    let (_, started) = fill(&stand_in, &pane, &names);
    assert_eq!(started, each_once(&names));
}
