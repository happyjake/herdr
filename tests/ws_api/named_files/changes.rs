use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[path = "changes/checkouts.rs"]
mod checkouts;
#[path = "changes/fixes.rs"]
mod fixes;
#[path = "changes/issue_tracker.rs"]
mod issue_tracker;
#[path = "changes/lines_and_names.rs"]
mod lines_and_names;
#[path = "changes/marks.rs"]
mod marks;
#[path = "changes/named_commits.rs"]
mod named_commits;
#[path = "changes/search.rs"]
mod search;
#[path = "changes/tree.rs"]
mod tree;
#[path = "changes/work.rs"]
mod work;
#[path = "changes/written_files.rs"]
mod written_files;

fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .args(["-c", "core.editor=true"])
        .current_dir(cwd)
        .env("GIT_EDITOR", "true")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    command
}

pub(super) fn git(cwd: &Path, args: &[&str]) -> String {
    let output = git_command(cwd).args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {:?}", output);
    String::from_utf8(output.stdout).unwrap()
}

pub(super) fn repo(root: &Path, branch: &str) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", branch]);
    git(root, &["config", "--local", "user.name", "Test"]);
    git(
        root,
        &["config", "--local", "user.email", "test@example.invalid"],
    );
    fs::write(root.join("base.txt"), "original\n").unwrap();
    commit(root);
}

pub(super) fn commit(root: &Path) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "snapshot"]);
}

fn changes(fixture: &NamedFileServer, pane: &str) -> Value {
    let reply = fixture.request("pane.changes", json!({"pane_id":pane}));
    assert_eq!(reply["result"]["type"], "pane_changes", "{reply}");
    reply["result"].clone()
}

pub(super) fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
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
    list_when(fixture, pane, |_| true)
}

fn list_when(fixture: &NamedFileServer, pane: &str, ready: impl Fn(&Value) -> bool) -> Value {
    until(|| {
        let result = changes(fixture, pane);
        (result["partial"] == false && ready(&result)).then_some(result)
    })
}

fn open(fixture: &NamedFileServer, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = fixture.request("pane.change.open", json!({"pane_id":pane,"id":id}));
        (reply["result"]["pending"] != true).then_some(reply)
    })
}

fn open_ws(ws: &mut WsClient, pane: &str, id: &Value) -> Value {
    until(|| {
        let reply = ws.request(&request(
            "pane.change.open",
            json!({"pane_id":pane,"id":id}),
        ));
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
        Self::with_env(&[])
    }

    fn with_env(extra_env: &[(&str, &str)]) -> Self {
        Self::with_config("", extra_env)
    }

    fn with_config(config: &str, extra_env: &[(&str, &str)]) -> Self {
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
if [ "${cwd##*/}" = checkout ] || [ -n "$CHANGE_TEST_EVERY_CHECKOUT" ]; then
    priority=
    if [ -z "$CHANGE_TEST_SKIP_NICE_LOG" ]; then priority=$(ps -o nice= -p "$$"); fi
    printf '%s\t%s\t%s\t%s\n' "$$" "$GIT_OPTIONAL_LOCKS" "$priority" "$*" >> "$CHANGE_TEST_LOG"
    case " $* " in
        *' --no-optional-locks '*) ;;
        *) exec /usr/bin/git "$@";;
    esac
    if [ -e "$cwd/.git/fail" ]; then exit 75; fi
    if [ -e "$CHANGE_TEST_ROOT/delay-every" ]; then sleep "$(cat "$CHANGE_TEST_ROOT/delay-every")"; fi
    if [ -e "$cwd/.git/trace-index" ]; then
        GIT_TRACE2_EVENT="$cwd/.git/trace-index.jsonl"
        export GIT_TRACE2_EVENT
    fi
    case " $* " in
        *' diff-tree '*)
            while [ -e "$cwd/.git/stall-diff-tree" ]; do sleep .04; done;;
        *' grep '*)
            while [ -e "$cwd/.git/stall-grep" ]; do sleep .04; done;;
        *' blame '*)
            while [ -e "$cwd/.git/stall-blame" ]; do sleep .04; done
            if [ -e "$cwd/.git/edit-during-blame" ]; then
                printf 'written while git ran\n' >> "$cwd/$(cat "$cwd/.git/edit-during-blame")"
                rm -f "$cwd/.git/edit-during-blame"
            fi;;
        *' show '*)
            while [ -e "$cwd/.git/stall-show" ]; do sleep .04; done;;
        *' ls-files '*)
            while [ -e "$cwd/.git/stall-index" ]; do sleep .04; done
            if [ -e "$cwd/.git/fail-index" ]; then exit 75; fi
            if [ -e "$cwd/.git/mark-index-exit" ]; then
                exit_code=0
                /usr/bin/git "$@" || exit_code=$?
                : > "$cwd/.git/index-exited"
                exit "$exit_code"
            fi;;
        *' log '*)
            while [ -e "$cwd/.git/stall-history" ]; do sleep .04; done
            if [ -e "$cwd/.git/fail-history" ]; then
                if [ -n "$CHANGE_TEST_LOG_ENDS" ]; then printf '%s\tend\n' "$$" >> "$CHANGE_TEST_LOG"; fi
                exit 75
            fi;;
        *' worktree list '*)
            while [ -e "$CHANGE_TEST_ROOT/stall-worktrees-${cwd##*/}" ]; do sleep .04; done
            while [ -e "$CHANGE_TEST_ROOT/stall-worktrees" ]; do sleep .04; done
            if [ -e "$CHANGE_TEST_ROOT/fail-worktrees" ]; then exit 75; fi;;
        *' status '*)
            while [ -e "$CHANGE_TEST_ROOT/stall-status" ]; do sleep .04; done
            while [ -e "$CHANGE_TEST_ROOT/stall-status-${cwd##*/}" ]; do sleep .04; done
            if [ -e "$CHANGE_TEST_ROOT/delay-status" ]; then sleep "$(cat "$CHANGE_TEST_ROOT/delay-status")"; fi
            if [ -e "$CHANGE_TEST_ROOT/fail-status-${cwd##*/}" ]; then
                if [ -n "$CHANGE_TEST_LOG_ENDS" ]; then printf '%s\tend\n' "$$" >> "$CHANGE_TEST_LOG"; fi
                exit 75
            fi;;
        *' cat-file '*)
            while [ -e "$CHANGE_TEST_ROOT/stall-message" ]; do sleep .04; done;;
        *' --get-all remote.origin.url '*)
            while [ -e "$cwd/.git/stall-origin" ]; do sleep .04; done;;
    esac
    case " $* " in
        *' diff '*' --numstat '*)
            while [ -e "$cwd/.git/stall-list" ]; do sleep .04; done;;
        *' --untracked-files=all '*|*' --others '*)
            if [ -e "$cwd/.git/delay" ]; then sleep "$(cat "$cwd/.git/delay")"; fi;;
    esac
    case " $* " in
        *' status '*' -- base.txt '*|*' status '*' -- second.txt '*|*' diff '*' -U3 '*' -- base.txt '*)
            while [ -e "$cwd/.git/stall-opens" ]; do sleep .04; done;;
        *' -U0 '*)
            if [ -e "$cwd/.git/stall-hunks" ]; then
                if [ ! -e "$cwd/.git/hunks-printed" ]; then
                    exit_code=0
                    /usr/bin/git "$@" || exit_code=$?
                    : > "$cwd/.git/hunks-printed"
                    while [ -e "$cwd/.git/stall-hunks" ]; do sleep .04; done
                    if [ -e "$cwd/.git/fail-completed-hunks" ]; then exit 75; fi
                    exit "$exit_code"
                fi
            fi
            while [ -e "$cwd/.git/stall-hunks-retry" ]; do sleep .04; done;;
    esac
    if [ -e "$cwd/.git/stall" ]; then
        while [ -e "$cwd/.git/stall" ]; do sleep .04; done
    fi
    if [ -n "$CHANGE_TEST_LOG_ENDS" ]; then
        exit_code=0
        /usr/bin/git "$@" || exit_code=$?
        printf '%s\tend\n' "$$" >> "$CHANGE_TEST_LOG"
        exit "$exit_code"
    fi
fi
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let canonical = base.canonicalize().unwrap();
        // A freshly written script's first exec can be held by the system's
        // scanner for seconds: run it once before anything is timed.
        Command::new(&program)
            .env("CHANGE_TEST_ROOT", &canonical)
            .status()
            .unwrap();
        let mut env = vec![
            ("PATH", path.as_str()),
            ("CHANGE_TEST_ROOT", canonical.to_str().unwrap()),
            ("CHANGE_TEST_LOG", log.to_str().unwrap()),
        ];
        env.extend_from_slice(extra_env);
        let fixture = NamedFileServer::start_with(base.clone(), config, &env);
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
        self.child_matching(after, |_| true)
    }

    fn child_matching(&self, after: usize, matches: impl Fn(&str) -> bool) -> i32 {
        until(|| {
            self.calls()
                .lines()
                .skip(after)
                .find(|line| {
                    matches(line)
                        && (line.contains(" --no-optional-locks ")
                            || line.contains("\t--no-optional-locks "))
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
    let stall = root.join(".git/stall-opens");
    fs::write(&stall, "").unwrap();
    let after = stand_in.calls().lines().count();
    let first = stand_in.fixture.request(
        "pane.change.open",
        json!({"pane_id":pane,"id":file(&list,"base.txt")["id"]}),
    );
    assert_eq!(first["result"]["pending"], true, "{first}");
    assert_eq!(first["result"]["retry_ms"], 500);
    let child = stand_in.child_matching(after, |line| {
        (line.contains(" status ") || line.contains(" -U3 ")) && line.ends_with(" -- base.txt")
    });
    assert!(
        alive(child),
        "the first Git process should still be stalled"
    );
    let second = &file(&list, "second.txt")["id"];
    let reap_deadline = Instant::now() + Duration::from_secs(2);
    let replacement = stand_in
        .fixture
        .request("pane.change.open", json!({"pane_id":pane,"id":second}));
    assert_eq!(replacement["result"]["pending"], true, "{replacement}");
    // The pending response can arrive before the cancelled worker is scheduled.
    while alive(child) {
        assert!(
            Instant::now() < reap_deadline,
            "replaced Git process was not reaped"
        );
        thread::sleep(Duration::from_millis(10));
    }
    fs::remove_file(stall).unwrap();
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
fn fresh_change_lists_and_counts_do_not_start_another_scan() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    for count_only in [false, true] {
        let (root, pane) = stand_in.checkout(if count_only { "count" } else { "list" });
        let ask = || {
            stand_in.fixture.request(
                "pane.changes",
                json!({"pane_id":pane,"count_only":count_only}),
            )["result"]
                .clone()
        };
        let first = until(|| {
            let answer = ask();
            (answer["partial"] == false).then_some(answer)
        });
        assert_eq!(first["total"], 1);
        let root = root.canonicalize().unwrap();
        let scans = || {
            stand_in
                .calls()
                .lines()
                .filter(|line| {
                    line.contains(root.to_str().unwrap())
                        && line.contains(" --git-common-dir --git-path objects")
                })
                .count()
        };
        assert_eq!(scans(), 1);
        let fresh = ask();
        assert_eq!(fresh["total"], 1, "{fresh}");
        assert!(fresh.get("retry_ms").is_none(), "{fresh}");
        assert_eq!(scans(), 1);
        thread::sleep(Duration::from_secs(2));
        let older = ask();
        assert_eq!(older["retry_ms"], 500, "{older}");
        until(|| (scans() == 2).then_some(()));
    }
}

#[test]
fn a_joined_change_list_reports_its_scan_age() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("joined");
    git(&root, &["add", "--", "base.txt"]);
    let stall = root.join(".git/stall-list");
    fs::write(&stall, "").unwrap();
    assert_eq!(changes(&stand_in.fixture, &pane)["partial"], true);
    stand_in.child_matching(0, |line| line.contains(" --numstat "));
    let server = stand_in.fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    thread::scope(|scope| {
        let joined = scope.spawn(|| ws.request(&request("pane.changes", json!({"pane_id":pane}))));
        thread::sleep(Duration::from_millis(40));
        fs::remove_file(stall).unwrap();
        let reply = joined.join().unwrap();
        assert_eq!(reply["result"]["partial"], false, "{reply}");
        assert!(
            reply["result"]["age_ms"].as_u64().unwrap() >= 200,
            "{reply}"
        );
    });
}

#[test]
fn a_pane_inside_git_metadata_has_no_checkout() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&root.join(".git/objects"));
    let answer = listed(&fixture, &pane);
    assert_eq!(answer["reason"], "no_checkout", "{answer}");
}

#[test]
fn a_worktree_inside_its_bare_repository_has_a_checkout() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let source = fixture.home.join("source");
    repo(&source, "main");
    let bare = fixture.home.join("project.git");
    git(&source, &["clone", "--bare", ".", bare.to_str().unwrap()]);
    let worktree = bare.join("linked");
    git(
        &bare,
        &["worktree", "add", worktree.to_str().unwrap(), "main"],
    );
    fs::write(worktree.join("base.txt"), "working edit\n").unwrap();
    let folder = worktree.join("nested");
    fs::create_dir(&folder).unwrap();
    let pane = fixture.pane_at(&folder);
    let answer = listed(&fixture, &pane);
    assert_eq!(file(&answer, "base.txt")["kind"], "edited", "{answer}");
    let admin = fixture.pane_at(&bare.join("worktrees/linked"));
    assert_eq!(listed(&fixture, &admin)["reason"], "no_checkout");
}

#[test]
fn a_checkout_can_live_inside_its_separate_git_directory() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let git_dir = fixture.home.join("storage");
    let root = git_dir.join("checkout");
    fs::create_dir_all(&root).unwrap();
    git(
        &root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            git_dir.to_str().unwrap(),
        ],
    );
    git(&root, &["config", "--local", "user.name", "Test"]);
    git(
        &root,
        &["config", "--local", "user.email", "test@example.invalid"],
    );
    fs::write(root.join("base.txt"), "original\n").unwrap();
    commit(&root);
    assert_eq!(
        git(&root, &["rev-parse", "--is-inside-work-tree"]).trim(),
        "true"
    );
    fs::write(root.join("base.txt"), "separate worktree edit\n").unwrap();

    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let reply = open(&fixture, &pane, &file(&report, "base.txt")["id"]);
    assert!(reply["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+separate worktree edit\n"));
    let admin = fixture.pane_at(&git_dir.join("objects"));
    assert_eq!(listed(&fixture, &admin)["reason"], "no_checkout");
}

#[test]
fn a_missing_git_alternate_does_not_hide_checkout_changes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join(".git/objects/info/alternates"), "absent-store\n").unwrap();
    fs::write(root.join("base.txt"), "edited\n").unwrap();
    let pane = fixture.pane_at(&root);
    let answer = listed(&fixture, &pane);
    assert_eq!(answer["total"], 1, "{answer}");
}

#[test]
fn change_review_caps_keep_true_totals_and_end_the_patch_on_a_line() {
    const PATCH_LIMIT: usize = 1_048_576;
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join("001.txt"), "original\n").unwrap();
    commit(&root);
    for n in 2..601 {
        fs::write(root.join(format!("{n:03}.txt")), "new\n").unwrap();
    }
    let flood = "repeated line from the working file\n".repeat(90_000);
    fs::write(root.join("001.txt"), &flood).unwrap();
    git(&root, &["config", "diff.external", "false"]);
    let expected = git_command(&root)
        .args([
            "--no-pager",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--full-index",
            "HEAD",
            "--",
            "001.txt",
        ])
        .output()
        .unwrap();
    assert!(expected.status.success());
    assert!(expected.stdout.len() > 3 * 1024 * 1024);
    let list = listed(&stand_in.fixture, &pane);
    assert_eq!(list["total"], 600);
    assert_eq!(list["files"].as_array().unwrap().len(), 500);
    let id = &file(&list, "001.txt")["id"];
    let server = stand_in.fixture.server.as_ref().unwrap();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let reply = open_ws(&mut ws, &pane, id);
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
    let root = root.canonicalize().unwrap();
    let git_dir = root.join(".git").canonicalize().unwrap();
    let mut git_calls = 0;
    for line in calls.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let args = fields[3];
        if !args.contains("--no-pager") {
            continue;
        }
        git_calls += 1;
        assert!(!args.contains("safe.directory"), "{line}");
        assert!(
            args.contains(&format!("--git-dir={} ", git_dir.display())),
            "{line}"
        );
        assert!(
            args.contains(&format!("--work-tree={} ", root.display())),
            "{line}"
        );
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
    assert!(
        calls.lines().any(|line| line.contains("rev-parse")
            && line.contains("--git-common-dir --git-path objects")),
        "{calls}"
    );
    fs::write(root.join(".git/fail"), "").unwrap();
    fs::write(root.join("base.txt"), "changed again and longer\n").unwrap();
    list_when(&stand_in.fixture, &pane, |report| {
        report["reason"] == "git_failed"
    });
}

#[test]
fn change_review_retry_uses_the_completed_scan_before_refreshing() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join(".git/delay"), ".3").unwrap();
    assert_eq!(changes(&stand_in.fixture, &pane)["partial"], true);
    let finished = (0..2)
        .find_map(|_| {
            thread::sleep(Duration::from_millis(500));
            let result = changes(&stand_in.fixture, &pane);
            (result["partial"] == false).then_some(result)
        })
        .expect("polling missed a completed scan");
    assert_eq!(finished["total"], 1, "{finished}");

    fs::write(root.join(".git/stall"), "").unwrap();
    thread::sleep(Duration::from_millis(500));
    let held = changes(&stand_in.fixture, &pane);
    assert_eq!(held["partial"], false, "{held}");
    assert_eq!(held["total"], 1, "{held}");
    assert!(held["age_ms"].as_u64().unwrap() > 0);
}

#[test]
fn change_review_renewed_waiter_gets_a_scan_longer_than_the_reply_budget() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join(".git/delay"), "2.5").unwrap();
    let started = Instant::now();
    for _ in 0..10 {
        let result = changes(&stand_in.fixture, &pane);
        assert!(result.get("reason").is_none(), "{result}");
        if result["partial"] == false {
            assert!(started.elapsed() >= Duration::from_secs(2));
            assert_eq!(result["total"], 1);
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }
    panic!("a healthy Git scan never finished");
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

    let module = root.join("module");
    fs::write(module.join("base.txt"), "submodule worktree edit\n").unwrap();
    let subpane = fixture.pane_at(&module);
    let sublist = listed(&fixture, &subpane);
    assert_eq!(sublist["total"], 1, "{sublist}");
    let opened = open(&fixture, &subpane, &file(&sublist, "base.txt")["id"]);
    assert!(opened["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+submodule worktree edit\n"));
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
    list_when(&fixture, &pane, |report| {
        report["checkout"]["default_branch"] == "origin-default"
    });
    git(&root, &["branch", "-D", "origin-default"]);
    list_when(&fixture, &pane, |report| {
        report["checkout"]["default_branch"] == "main"
    });
    git(&root, &["branch", "-D", "main"]);
    list_when(&fixture, &pane, |report| {
        report["checkout"]["default_branch"] == "master"
    });
    git(&root, &["branch", "-D", "master"]);
    fs::write(root.join("uncommitted.txt"), "working\n").unwrap();
    let no_default = list_when(&fixture, &pane, |report| {
        report["checkout"].is_object()
            && report["checkout"]["default_branch"].is_null()
            && report["total"] == 1
    });
    assert!(no_default["checkout"]["default_branch"].is_null());
    assert_eq!(no_default["total"], 1);
    assert_eq!(no_default["files"][0]["path"], "uncommitted.txt");
    git(&root, &["branch", "main", "preferred"]);
    git(&root, &["checkout", "--detach", "-q", "topic"]);
    let detached = list_when(&fixture, &pane, |report| {
        report["checkout"]["default_branch"] == "main" && report["checkout"]["branch"].is_null()
    });
    assert!(detached["checkout"]["branch"].is_null());
    assert_eq!(detached["checkout"]["default_branch"], "main");
    assert_eq!(detached["total"], 2);
    git(&root, &["switch", "-q", "main"]);
    let on_default = list_when(&fixture, &pane, |report| {
        report["checkout"]["on_default"] == true
    });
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
    until(|| (open(&fixture, &pane, id)["error"]["code"] == "change_gone").then_some(()));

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
    assert_eq!(protected_list["reason"], "no_checkout", "{protected_list}");
    assert!(protected_list["checkout"].is_null());
    assert_eq!(protected_list["hidden"], 0);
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
    let open_after = raw_reply(&mut ws, "pane.file.open", named_params);
    let checkout = &list["checkout"];
    // A known checkout in a disk file preview includes the file's path relative
    // to that checkout. Remove the exact header to compare every other wire byte.
    let added = format!(
        r#","checkout":{{"id":{},"name":{},"branch":{},"path":"base.txt"}}"#,
        checkout["id"], checkout["name"], checkout["branch"]
    );
    assert!(open_after.contains(&added), "{open_after}");
    assert_eq!(open_after.replacen(&added, "", 1), open_before);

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
    assert_eq!(refused["reason"], "no_checkout", "{refused}");
    assert!(refused["checkout"].is_null());
    assert_eq!(refused["hidden"], 0);
    assert_eq!(refused["total"], 0);
    assert!(!refused.to_string().contains("base.txt"));

    let root = serde_json::to_string(&outside.0).unwrap();
    fixture.reload(&format!("extra_roots = [{root}]"));
    let listed = listed(&fixture, &pane);
    let id = &file(&listed, "base.txt")["id"];
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");
    fixture.reload("extra_roots = []");
    // A checkout the pane may not use answers as an id never given.
    assert_eq!(open(&fixture, &pane, id)["error"]["code"], "change_unknown");
}

#[test]
fn change_review_ignores_repository_hooks_and_diff_programs() {
    let _lock = test_lock();
    // The ordinary pane checkout indicator can also run Git. Neutralize its
    // inherited config while the change lane exercises its own settings.
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
            ("GIT_CONFIG_VALUE_0", "false"),
        ],
    );
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join(".gitattributes"), "*.txt diff=probe\n").unwrap();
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

#[test]
fn change_review_matches_git_for_worktree_states_and_tracked_patches() {
    use std::collections::BTreeMap;

    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(base.join("home")).unwrap();
    fs::write(base.join("home/ignores"), "*.localbuild\n").unwrap();
    fs::write(
        base.join("home/.gitconfig"),
        "[core]\n\texcludesFile = ~/ignores\n",
    )
    .unwrap();
    let fixture = NamedFileServer::start_with(base, "", &[]);
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("vanishes.txt"), "index content\n").unwrap();
    fs::write(root.join(".env"), "unchanged\n").unwrap();
    fs::write(root.join(".gitattributes"), "*.bat text eol=crlf\n").unwrap();
    fs::write(root.join("script.bat"), "same\nold\n").unwrap();
    fs::write(root.join("literal[1].txt"), "old literal\n").unwrap();
    fs::write(root.join("raw.txt"), "old raw\n").unwrap();
    let rename: String = (0..100)
        .map(|n| format!("stable line number {n:02}\n"))
        .collect();
    fs::write(root.join("rename-before.txt"), &rename).unwrap();
    fs::write(root.join("removed-name.txt"), "an unrelated original\n").unwrap();
    commit(&root);
    git(&root, &["switch", "-qc", "topic"]);
    fs::write(root.join("base.txt"), "branch content\n").unwrap();
    commit(&root);
    fs::write(root.join("base.txt"), "original\n").unwrap();
    git(&root, &["rm", "--cached", "vanishes.txt"]);
    fs::write(root.join(".gitignore"), "vanishes.txt\n").unwrap();
    fs::write(root.join("vanishes.txt"), "ignored working copy\n").unwrap();
    fs::write(root.join(".env"), "unchanged\n").unwrap();
    fs::write(root.join("script.bat"), "same\r\nnew\r\n").unwrap();
    fs::write(root.join("literal[1].txt"), "new literal\n").unwrap();
    // The replacement-decoded text can exceed the cap even though the Git bytes fit.
    let mut invalid = vec![0xff; 360_000];
    invalid.push(b'\n');
    fs::write(root.join("raw.txt"), invalid).unwrap();
    git(&root, &["mv", "rename-before.txt", "rename-after.txt"]);
    fs::write(
        root.join("rename-after.txt"),
        rename.replace("number 50", "edited 50"),
    )
    .unwrap();
    git(&root, &["mv", "removed-name.txt", "rewritten.txt"]);
    fs::write(root.join("rewritten.txt"), "completely new bytes\n").unwrap();
    fs::write(root.join("artifact.localbuild"), "global ignore\n").unwrap();
    fs::File::create(root.join("large.bin"))
        .unwrap()
        .set_len(129 * 1024 * 1024)
        .unwrap();
    fs::write(root.join("new.txt"), "line one\nline two\n").unwrap();
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    assert_eq!(report["hidden"], 0, "{report}");
    assert!(!report.to_string().contains("artifact.localbuild"));
    let listed_paths: BTreeMap<_, _> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["untracked"] != true)
        .map(|row| (row["path"].as_str().unwrap(), row))
        .collect();
    let statuses = git(
        &root,
        &[
            "diff",
            "--name-status",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "-z",
            "main",
            "--",
        ],
    );
    let mut records = statuses.split_terminator('\0');
    let mut seen = 0;
    while let Some(status) = records.next() {
        let first = records.next().unwrap();
        let (kind, from, path) = match &status[..1] {
            "R" => ("renamed", Some(first), records.next().unwrap()),
            "A" => ("new", None, first),
            "D" => ("deleted", None, first),
            "M" => ("edited", None, first),
            _ => panic!("unexpected git status {status}"),
        };
        let row = listed_paths
            .get(path)
            .unwrap_or_else(|| panic!("missing {path}: {report}"));
        assert_eq!(row["kind"], kind, "{path}");
        assert_eq!(row["from"].as_str(), from, "{path}");
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "-U3",
            "main",
            "--",
        ];
        args.extend(from);
        args.push(path);
        let reply = open_ws(&mut ws, &pane, &row["id"]);
        let result = &reply["result"];
        let patch = result["patch"].as_str().unwrap();
        if patch.lines().any(|line| {
            line.strip_prefix("index ")
                .and_then(|ids| ids.split("..").next())
                .is_some_and(|old| matches!(old.len(), 40 | 64))
        }) {
            args.insert(1, "--full-index");
        }
        let expected = git_command(&root).args(&args).output().unwrap();
        assert!(expected.status.success());
        assert_eq!(result["bytes"], expected.stdout.len(), "{path}");
        assert_eq!(result["truncated"], false, "{path}");
        assert!(
            patch == String::from_utf8_lossy(&expected.stdout),
            "patch mismatch for {path}"
        );
        let mut numstat = vec![
            "diff",
            "--numstat",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "main",
            "--",
        ];
        numstat.extend(from);
        numstat.push(path);
        let stats = git(&root, &numstat);
        let mut fields = stats.splitn(3, '\t');
        assert_eq!(
            row["added"],
            fields.next().unwrap().parse::<u64>().unwrap(),
            "{path}"
        );
        assert_eq!(
            row["removed"],
            fields.next().unwrap().parse::<u64>().unwrap(),
            "{path}"
        );
        seen += 1;
    }
    assert_eq!(listed_paths.len(), seen);
    let expected_untracked = git_command(&root)
        .env("HOME", &fixture.home)
        .env("GIT_CONFIG_GLOBAL", fixture.home.join(".gitconfig"))
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()
        .unwrap();
    assert!(expected_untracked.status.success());
    let expected_untracked = String::from_utf8(expected_untracked.stdout).unwrap();
    let expected_untracked: Vec<_> = expected_untracked.split_terminator('\0').collect();
    let listed_untracked: Vec<_> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["untracked"] == true)
        .map(|row| row["path"].as_str().unwrap())
        .collect();
    assert_eq!(listed_untracked, expected_untracked);
    assert_eq!(report["total"], seen + expected_untracked.len());
    assert_eq!(file(&report, "large.bin")["binary"], true);
    assert!(file(&report, "large.bin").get("added").is_none());
    assert_eq!(file(&report, "new.txt")["added"], 2);
}

#[test]
fn change_review_a_save_during_a_scan_does_not_fail_the_checkout() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    fs::write(root.join(".git/delay"), ".45").unwrap();
    assert_eq!(changes(&stand_in.fixture, &pane)["partial"], true);
    fs::write(root.join("base.txt"), "second save\nwith two lines\n").unwrap();
    let result = until(|| {
        let result = changes(&stand_in.fixture, &pane);
        assert!(result.get("reason").is_none(), "{result}");
        result["files"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["path"] == "base.txt" && row["added"] == 2)
            })
            .then_some(result)
    });
    assert_eq!(result["total"], 1);
}

#[test]
fn change_review_refuses_git_pointers_into_disallowed_places_before_running_git() {
    use std::os::unix::fs::symlink;

    let _lock = test_lock();
    let stand_in = StandIn::start();
    let home = &stand_in.fixture.home;
    let refused = home.join(".password-store");
    repo(&refused, "main");
    let refused_git = refused.join(".git");
    for (kind, link) in [("gitfile", false), ("symlink", true)] {
        let root = home.join(kind).join("checkout");
        fs::create_dir_all(&root).unwrap();
        if link {
            symlink(&refused_git, root.join(".git")).unwrap();
        } else {
            fs::write(
                root.join(".git"),
                format!("gitdir: {}\n", refused_git.display()),
            )
            .unwrap();
        }
        let pane = stand_in.fixture.pane_at(&root);
        let report = listed(&stand_in.fixture, &pane);
        assert_eq!(report["reason"], "no_checkout", "{kind}");
        assert!(report["checkout"].is_null(), "{kind}");
        assert_eq!(report["files"], json!([]), "{kind}");
        assert_eq!(report["total"], 0, "{kind}");
        assert_eq!(report["hidden"], 0, "{kind}");
        let response = open(&stand_in.fixture, &pane, &json!("g_AAAAAAAAAAAAAAAAAAAAAA"));
        assert!(response["error"].is_object(), "{kind}");
    }
    assert!(!stand_in.calls().contains("--no-optional-locks"));
}

#[test]
fn change_review_refuses_disallowed_common_and_alternate_object_stores() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let home = &stand_in.fixture.home;
    let refused = home.join(".password-store");
    repo(&refused, "main");
    let refused_git = refused.join(".git");

    let common = home.join("common").join("checkout");
    repo(&common, "main");
    fs::write(
        common.join(".git/commondir"),
        format!("{}\n", refused_git.display()),
    )
    .unwrap();

    let alternate = home.join("alternate").join("checkout");
    repo(&alternate, "main");
    let shared_objects = home.join("shared/objects");
    fs::create_dir_all(shared_objects.join("info")).unwrap();
    fs::write(
        alternate.join(".git/objects/info/alternates"),
        "../../../../shared/objects\n",
    )
    .unwrap();
    fs::write(
        shared_objects.join("info/alternates"),
        "../../.password-store/.git/objects\n",
    )
    .unwrap();

    for root in [common, alternate] {
        let pane = stand_in.fixture.pane_at(&root);
        let report = listed(&stand_in.fixture, &pane);
        assert_eq!(report["reason"], "no_checkout");
        assert!(report["checkout"].is_null());
        assert_eq!(report["files"], json!([]));
        assert_eq!(report["total"], 0);
        assert_eq!(report["hidden"], 0);
    }
    assert!(!stand_in.calls().contains("--no-optional-locks"));
}

#[test]
fn change_review_refuses_a_kept_patch_after_its_repository_is_redirected() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let refused = fixture.home.join(".password-store");
    repo(&root, "main");
    repo(&refused, "main");
    fs::write(root.join("base.txt"), "allowed local edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");

    fs::rename(root.join(".git"), fixture.home.join("original-git")).unwrap();
    fs::write(
        root.join(".git"),
        format!("gitdir: {}\n", refused.join(".git").display()),
    )
    .unwrap();
    let reply = open(&fixture, &pane, id);
    assert_eq!(reply["error"]["code"], "change_unknown", "{reply}");
}

#[test]
fn change_review_keeps_the_pinned_id_in_a_list_that_exceeds_the_id_table() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "pinned edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let original = listed(&fixture, &pane);
    let pinned = &file(&original, "base.txt")["id"];
    let mut newest = original.clone();
    for generation in 0..9 {
        if generation > 0 {
            fs::remove_dir_all(root.join(format!("files-{}", generation - 1))).unwrap();
        }
        let dir = format!("files-{generation}");
        fs::create_dir(root.join(&dir)).unwrap();
        for number in 0..499 {
            fs::write(
                root.join(&dir).join(format!("{number:03}.txt")),
                "other edit\n",
            )
            .unwrap();
        }
        let prefix = format!("{dir}/");
        newest = list_when(&fixture, &pane, |report| {
            report["total"] == 500
                && report["files"].as_array().is_some_and(|rows| {
                    rows.len() == 500
                        && rows.iter().all(|row| {
                            row["path"]
                                .as_str()
                                .is_some_and(|path| path == "base.txt" || path.starts_with(&prefix))
                        })
                })
        });
    }
    let freshest = &file(&newest, "base.txt")["id"];
    assert_eq!(freshest, pinned);
    let opened = open(&fixture, &pane, freshest);
    assert_eq!(opened["result"]["type"], "pane_change", "{opened}");
    assert!(opened["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+pinned edit\n"));
}

#[test]
fn change_review_hides_a_rename_from_a_secret_shaped_name() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join(".env"), "rename fixture\n").unwrap();
    commit(&root);
    git(&root, &["mv", ".env", "ordinary.txt"]);
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    assert_eq!(report["hidden"], 1);
    assert_eq!(report["total"], 0);
    assert_eq!(report["files"], json!([]));
}

#[test]
fn change_review_old_id_is_gone_after_committing_on_the_default_branch() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "working edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    let id = &file(&list, "base.txt")["id"];

    commit(&root);
    assert!(git(&root, &["diff", "HEAD", "--", "base.txt"]).is_empty());
    list_when(&fixture, &pane, |report| report["total"] == 0);
    let opened = open(&fixture, &pane, id);
    assert_eq!(opened["error"]["code"], "change_gone", "{opened}");
}

#[test]
fn change_review_old_id_is_gone_after_the_merge_base_advances() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    git(&root, &["switch", "-qc", "topic"]);
    let original_base = git(&root, &["merge-base", "HEAD", "main"]);
    fs::write(root.join("base.txt"), "topic edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let list = listed(&fixture, &pane);
    assert_eq!(list["checkout"]["on_default"], false);
    let id = &file(&list, "base.txt")["id"];

    commit(&root);
    git(&root, &["branch", "-f", "main", "HEAD"]);
    git(&root, &["commit", "--allow-empty", "-qm", "continue topic"]);
    let base = git(&root, &["merge-base", "HEAD", "main"]);
    assert_ne!(base, original_base);
    assert_ne!(base, git(&root, &["rev-parse", "HEAD"]));
    assert!(git(&root, &["diff", base.trim(), "--", "base.txt"]).is_empty());
    list_when(&fixture, &pane, |report| report["total"] == 0);
    let opened = open(&fixture, &pane, id);
    assert_eq!(opened["error"]["code"], "change_gone", "{opened}");
}

#[test]
fn change_review_large_untracked_text_leaves_a_complete_list_without_line_counts() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    fs::write(root.join("base.txt"), "working edit\n").unwrap();
    fs::write(
        root.join("build-output.txt"),
        "untracked build output\n".repeat(390_000),
    )
    .unwrap();
    let pane = fixture.pane_at(&root);
    let report = until(|| {
        let report = changes(&fixture, &pane);
        (report["total"] == 2).then_some(report)
    });
    assert_eq!(report["partial"], false, "{report}");
    assert_eq!(file(&report, "base.txt")["added"], 1);
    let build = file(&report, "build-output.txt");
    assert_eq!(build["untracked"], true);
    assert!(build.get("added").is_none());
    assert!(build.get("removed").is_none());
}

#[test]
fn change_review_refuses_layout_when_git_resolves_a_different_common_directory() {
    use std::os::unix::fs::symlink;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let refused = fixture.home.join(".password-store");
    repo(&root, "main");
    repo(&refused, "main");
    fs::write(root.join("base.txt"), "allowed edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    let id = &file(&report, "base.txt")["id"];
    assert_eq!(open(&fixture, &pane, id)["result"]["type"], "pane_change");

    fs::create_dir_all(fixture.home.join("storage/objects")).unwrap();
    symlink(refused.join(".git"), fixture.home.join("storage ")).unwrap();
    fs::write(root.join(".git/commondir"), "../../storage \n").unwrap();
    let report = listed(&fixture, &pane);
    assert_eq!(report["reason"], "no_checkout");
    assert!(report["checkout"].is_null());
    assert_eq!(report["files"], json!([]));
    assert!(open(&fixture, &pane, id)["error"].is_object());
}

#[test]
fn change_review_incomplete_git_directory_does_not_select_the_outer_checkout() {
    use std::os::unix::fs::symlink;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let outer = fixture.home.join("outer");
    let inner = outer.join("inner");
    let refused = fixture.home.join(".password-store");
    repo(&refused, "main");
    repo(&inner, "main");
    fs::write(inner.join("base.txt"), "inner edit\n").unwrap();
    let pane = fixture.pane_at(&inner);
    let report = listed(&fixture, &pane);
    let id = &file(&report, "base.txt")["id"];

    symlink(refused.join(".git"), outer.join(".git")).unwrap();
    fs::rename(inner.join(".git"), fixture.home.join("old-inner-git")).unwrap();
    fs::create_dir_all(inner.join(".git/objects")).unwrap();
    let report = listed(&fixture, &pane);
    assert_eq!(report["reason"], "no_checkout");
    assert!(report["checkout"].is_null());
    assert_eq!(report["files"], json!([]));
    assert!(open(&fixture, &pane, id)["error"].is_object());
}

#[test]
fn change_review_pins_the_worktree_despite_repository_config_and_includes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let refused = fixture.home.join(".password-store");
    fs::create_dir_all(&refused).unwrap();
    fs::write(refused.join("base.txt"), "other file contents\n").unwrap();
    fs::write(refused.join("outside.txt"), "outside fixture\n").unwrap();
    for (directory, through_include) in [("direct", false), ("included", true)] {
        let root = fixture.home.join(directory);
        repo(&root, "main");
        fs::write(root.join("base.txt"), "judged worktree edit\n").unwrap();
        if through_include {
            git(
                &root,
                &[
                    "config",
                    "--file",
                    ".git/worktree-override",
                    "core.worktree",
                    refused.to_str().unwrap(),
                ],
            );
            git(&root, &["config", "include.path", "worktree-override"]);
        } else {
            git(
                &root,
                &["config", "core.worktree", refused.to_str().unwrap()],
            );
        }
        let pane = fixture.pane_at(&root);
        let report = listed(&fixture, &pane);
        assert_eq!(report["total"], 1, "{directory}");
        assert_eq!(report["files"].as_array().unwrap().len(), 1);
        let row = file(&report, "base.txt");
        let reply = open(&fixture, &pane, &row["id"]);
        let patch = reply["result"]["patch"].as_str().unwrap();
        assert!(patch.contains("+judged worktree edit\n"));
        assert!(!patch.contains("other file contents"));
    }
}

#[test]
fn change_review_lists_and_opens_a_separate_git_directory() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let git_dir = fixture.home.join("storage");
    fs::create_dir_all(&root).unwrap();
    git(
        &root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            git_dir.to_str().unwrap(),
        ],
    );
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.invalid"]);
    fs::write(root.join("base.txt"), "original\n").unwrap();
    commit(&root);
    fs::write(root.join("base.txt"), "separate worktree edit\n").unwrap();
    let pane = fixture.pane_at(&root);
    let report = listed(&fixture, &pane);
    assert_eq!(report["checkout"]["branch"], "main");
    assert_eq!(report["total"], 1);
    let reply = open(&fixture, &pane, &file(&report, "base.txt")["id"]);
    assert!(reply["result"]["patch"]
        .as_str()
        .unwrap()
        .contains("+separate worktree edit\n"));
}
