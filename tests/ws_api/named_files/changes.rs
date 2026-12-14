use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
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
        let fixture = NamedFileServer::start_with(
            base.clone(),
            "",
            &[
                ("PATH", &path),
                ("CHANGE_TEST_ROOT", base.to_str().unwrap()),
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
    ws.send(&request("pane.read", json!({"pane_id":pane,"lines":2})));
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
    assert!(!stand_in.calls().contains(root.to_str().unwrap()));
}

#[test]
fn change_review_caps_keep_true_totals_and_end_the_patch_on_a_line() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    for n in 1..600 {
        fs::write(root.join(format!("{n:03}.txt")), "new\n").unwrap();
    }
    let flood = "repeated line from the working file\n".repeat(90_000);
    fs::write(root.join("001.txt"), &flood).unwrap();
    let expected = Command::new("git")
        .current_dir(&root)
        .args(["diff", "--no-index", "--", "/dev/null", "001.txt"])
        .output()
        .unwrap();
    assert_eq!(expected.status.code(), Some(1));
    assert!(expected.stdout.len() > 3 * 1024 * 1024);
    let list = listed(&stand_in.fixture, &pane);
    assert_eq!(list["total"], 600);
    assert_eq!(list["files"].as_array().unwrap().len(), 500);
    let id = &file(&list, "001.txt")["id"];
    let reply = open(&stand_in.fixture, &pane, id);
    let result = &reply["result"];
    assert_eq!(result["bytes"], expected.stdout.len(), "{reply}");
    assert_eq!(result["truncated"], true);
    let patch = result["patch"].as_str().unwrap();
    assert!(patch.len() <= 1_048_576);
    assert!(patch.ends_with('\n'));
    assert!(expected.stdout.starts_with(patch.as_bytes()));
    assert!(patch.len() > 1_048_000);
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
