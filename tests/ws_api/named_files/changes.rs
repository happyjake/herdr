use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    command
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = git_command(cwd).args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {:?}", output);
    String::from_utf8(output.stdout).unwrap()
}

fn repo(root: &Path, branch: &str) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", branch]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    fs::write(root.join("base.txt"), "original\n").unwrap();
    commit(root);
}

fn commit(root: &Path) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "snapshot"]);
}

fn changes(fixture: &NamedFileServer, pane: &str) -> Value {
    let reply = fixture.request("pane.changes", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["type"], "pane_changes", "{reply}");
    reply["result"].clone()
}

fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "condition did not become true");
        thread::sleep(Duration::from_millis(35));
    }
}

fn listed(fixture: &NamedFileServer, pane: &str) -> Value {
    until(|| {
        let result = changes(fixture, pane);
        (result["partial"] == false).then_some(result)
    })
}

fn open(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = fixture.request("pane.change.open", json!({"pane_id":pane,"id":id}));
        (reply["result"]["pending"] != true).then_some(reply)
    })
}

fn file<'a>(list: &'a Value, path: &str) -> &'a Value {
    list["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == path)
        .unwrap_or_else(|| panic!("missing {path}: {list}"))
}

struct StandIn {
    fixture: NamedFileServer,
    log: PathBuf,
}

impl StandIn {
    fn start() -> Self {
        let base = unique_test_dir();
        let bin = base.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let log = base.join("git.log");
        let program = bin.join("git");
        fs::write(
            &program,
            r#"#!/bin/sh
cwd=$PWD
prev=
for arg do
    if [ "$prev" = '-C' ]; then cwd=$arg; fi
    prev=$arg
done
case "$cwd" in "$CHANGE_TEST_ROOT"/*) ;; *) exit 75;; esac
if [ "${cwd##*/}" = checkout ]; then
    printf '%s\t%s\t%s\t%s\n' "$$" "$GIT_OPTIONAL_LOCKS" "$(ps -o nice= -p "$$")" "$*" >> "$CHANGE_TEST_LOG"
    case " $* " in
        *' --no-optional-locks '*) ;;
        *) exec /usr/bin/git "$@";;
    esac
    if [ -e "$cwd/.git/fail" ]; then exit 75; fi
    case " $* " in
        *' version '*) if [ -e "$cwd/.git/legacy" ]; then printf 'git version 2.39.0\n'; exit 0; fi;;
    esac
    if [ -e "$cwd/.git/stall" ]; then
        while [ -e "$cwd/.git/stall" ]; do sleep .04; done
    fi
fi
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let canonical = base.canonicalize().unwrap();
        let fixture = NamedFileServer::start_with(
            base.clone(),
            "",
            &[
                ("PATH", &path),
                ("CHANGE_TEST_ROOT", canonical.to_str().unwrap()),
                ("CHANGE_TEST_LOG", log.to_str().unwrap()),
            ],
        );
        Self { fixture, log }
    }

    fn checkout(&self, name: &str) -> (PathBuf, String) {
        let root = self.fixture.home.join(name).join("checkout");
        repo(&root, "main");
        fs::write(root.join("base.txt"), "edited\n").unwrap();
        let pane = self.fixture.pane_at(&root);
        (root, pane)
    }

    fn calls(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn child(&self, after: usize) -> i32 {
        until(|| {
            self.calls()
                .lines()
                .skip(after)
                .find(|line| {
                    line.contains(" --no-optional-locks ")
                        || line.contains("\t--no-optional-locks ")
                })
                .and_then(|line| line.split('\t').next()?.parse().ok())
        })
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: Signal zero only observes the test child.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn change_review_hold_returns_partial_and_keeps_the_answer() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let stall = root.join(".git/stall");
    fs::write(&stall, "").unwrap();
    let start = Instant::now();
    let partial = changes(&stand_in.fixture, &pane);
    assert_eq!(partial["partial"], true, "{partial}");
    assert_eq!(partial["retry_ms"], 500);
    assert!(start.elapsed() < Duration::from_millis(850));
    let child = stand_in.child(0);
    assert!(alive(child));
    fs::remove_file(stall).unwrap();
    let full = listed(&stand_in.fixture, &pane);
    assert_eq!(file(&full, "base.txt")["added"], 1);
    assert_eq!(full["total"], 1);
}

#[test]
fn change_review_stuck_git_is_reaped_after_the_reply_budget() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join(".git/stall"), "").unwrap();
    let start = Instant::now();
    assert_eq!(changes(&stand_in.fixture, &pane)["partial"], true);
    assert!(start.elapsed() < Duration::from_secs(2));
    let child = stand_in.child(0);
    until(|| (!alive(child)).then_some(()));
    let failed = changes(&stand_in.fixture, &pane);
    assert_eq!(failed["reason"], "git_failed", "{failed}");
}

#[test]
fn change_review_same_connection_keeps_delivering_pane_reads() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let server = stand_in.fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    fs::write(root.join(".git/stall"), "").unwrap();
    let start = Instant::now();
    ws.send(&request("pane.changes", json!({"pane_id":pane})));
    ws.send(&request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":2}),
    ));
    assert_eq!(
        ws.read_json(Duration::from_secs(3))["result"]["partial"],
        true
    );
    assert_eq!(
        ws.read_json(Duration::from_secs(3))["result"]["type"],
        "pane_read"
    );
    assert!(start.elapsed() < Duration::from_millis(850));
    assert!(alive(stand_in.child(0)));
}

#[test]
fn change_review_newer_open_cancels_and_reaps_the_previous_git() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join("second.txt"), "second\n").unwrap();
    let list = listed(&stand_in.fixture, &pane);
    fs::write(root.join(".git/stall"), "").unwrap();
    let after = stand_in.calls().lines().count();
    let first = stand_in.fixture.request(
        "pane.change.open",
        json!({"pane_id":pane,"id":file(&list,"base.txt")["id"]}),
    );
    assert_eq!(first["result"]["pending"], true, "{first}");
    assert_eq!(first["result"]["retry_ms"], 500);
    let child = stand_in.child(after);
    let second = &file(&list, "second.txt")["id"];
    let replacement = stand_in
        .fixture
        .request("pane.change.open", json!({"pane_id":pane,"id":second}));
    assert_eq!(replacement["result"]["pending"], true, "{replacement}");
    assert!(!alive(child));
    fs::remove_file(root.join(".git/stall")).unwrap();
    assert_eq!(
        open(&stand_in.fixture, &pane, second)["result"]["path"],
        "second.txt"
    );
}

#[test]
fn change_review_saturated_lane_answers_busy_without_queueing() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let checkouts: Vec<_> = (0..5).map(|n| stand_in.checkout(&n.to_string())).collect();
    for (root, pane) in &checkouts[..4] {
        fs::write(root.join(".git/stall"), "").unwrap();
        assert_eq!(changes(&stand_in.fixture, pane)["partial"], true);
    }
    let (root, pane) = &checkouts[4];
    let start = Instant::now();
    let reply = stand_in
        .fixture
        .request("pane.changes", json!({"pane_id":pane}));
    assert_eq!(reply["error"]["code"], "changes_busy", "{reply}");
    assert!(start.elapsed() < Duration::from_millis(200));
    assert!(!stand_in
        .calls()
        .contains(root.canonicalize().unwrap().to_str().unwrap()));
}

#[test]
fn change_review_caps_keep_true_totals_and_end_the_patch_on_a_line() {
    const PATCH_LIMIT: usize = 1_048_576;
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    for n in 1..600 {
        fs::write(root.join(format!("{n:03}.txt")), "new\n").unwrap();
    }
    let flood = "repeated line from the working file\n".repeat(90_000);
    fs::write(root.join("001.txt"), &flood).unwrap();
    git(&root, &["config", "diff.external", "false"]);
    let expected = git_command(&root)
        .args([
            "--no-pager",
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--abbrev=7",
            "--",
            "/dev/null",
            "001.txt",
        ])
        .output()
        .unwrap();
    assert_eq!(expected.status.code(), Some(1));
    assert!(expected.stdout.len() > 3 * 1024 * 1024);
    let list = listed(&stand_in.fixture, &pane);
    assert_eq!(list["total"], 600);
    assert_eq!(list["files"].as_array().unwrap().len(), 500);
    let id = &file(&list, "001.txt")["id"];
    let server = stand_in.fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let reply = until(|| {
        let reply = ws.request(&request(
            "pane.change.open",
            json!({"pane_id":pane,"id":id}),
        ));
        (reply["result"]["pending"] != true).then_some(reply)
    });
    let result = &reply["result"];
    assert_eq!(result["bytes"], expected.stdout.len(), "full patch size");
    assert_eq!(result["truncated"], true);
    let patch = result["patch"].as_str().unwrap();
    let line_end = expected.stdout[..PATCH_LIMIT]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .unwrap()
        + 1;
    assert_eq!(patch.len(), line_end, "longest complete-line prefix");
    assert!(expected.stdout.starts_with(patch.as_bytes()));
}

#[test]
fn change_review_git_commands_disable_locks_and_external_programs_and_are_niced() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    let list = listed(&stand_in.fixture, &pane);
    assert_eq!(
        open(&stand_in.fixture, &pane, &file(&list, "base.txt")["id"])["result"]["type"],
        "pane_change"
    );
    let calls = stand_in.calls();
    let mut git_calls = 0;
    for line in calls.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let args = fields[3];
        if !args.contains("safe.directory=") && !args.contains("--no-pager") {
            continue;
        }
        git_calls += 1;
        assert_eq!(fields[1], "0", "{line}");
        assert!(
            args.split_whitespace()
                .any(|arg| arg == "--no-optional-locks"),
            "{line}"
        );
        assert!(fields[2].trim().parse::<i32>().unwrap() >= 5, "{line}");
        for verb in [
            "fetch",
            "pull",
            "push",
            "remote",
            "ls-remote",
            "update-index",
            "update-ref",
            "submodule",
        ] {
            assert!(!args.split_whitespace().any(|arg| arg == verb), "{line}");
        }
    }
    assert!(git_calls > 1, "{calls}");
    fs::write(root.join(".git/fail"), "").unwrap();
    fs::write(root.join("base.txt"), "changed again and longer\n").unwrap();
    assert_eq!(listed(&stand_in.fixture, &pane)["reason"], "git_failed");
}

#[test]
fn change_review_older_git_can_open_an_edit_without_pipe_support() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join(".git/legacy"), "").unwrap();
    let list = listed(&stand_in.fixture, &pane);
    let row = file(&list, "base.txt");
    assert_eq!(row["added"], 1);
    assert_eq!(row["removed"], 1);
    let result = open(&stand_in.fixture, &pane, &row["id"]);
    let patch = result["result"]["patch"].as_str().unwrap();
    assert!(
        patch.ends_with("@@ -1 +1 @@\n-original\n+edited\n"),
        "{patch}"
    );
    assert!(!stand_in.calls().contains("--no-index"));
}

#[test]
fn change_review_real_checkout_lists_each_kind_and_opens_the_matching_change() {
    use std::os::unix::fs::symlink;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let dependency = fixture.home.join("dependency");
    repo(&root, "main");
    repo(&dependency, "main");
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/remove.txt"), "remove\nthis\n").unwrap();
    fs::write(root.join("rename-old.txt"), "keep the contents\n").unwrap();
    fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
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
    commit(&root);
    let before = git(&dependency, &["rev-parse", "HEAD"]);
    fs::write(dependency.join("base.txt"), "next\n").unwrap();
    commit(&dependency);
    let after = git(&dependency, &["rev-parse", "HEAD"]);
    git(&root, &["switch", "-qc", "topic"]);
    fs::write(root.join("base.txt"), "from the branch\n").unwrap();
    fs::rename(root.join("rename-old.txt"), root.join("renamed.txt")).unwrap();
    fs::write(root.join("src/new.txt"), "committed new\n").unwrap();
    commit(&root);
    git(
        &root.join("module"),
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            dependency.to_str().unwrap(),
            "main",
        ],
    );
    git(
        &root.join("module"),
        &["checkout", "--detach", "-q", after.trim()],
    );
    fs::write(root.join("base.txt"), "from the branch and the worktree\n").unwrap();
    fs::remove_file(root.join("src/remove.txt")).unwrap();
    fs::write(root.join("src/untracked.txt"), "untracked\n").unwrap();
    fs::write(root.join("binary.dat"), b"binary\0contents").unwrap();
    fs::write(root.join("ignored.txt"), "ignored\n").unwrap();
    fs::write(root.join(".git/never-read"), "content outside the link\n").unwrap();
    symlink(".git/never-read", root.join("link.txt")).unwrap();
    let pane = fixture.pane_at(&root.join("src"));

    let list = listed(&fixture, &pane);
    assert_eq!(list["total"], 8, "{list}");
    assert_eq!(list["hidden"], 0);
    assert_eq!(list["checkout"]["branch"], "topic");
    assert_eq!(list["checkout"]["default_branch"], "main");
    assert_eq!(list["checkout"]["on_default"], false);
    let paths: Vec<_> = list["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "base.txt",
            "binary.dat",
            "link.txt",
            "module",
            "renamed.txt",
            "src/new.txt",
            "src/remove.txt",
            "src/untracked.txt"
        ]
    );
    assert_eq!(file(&list, "base.txt")["kind"], "edited");
    assert_eq!(file(&list, "base.txt")["uncommitted"], true);
    assert_eq!(file(&list, "base.txt")["printed"], "~/checkout/base.txt");
    assert_eq!(file(&list, "base.txt")["added"], 1);
    assert_eq!(file(&list, "base.txt")["removed"], 1);
    assert_eq!(file(&list, "renamed.txt")["kind"], "renamed");
    assert_eq!(file(&list, "renamed.txt")["from"], "rename-old.txt");
    assert_eq!(file(&list, "renamed.txt")["uncommitted"], false);
    assert_eq!(file(&list, "src/new.txt")["kind"], "new");
    assert_eq!(file(&list, "src/new.txt")["uncommitted"], false);
    assert_eq!(file(&list, "src/remove.txt")["kind"], "deleted");
    assert_eq!(file(&list, "src/remove.txt")["removed"], 2);
    assert_eq!(file(&list, "src/untracked.txt")["printed"], "untracked.txt");
    assert_eq!(file(&list, "src/untracked.txt")["untracked"], true);
    assert_eq!(file(&list, "binary.dat")["binary"], true);
    assert!(file(&list, "binary.dat").get("added").is_none());
    assert_eq!(file(&list, "module")["kind"], "submodule");
    let get = |path| open(&fixture, &pane, &file(&list, path)["id"])["result"].clone();
    for (path, text) in [
        ("base.txt", "+from the branch and the worktree\n"),
        ("src/remove.txt", "-remove\n-this\n"),
        ("link.txt", "+.git/never-read\n"),
    ] {
        let result = get(path);
        let patch = result["patch"]
            .as_str()
            .unwrap_or_else(|| panic!("{result}"));
        assert!(patch.contains(text), "{patch}");
        assert!(!patch.contains("content outside the link"));
        assert_eq!(result["bytes"], patch.len());
        assert_eq!(result["truncated"], false);
        assert!(!result["hash"].as_str().unwrap().is_empty());
    }
    let binary = get("binary.dat");
    assert_eq!(binary["binary"], true);
    assert!(binary.get("patch").is_none());
    let submodule = get("module");
    assert_eq!(submodule["kind"], "submodule");
    assert!(before.starts_with(submodule["from_commit"].as_str().unwrap()));
    assert!(after.starts_with(submodule["to_commit"].as_str().unwrap()));
    assert!(submodule.get("patch").is_none());
    let cached = listed(&fixture, &pane);
    assert_eq!(cached["files"], list["files"]);
    assert!(cached["age_ms"].as_u64().unwrap() > 0);
    let count = until(|| {
        let reply = fixture.request("pane.changes", json!({"pane_id":pane,"count_only":true}));
        assert_eq!(reply["result"]["type"], "pane_changes", "{reply}");
        (reply["result"]["partial"] == false).then(|| reply["result"].clone())
    });
    assert_eq!(count["total"], 8);
    assert!(count.get("files").is_none());
}

#[test]
fn change_review_default_uses_only_existing_local_branches_in_order() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "master");
    git(&root, &["branch", "preferred"]);
    git(&root, &["branch", "main"]);
    git(&root, &["branch", "origin-default"]);
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/origin-default",
        ],
    );
    git(&root, &["config", "land.default", "preferred"]);
    git(&root, &["switch", "-qc", "topic"]);
    fs::write(root.join("branch.txt"), "branch change\n").unwrap();
    commit(&root);
    let pane = fixture.pane_at(&root);
    let first = listed(&fixture, &pane);
    assert_eq!(first["checkout"]["default_branch"], "preferred");
    assert_eq!(first["total"], 1);
    git(&root, &["config", "land.default", "missing"]);
    assert_eq!(
        listed(&fixture, &pane)["checkout"]["default_branch"],
        "origin-default"
    );
    git(&root, &["branch", "-D", "origin-default"]);
    assert_eq!(
        listed(&fixture, &pane)["checkout"]["default_branch"],
        "main"
    );
    git(&root, &["branch", "-D", "main"]);
    assert_eq!(
        listed(&fixture, &pane)["checkout"]["default_branch"],
        "master"
    );
    git(&root, &["branch", "-D", "master"]);
    fs::write(root.join("uncommitted.txt"), "working\n").unwrap();
    let no_default = listed(&fixture, &pane);
    assert!(no_default["checkout"]["default_branch"].is_null());
    assert_eq!(no_default["total"], 1);
    assert_eq!(no_default["files"][0]["path"], "uncommitted.txt");
    git(&root, &["branch", "main", "preferred"]);
    git(&root, &["checkout", "--detach", "-q", "topic"]);
    let detached = listed(&fixture, &pane);
    assert!(detached["checkout"]["branch"].is_null());
    assert_eq!(detached["checkout"]["default_branch"], "main");
    assert_eq!(detached["total"], 2);
    git(&root, &["switch", "-q", "main"]);
    let on_default = listed(&fixture, &pane);
    assert_eq!(on_default["checkout"]["on_default"], true);
    assert_eq!(on_default["total"], 1);
    assert_eq!(on_default["checkout"]["id"], first["checkout"]["id"]);
}

#[test]
fn change_review_linked_worktree_and_held_index_lock_need_no_repository_write() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let linked = fixture.home.join("linked");
    repo(&root, "main");
    git(
        &root,
        &["worktree", "add", "-qb", "topic", linked.to_str().unwrap()],
    );
    fs::write(linked.join("base.txt"), "linked edit\n").unwrap();
    let git_dir = PathBuf::from(git(&linked, &["rev-parse", "--absolute-git-dir"]).trim());
    let index = git_dir.join("index");
    let before = fs::read(&index).unwrap();
    let mtime = fs::metadata(&index).unwrap().modified().unwrap();
    let lock = git_dir.join("index.lock");
    fs::write(&lock, "other process owns this lock").unwrap();
    let pane = fixture.pane_at(&linked);
    let list = listed(&fixture, &pane);
    assert_eq!(list["checkout"]["name"], "linked");
    assert_eq!(list["checkout"]["default_branch"], "main");
    let id = &file(&list, "base.txt")["id"];
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");
    assert_eq!(
        fs::read_to_string(&lock).unwrap(),
        "other process owns this lock"
    );
    fs::remove_file(&lock).unwrap();
    assert_eq!(listed(&fixture, &pane)["total"], 1);
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");
    assert!(!lock.exists());
    assert!(!root.join(".git/index.lock").exists());
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), mtime);
    let outside = listed(&fixture, &fixture.pane());
    assert_eq!(outside["reason"], "no_checkout");
    assert!(outside["checkout"].is_null());
    assert_eq!(outside["total"], 0);
}

#[test]
fn change_review_ids_are_pane_local_and_open_rechecks_the_hand_over_rule() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "changed and allowed\n").unwrap();
    fs::write(root.join(".env"), "secret fixture\n").unwrap();
    let pane = fixture.pane_at(&root);
    let other = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    assert_eq!(list["total"], 1);
    assert_eq!(list["hidden"], 1);
    assert!(!list.to_string().contains(".env"));
    let id = &file(&list, "base.txt")["id"];
    let encoded = id.as_str().unwrap();
    assert_eq!(encoded.len(), 24);
    assert!(encoded.starts_with("g_"));
    for forged in [json!("g_not-an-id"), json!("g_AAAAAAAAAAAAAAAAAAAAAA")] {
        assert_eq!(
            open(&fixture, &pane, &forged)["error"]["code"],
            "change_unknown"
        );
    }
    assert_eq!(
        open(&fixture, &other, id)["error"]["code"],
        "change_unknown"
    );
    let allowed = open(&fixture, &pane, id);
    assert_eq!(allowed["result"]["type"], "pane_change", "{allowed}");
    let hash = allowed["result"]["hash"].clone();
    fixture.reload("extra_secrets = ['base.txt']");
    assert_eq!(open(&fixture, &pane, id)["error"]["code"], "change_refused");
    let hidden = listed(&fixture, &pane);
    assert_eq!(hidden["total"], 0);
    assert_eq!(hidden["hidden"], 2);
    assert!(!hidden.to_string().contains("base.txt"));
    fixture.reload("extra_secrets = []");
    assert_eq!(open(&fixture, &pane, id)["result"]["hash"], hash);
    fs::write(root.join("base.txt"), "original\n").unwrap();
    assert_eq!(open(&fixture, &pane, id)["error"]["code"], "change_gone");

    let protected = fixture
        .server
        .as_ref()
        .unwrap()
        .config_home
        .join("herdr-dev")
        .join("protected");
    repo(&protected, "main");
    fs::write(protected.join("base.txt"), "protected fixture\n").unwrap();
    let protected_pane = fixture.pane_at(&protected);
    let protected_list = listed(&fixture, &protected_pane);
    assert_eq!(protected_list["hidden"], 1, "{protected_list}");
    assert_eq!(protected_list["total"], 0);
    assert!(!protected_list.to_string().contains("base.txt"));
}

#[test]
fn change_review_feature_off_and_named_file_wire_bytes_are_preserved() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "changed\n").unwrap();
    let pane = fixture.pane_at(&root);
    fixture.print(&pane, "base.txt\nrows ready");
    let address = fixture.server.as_ref().unwrap().ws_addr;
    let mut ws = WsClient::connect(address, TEST_TOKEN);
    let read = json!({"pane_id":pane,"source":"recent","named_files":true,"lines":2});
    let read_before = raw_reply(&mut ws, "pane.read", read.clone());
    let named_before = raw_reply(&mut ws, "pane.files", json!({"pane_id":pane}));
    let named: Value = serde_json::from_str(&named_before).unwrap();
    let named_id = &named["result"]["files"][0]["id"];
    assert!(named_id.is_string());
    let named_params = json!({"pane_id":pane,"file_id":named_id});
    let open_before = raw_reply(&mut ws, "pane.file.open", named_params.clone());
    let ping = fixture.request("ping", json!({}));
    assert_eq!(
        ping["result"]["capabilities"]["named_files"]["changes"],
        true
    );
    let list = listed(&fixture, &pane);
    let id = &file(&list, "base.txt")["id"];
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");
    assert_eq!(raw_reply(&mut ws, "pane.read", read), read_before);
    assert_eq!(
        raw_reply(&mut ws, "pane.files", json!({"pane_id":pane})),
        named_before
    );
    assert_eq!(
        raw_reply(&mut ws, "pane.file.open", named_params),
        open_before
    );

    fixture.reload("enabled = false");
    let ping = fixture.request("ping", json!({}));
    assert!(ping["result"]["capabilities"].get("named_files").is_none());
    assert_eq!(
        fixture.request("pane.changes", json!({"pane_id":pane}))["error"]["code"],
        "named_files_off"
    );
    assert_eq!(
        open(&fixture, &pane, id)["error"]["code"],
        "named_files_off"
    );
}

#[test]
fn change_review_refuses_files_after_the_checkout_leaves_the_allowed_area() {
    let _lock = test_lock();
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    if ["/tmp", "/private/tmp", "/var/tmp"].iter().any(|root| {
        Path::new(root)
            .canonicalize()
            .is_ok_and(|root| checkout.starts_with(root))
    }) {
        return;
    }
    let unique = unique_test_dir();
    let outside = ExternalDir(checkout.join(format!(
        ".{}",
        unique.file_name().unwrap().to_str().unwrap()
    )));
    repo(&outside.0, "main");
    fs::write(outside.0.join("base.txt"), "outside edit\n").unwrap();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane_at(&outside.0);
    let refused = listed(&fixture, &pane);
    assert_eq!(refused["hidden"], 1, "{refused}");
    assert_eq!(refused["total"], 0);
    assert!(!refused.to_string().contains("base.txt"));

    let root = serde_json::to_string(&outside.0).unwrap();
    fixture.reload(&format!("extra_roots = [{root}]"));
    let listed = listed(&fixture, &pane);
    let id = &file(&listed, "base.txt")["id"];
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");
    fixture.reload("extra_roots = []");
    assert_eq!(open(&fixture, &pane, id)["error"]["code"], "change_refused");
}

#[test]
fn change_review_ignores_repository_program_hooks_and_filters() {
    let _lock = test_lock();
    // The ordinary pane checkout indicator can also run Git. Neutralize its
    // inherited config while the change lane exercises its own settings.
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[
            ("GIT_CONFIG_COUNT", "3"),
            ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
            ("GIT_CONFIG_VALUE_0", "false"),
            ("GIT_CONFIG_KEY_1", "filter.probe.clean"),
            ("GIT_CONFIG_VALUE_1", ""),
            ("GIT_CONFIG_KEY_2", "filter.probe.process"),
            ("GIT_CONFIG_VALUE_2", ""),
        ],
    );
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(
        root.join(".gitattributes"),
        "*.txt diff=probe filter=probe\n",
    )
    .unwrap();
    commit(&root);
    let marker = root.join(".git/ran-hook");
    let script = root.join(".git/probe");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    for key in [
        "core.fsmonitor",
        "core.pager",
        "diff.external",
        "diff.probe.command",
        "diff.probe.textconv",
        "filter.probe.clean",
        "filter.probe.process",
    ] {
        git(&root, &["config", key, script.to_str().unwrap()]);
    }
    fs::write(root.join("base.txt"), "working contents\n").unwrap();
    let pane = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    let opened = open(&fixture, &pane, &file(&list, "base.txt")["id"]);
    assert!(opened["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+working contents\n"));
    assert!(!marker.exists());
}
