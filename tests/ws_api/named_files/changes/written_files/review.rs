use super::super::checkouts::{checkouts, complete, entry, settled_calls};
use super::*;

fn open_relative(fixture: &NamedFileServer, pane: &str, path: &str) -> Value {
    super::super::named_commits::print(fixture, pane, path);
    let read = fixture.request(
        READ,
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true}),
    );
    let marks = rows(&read["result"]["read"]);
    assert_eq!(marks.len(), 1, "{read}");
    assert_eq!(marks[0]["parts"][0]["text"], path, "{read}");
    fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":marks[0]["id"]}),
    )
}

fn fixture() -> NamedFileServer {
    NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT])
}

fn outside_names(result: &Value) -> Vec<&str> {
    let mut names: Vec<_> = rows(&result["outside"])
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

fn draft(fixture: &NamedFileServer, name: &str) -> PathBuf {
    let path = fixture.home.join(name);
    fs::write(&path, "fixture").unwrap();
    path
}

#[test]
fn written_files_reader_panic_settles_and_the_worker_reads_again() {
    let _lock = test_lock();
    let fixture = fixture();
    let first = fixture.pane();
    let second = fixture.pane();
    let file = draft(&fixture, "draft.txt");
    let gate = hold(&fixture);
    for (pane, id) in [(&first, "first"), (&second, "second")] {
        let transcript = record(&fixture, id);
        write_record(&transcript, &claude_write(&file, id, 1));
        fs::write(transcript.with_extension("panic-after-open"), b"").unwrap();
        report_session(&fixture, pane, "claude", id, Some(&transcript), 1);
        assert_eq!(state(&ask(&fixture, pane, NAMED)), "reading");
    }
    expect_record_open(&fixture, 1);
    fs::remove_file(gate).unwrap();
    for pane in [&first, &second] {
        eventually(|| {
            let result = ask(&fixture, pane, NAMED);
            (state(&result) != "reading").then_some(())
        });
    }
    let panics = audit(&fixture);
    let workers: Vec<_> = panics
        .lines()
        .filter_map(|line| line.strip_prefix("injected panic "))
        .collect();
    assert_eq!(workers.len(), 2);
    let third = fixture.pane();
    for (pane, id, seq) in [(&third, "third", 1), (&first, "replacement", 2)] {
        let transcript = record(&fixture, id);
        write_record(&transcript, &claude_write(&file, id, 2));
        report_session(&fixture, pane, "claude", id, Some(&transcript), seq);
        assert_eq!(outside_names(&ready(&fixture, pane, WORK)), ["draft.txt"]);
        let log = audit(&fixture);
        let worker = log
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("reader "))
            .unwrap();
        assert!(workers.contains(&worker));
    }
}

#[test]
fn written_files_unreadable_child_keeps_parent_mark_and_cursor() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let parent = record(&fixture, "parent");
    let child = fixture.home.join("parent/subagents/agent-child.jsonl");
    let file = draft(&fixture, "parent.txt");
    write_record(&parent, &claude_write(&file, "write", 1));
    write_record(&child, "");
    fs::set_permissions(&child, fs::Permissions::from_mode(0o000)).unwrap();
    report_session(&fixture, &pane, "claude", "parent", Some(&parent), 1);
    assert_eq!(outside_names(&ready(&fixture, &pane, WORK)), ["parent.txt"]);
    let count = job_bytes(&fixture).len();
    let bytes = eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        assert_eq!(outside_names(&result), ["parent.txt"]);
        job_bytes(&fixture).get(count).copied()
    });
    assert_eq!(bytes, 64, "only the parent checkpoint is read");
}

#[test]
fn written_files_unchanged_config_reload_keeps_marks_and_git_results() {
    let _lock = test_lock();
    let probe = stand_in(&[AUDIT, ("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &probe.fixture;
    let root = fixture.home.join("checkout");
    let file = edited(&root);
    let pane = fixture.pane();
    let work_pane = fixture.pane();
    let reporter = work::agent(fixture, &work_pane);
    work::started(&reporter, &work_pane, &root);
    reporter.stop();
    name_file(fixture, &pane, &file);
    let transcript = record(fixture, "session");
    write_record(&transcript, &claude_write(&file, "write", 1));
    report_session(fixture, &pane, "claude", "session", Some(&transcript), 1);

    let marked_base = |result: &Value| {
        rows(result)
            .iter()
            .any(|row| row["name"] == "base.txt" && row["written"] == true)
    };
    assert!(marked_base(&ready(fixture, &pane, NAMED)));
    let work = || complete(fixture, WORK, json!({"pane_id":work_pane}));
    let before = work();
    let entry = &before["result"]["sections"][0]["files"][0];
    assert_eq!(entry["path"], "base.txt", "{before}");
    assert!(settled_calls(&probe, 0)
        .iter()
        .any(|call| call.contains(" status ")));

    // A fresh record job can't republish the marks while we check the reload.
    let gate = hold(fixture);
    let offset = lane_calls(&probe).len();
    fixture.reload("");
    let after = ask(fixture, &pane, NAMED);
    fs::remove_file(gate).unwrap();
    let work_after = work();
    let calls = settled_calls(&probe, offset);
    assert!(
        calls.is_empty(),
        "the reload dropped the work cache: {calls:?}"
    );
    assert_eq!(
        work_after["result"]["sections"][0]["files"][0], *entry,
        "{work_after}"
    );
    assert!(
        marked_base(&after),
        "the reload dropped a settled mark: {after}"
    );
}

#[test]
fn written_files_equivalent_record_hints_keep_marks_and_cursor() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let transcript = fixture.home.join(".claude/projects/checkout/same.jsonl");
    let file = draft(&fixture, "draft.txt");
    write_record(&transcript, &claude_write(&file, "write", 1));
    name_file(&fixture, &pane, &file);
    report_session(&fixture, &pane, "claude", "same", None, 1);
    let is_marked = |result: &Value| {
        rows(result)
            .iter()
            .any(|row| row["name"] == "draft.txt" && row["written"] == true)
    };
    assert!(is_marked(&ready(&fixture, &pane, NAMED)));
    for (hint, seq) in [(Some(transcript.as_path()), 2), (None, 3)] {
        let before = job_bytes(&fixture).len();
        report_session(&fixture, &pane, "claude", "same", hint, seq);
        let bytes = eventually(|| {
            let result = ask(&fixture, &pane, NAMED);
            assert_ne!(state(&result), "none");
            assert!(is_marked(&result), "the mark must survive the report");
            job_bytes(&fixture).get(before).copied()
        });
        assert_eq!(bytes, 64, "the equivalent hint must preserve the cursor");
    }
    let next = record(&fixture, "relocated");
    write_record(&next, "");
    let gate = next.with_extension("hold");
    fs::write(&gate, b"").unwrap();
    report_session(&fixture, &pane, "claude", "same", Some(&next), 4);
    eventually(|| {
        let reply = ask(&fixture, &pane, NAMED);
        audit(&fixture)
            .lines()
            .any(|line| line == "gated record")
            .then_some(reply)
    });
    let during = ask(&fixture, &pane, NAMED);
    assert_eq!(
        state(&during),
        "reading",
        "a different resolved record is a first read"
    );
    assert!(!is_marked(&during));
    fs::remove_file(gate).unwrap();
    assert!(!is_marked(&ready(&fixture, &pane, NAMED)));
}

#[test]
fn written_files_unresolved_hint_stops_following_the_old_record() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let transcript = record(&fixture, "explicit");
    let first = draft(&fixture, "first.txt");
    let late = draft(&fixture, "late.txt");
    write_record(&transcript, &claude_write(&first, "first", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let initial = ready(&fixture, &pane, WORK);
    assert_eq!(outside_names(&initial), ["first.txt"]);
    let id = &initial["outside"]["files"][0]["id"];
    let open = || {
        reply(
            &fixture,
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id}),
        )
    };
    assert_eq!(open()["result"]["text"]["content"], "fixture");
    let completed = job_bytes(&fixture).len();

    let missing = record(&fixture, "missing");
    report_session(&fixture, &pane, "claude", "session", Some(&missing), 2);
    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap()
        .write_all(claude_write(&late, "late", 2).as_bytes())
        .unwrap();
    let settled = eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        let names = outside_names(&result);
        (job_bytes(&fixture).len() > completed
            && (state(&result) == "none" || names.contains(&"late.txt")))
        .then_some(result)
    });
    assert!(
        outside_names(&settled).is_empty(),
        "an unresolved hint must leave no outside rows, got {:?}",
        outside_names(&settled)
    );
    assert_eq!(state(&settled), "none");
    assert_eq!(open()["error"]["code"], "file_unknown");
}

#[test]
fn written_files_superseded_first_read_cannot_publish() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let first = record(&fixture, "first");
    let next = record(&fixture, "next");
    let old = draft(&fixture, "old.txt");
    let new = draft(&fixture, "new.txt");
    write_record(&first, &claude_write(&old, "old", 1));
    write_record(&next, &claude_write(&new, "new", 2));
    let gate = first.with_extension("hold");
    fs::write(&gate, b"").unwrap();
    report_session(&fixture, &pane, "claude", "session", Some(&first), 1);
    assert_eq!(state(&ask(&fixture, &pane, WORK)), "reading");
    expect_record_open(&fixture, 0);

    report_session(&fixture, &pane, "claude", "session", Some(&next), 2);
    assert_eq!(state(&ask(&fixture, &pane, WORK)), "reading");
    fs::remove_file(gate).unwrap();
    let replacement = eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        assert!(
            !outside_names(&result).contains(&"old.txt"),
            "the superseded read must never publish old.txt"
        );
        (state(&result) == "ready").then_some(result)
    });
    assert_eq!(outside_names(&replacement), ["new.txt"]);
    let id = &replacement["outside"]["files"][0]["id"];

    let last = record(&fixture, "last");
    let final_file = draft(&fixture, "final.txt");
    write_record(&last, &claude_write(&final_file, "final", 3));
    let gate = last.with_extension("hold");
    fs::write(&gate, b"").unwrap();
    report_session(&fixture, &pane, "claude", "session", Some(&last), 3);
    eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        (state(&result) == "reading").then(|| {
            assert!(outside_names(&result).is_empty());
            assert_eq!(
                reply(
                    &fixture,
                    "pane.file.open",
                    json!({"pane_id":pane,"file_id":id})
                )["error"]["code"],
                "file_unknown"
            );
        })
    });
    fs::remove_file(gate).unwrap();
    assert_eq!(outside_names(&ready(&fixture, &pane, WORK)), ["final.txt"]);
}

fn three_children(fixture: &NamedFileServer) -> (String, Vec<String>) {
    let parent = fixture.pane();
    let by = work::agent(fixture, &parent);
    let children = (0..3)
        .map(|idx| {
            let child = work::started(&by, &parent, &fixture.home);
            let name = format!("child-{idx}");
            let transcript = record(fixture, &name);
            let file = draft(fixture, &format!("{name}.txt"));
            write_record(&transcript, &claude_write(&file, &name, 1));
            report_session(fixture, &child, "claude", &name, Some(&transcript), 1);
            child
        })
        .collect();
    by.stop();
    (parent, children)
}

#[test]
fn written_files_new_family_session_reports_reading_during_cooldown() {
    let _lock = test_lock();
    let fixture = fixture();
    let (parent, children) = three_children(&fixture);
    ready(&fixture, &parent, NAMED);
    let transcript = record(&fixture, "replacement");
    write_record(&transcript, "");
    let gate = transcript.with_extension("hold");
    fs::write(&gate, b"").unwrap();
    report_session(
        &fixture,
        &children[2],
        "claude",
        "replacement",
        Some(&transcript),
        2,
    );
    eventually(|| {
        let result = ask(&fixture, &parent, NAMED);
        assert_eq!(state(&result), "reading");
        audit(&fixture)
            .lines()
            .any(|line| line == "gated record")
            .then_some(())
    });
    fs::remove_file(gate).unwrap();
    ready(&fixture, &parent, NAMED);
}

#[test]
fn written_files_agent_count_excludes_stale_and_withheld_rows() {
    let _lock = test_lock();
    let fixture = fixture();
    let root = fixture.home.join("checkout");
    let stale = edited(&root);
    let withheld = root.join("ordinary/peer.txt");
    let secret = root.join(".env");
    fs::create_dir(root.join("ordinary")).unwrap();
    fs::create_dir(root.join("secrets")).unwrap();
    for file in [&withheld, &secret] {
        fs::write(file, "fixture").unwrap();
    }
    fs::write(root.join("secrets/peer.txt"), "fixture").unwrap();
    let pane = fixture.pane_at(&root);
    let transcript = record(&fixture, "session");
    write_record(
        &transcript,
        &[
            claude_write(&stale, "one", 1),
            claude_write(&withheld, "two", 2),
            claude_write(&secret, "secret", 3),
        ]
        .concat(),
    );
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let initial = ready(&fixture, &pane, WORK);
    let section = &sections(&initial)[0];
    assert_eq!(section["total"], 2);
    assert_eq!(section["agent"], 2);
    assert!(rows(section).iter().all(|row| row["written"] == true));
    fs::remove_file(&stale).unwrap();
    fs::remove_file(&withheld).unwrap();
    fs::remove_dir(root.join("ordinary")).unwrap();
    std::os::unix::fs::symlink(root.join("secrets"), root.join("ordinary")).unwrap();
    let after = ask(&fixture, &pane, WORK);
    let section = &sections(&after)[0];
    assert_eq!(section["total"], 0);
    assert_eq!(
        section["agent"], 0,
        "stale and withheld rows must leave the agent count"
    );
    assert!(rows(section).is_empty());
}

#[test]
fn written_files_reach_confirms_groups_and_opens_named_commit_files() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let root = fixture.home.join("checkout");
    let file = edited(&root);
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&file, "write", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        sections(&result)
            .iter()
            .any(|section| section["why"] == json!(["written"]))
            .then_some(())
    });
    let hash = git(&root, &["rev-parse", "HEAD"]);
    fixture.print(&pane, &format!("{}\nrows ready", hash.trim()));
    let id = eventually(|| {
        let result = reply(
            &fixture,
            READ,
            json!({
                "pane_id":pane,"source":"recent","lines":24,"named_files":true,"named_commits":true
            }),
        );
        result["result"]["read"]["commits"][0]["id"]
            .as_str()
            .map(str::to_owned)
    });
    let grouped = eventually(|| {
        let reply = reply(&fixture, "pane.commits.named", json!({"pane_id":pane}));
        let group = &reply["result"]["groups"][0];
        (group["commits"][0]["id"] == id).then(|| group.clone())
    });
    assert_eq!(grouped["checkout"]["name"], "checkout");
    let file = eventually(|| {
        let result = reply(
            &fixture,
            "pane.commit.files",
            json!({"pane_id":pane,"id":id}),
        );
        result["result"]["files"][0]["id"]
            .as_str()
            .map(str::to_owned)
    });
    let data = eventually(|| {
        let opened = reply(
            &fixture,
            "pane.file.open",
            json!({"pane_id":pane,"file_id":file}),
        );
        opened["result"]["text"]["content"]
            .as_str()
            .map(str::to_owned)
    });
    assert_eq!(data, "original\n");
}

#[test]
fn tree_slice_written_files_linked_root_precedes_named_roots() {
    let _lock = test_lock();
    let fixture = fixture();
    let own = fixture.home.join("own");
    repo(&own, "main");
    fs::write(own.join("base.txt"), "own\n").unwrap();
    fs::create_dir(own.join("src")).unwrap();
    let main = fixture.home.join("main");
    repo(&main, "main");
    let linked = fixture.home.join("linked");
    git(
        &main,
        &["worktree", "add", "-qb", "linked", linked.to_str().unwrap()],
    );
    fs::write(linked.join("base.txt"), "written\n").unwrap();
    fs::write(linked.join("shared.md"), "linked\n").unwrap();
    let named = fixture.home.join("named");
    let named_base = edited(&named);
    fs::write(named.join("shared.md"), "named\n").unwrap();

    let pane = fixture.pane_at(&own.join("src"));
    name_file(&fixture, &pane, &named_base);
    let transcript = record(&fixture, "session");
    write_record(
        &transcript,
        &claude_write(&linked.join("base.txt"), "write", 1),
    );
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    ready(&fixture, &pane, NAMED);
    let list = checkouts(&fixture, &pane);
    let listed = &entry(&list, "linked")["id"];
    let checkout = eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        let sections = sections(&result);
        if state(&result) != "ready" || result["partial"] != false || sections.len() != 3 {
            return None;
        }
        assert_eq!(sections[0]["checkout"]["name"], "own", "{result}");
        let written = sections
            .iter()
            .find(|section| section["why"] == json!(["written"]))?;
        assert_eq!(written["checkout"]["name"], "linked", "{result}");
        Some(written["checkout"]["id"].clone())
    });
    assert_eq!(&checkout, listed, "{list}");
    let tree = complete(
        &fixture,
        "pane.tree",
        json!({"pane_id":pane,"checkout_id":checkout}),
    );
    assert_eq!(tree["result"]["checkout"]["id"], checkout, "{tree}");

    let own_file = open_relative(&fixture, &pane, "base.txt");
    assert_eq!(own_file["result"]["text"]["content"], "own\n", "{own_file}");
    let written_file = open_relative(&fixture, &pane, "shared.md");
    assert_eq!(
        written_file["result"]["text"]["content"], "linked\n",
        "{written_file}"
    );
    assert_eq!(
        written_file["result"]["checkout"]["id"], checkout,
        "{written_file}"
    );
}

#[test]
fn tree_slice_written_files_take_reach_slots_before_named_folders() {
    let _lock = test_lock();
    let fixture = fixture();
    let own = fixture.home.join("own");
    repo(&own, "main");
    let pane = fixture.pane_at(&own);
    let transcript = record(&fixture, "session");
    let mut writes = String::new();
    for index in 0..15 {
        let path = edited(&fixture.home.join(format!("written-{index}")));
        writes.push_str(&claude_write(&path, &format!("write-{index}"), index));
    }
    write_record(&transcript, &writes);
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    ready(&fixture, &pane, NAMED);

    edited(&fixture.home.join("folder-checkout"));
    super::super::named_commits::print(&fixture, &pane, "~/folder-checkout/");
    let read = fixture.request(
        READ,
        json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true,"named_folders":true}),
    );
    let folder = &read["result"]["read"]["folders"][0]["id"];
    assert!(folder.is_string(), "{read}");
    let params = json!({"pane_id":pane,"folder_id":folder});
    let tree = complete(&fixture, "pane.tree", params.clone());
    assert_eq!(tree["error"]["code"], "checkout_unknown", "{tree}");

    report_session(&fixture, &pane, "claude", "cleared", None, 2);
    let tree = complete(&fixture, "pane.tree", params);
    assert_eq!(
        tree["result"]["checkout"]["name"], "folder-checkout",
        "{tree}"
    );
    assert_eq!(tree["result"]["entries"][0]["name"], "base.txt", "{tree}");
}

#[test]
fn tree_slice_written_files_clear_preserves_alternative_named_reach() {
    let _lock = test_lock();
    let probe = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &probe.fixture;
    let pane = fixture.pane();
    let other = fixture.home.join("other");
    let base = edited(&other);
    let keep = other.join("keep.md");
    let relative = other.join("only-other.md");
    fs::write(&keep, "keep\n").unwrap();
    fs::write(&relative, "other\n").unwrap();
    let transcript = record(fixture, "session");
    write_record(&transcript, &claude_write(&base, "write", 1));
    report_session(fixture, &pane, "claude", "session", Some(&transcript), 1);
    ready(fixture, &pane, NAMED);
    name_file(fixture, &pane, &keep);
    name_file(fixture, &pane, &base);
    let checkout = eventually(|| {
        let result = ask(fixture, &pane, WORK);
        (result["partial"] == false).then_some(())?;
        sections(&result)
            .iter()
            .find(|section| section["why"] == json!(["named", "written"]))
            .map(|section| section["checkout"]["id"].clone())
    });

    thread::sleep(Duration::from_millis(650));
    fs::write(fixture.home.join("slow-named-walk"), "").unwrap();
    fs::remove_file(base).unwrap();
    report_session(fixture, &pane, "claude", "cleared", None, 2);
    let reply = fixture.request(WORK, json!({"pane_id":pane,"count_only":true}));
    let work = &reply["result"];
    assert_eq!(work["partial"], false, "{work}");
    let held = sections(work)
        .iter()
        .find(|section| section["checkout"]["id"] == checkout);
    assert_eq!(
        held.map(|section| &section["why"]),
        Some(&json!(["named"])),
        "{work}"
    );
    let opened = open_relative(fixture, &pane, "only-other.md");
    assert_eq!(opened["result"]["text"]["content"], "other\n", "{opened}");
    assert_eq!(opened["result"]["checkout"]["id"], checkout, "{opened}");
}

#[test]
fn written_files_clearing_written_reach_keeps_the_named_commit_group() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let root = fixture.home.join("checkout");
    let file = edited(&root);
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&file, "write", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let written = ready(&fixture, &pane, WORK);
    assert!(sections(&written)
        .iter()
        .any(|section| section["why"] == json!(["written"])));
    name_file(&fixture, &pane, &file);
    let hash = git(&root, &["rev-parse", "HEAD"]);
    fixture.print(&pane, &format!("{}\nrows ready", hash.trim()));
    let id = eventually(|| {
        let result = reply(
            &fixture,
            READ,
            json!({
                "pane_id":pane,"source":"recent","lines":24,"named_files":true,"named_commits":true
            }),
        );
        result["result"]["read"]["commits"][0]["id"]
            .as_str()
            .map(str::to_owned)
    });
    let has_group = |result: &Value| result["groups"][0]["commits"][0]["id"] == id;
    eventually(|| has_group(&ask(&fixture, &pane, "pane.commits.named")).then_some(()));

    report_session(&fixture, &pane, "claude", "cleared", None, 2);
    let named = ask(&fixture, &pane, NAMED);
    assert_ne!(state(&named), "ready");
    assert!(rows(&named)
        .iter()
        .any(|row| row["name"] == "base.txt" && row["written"] != true));
    for _ in 0..4 {
        let result = ask(&fixture, &pane, "pane.commits.named");
        assert!(
            has_group(&result),
            "the Named commit group must stay visible through the clear: {result}"
        );
    }
}

#[test]
fn written_files_outside_survives_a_child_close_with_both_workers_held() {
    let _lock = test_lock();
    let fixture = fixture();
    let (parent, children) = three_children(&fixture);
    for child in &children {
        ready(&fixture, child, NAMED);
    }
    let first = ask(&fixture, &parent, WORK);
    assert_eq!(state(&first), "ready");
    assert_eq!(
        outside_names(&first),
        ["child-0.txt", "child-1.txt", "child-2.txt"]
    );
    let gate = hold(&fixture);
    let initial = audit(&fixture)
        .lines()
        .filter(|line| *line == "open record worker")
        .count();
    for idx in 0..2 {
        let pane = fixture.pane();
        let id = format!("blocked-{idx}");
        let transcript = record(&fixture, &id);
        write_record(&transcript, "");
        report_session(&fixture, &pane, "claude", &id, Some(&transcript), 1);
        ask(&fixture, &pane, NAMED);
    }
    expect_record_open(&fixture, initial + 1);
    assert_eq!(
        reply(&fixture, "pane.close", json!({"pane_id":children[0]}))["result"]["type"],
        "ok"
    );
    let after = ask(&fixture, &parent, WORK);
    assert_eq!(state(&after), "ready");
    assert_eq!(outside_names(&after), ["child-1.txt", "child-2.txt"]);
    fs::remove_file(gate).unwrap();
}

#[test]
fn written_files_agy_rechecks_a_late_creation_without_rereading_the_call() {
    let _lock = test_lock();
    let fixture = fixture();
    let pane = fixture.pane();
    let session = "12345678-1234-1234-1234-123456789abc";
    let transcript = agy_log(&agy_brain(&fixture, session));
    let file = fixture.home.join("late.txt");
    write_record(&transcript, &agy_write(&file));
    report_session(&fixture, &pane, "agy", session, Some(&transcript), 1);
    assert!(outside_names(&ready(&fixture, &pane, WORK)).is_empty());
    let before = job_bytes(&fixture).len();
    fs::write(&file, "fixture").unwrap();
    eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        (outside_names(&result) == ["late.txt"]).then_some(())
    });
    assert_eq!(job_bytes(&fixture)[before], 64);
}

#[test]
fn written_files_codex_finds_children_in_todays_local_rollout_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT, ("TZ", "UTC-24")]);
    let pane = fixture.pane();
    let file = draft(&fixture, "child.txt");
    let yesterday = time::OffsetDateTime::now_utc().date();
    let rollout = |day: time::Date, id: &str| {
        fixture.home.join(format!(
            ".codex/sessions/{}/{:02}/{:02}/rollout-{day}-{id}.jsonl",
            day.year(),
            u8::from(day.month()),
            day.day()
        ))
    };
    let root = rollout(yesterday, "parent");
    let child = rollout(yesterday.next_day().unwrap(), "child");
    write_record(&root, "");
    let meta = json!({"type":"session_meta","payload":{"id":"child","parent_thread_id":"parent"}});
    write_record(
        &child,
        &format!("{meta}\n{}", codex_write(&file, "child", 1)),
    );
    report_session(&fixture, &pane, "codex", "parent", None, 1);
    assert_eq!(outside_names(&ready(&fixture, &pane, WORK)), ["child.txt"]);
}

fn scoped_fixture() -> NamedFileServer {
    NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[AUDIT, ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")],
    )
}

fn scoped_folder(fixture: &NamedFileServer, name: &str) -> PathBuf {
    let path = fixture
        .home
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join(name);
    fs::create_dir(&path).unwrap();
    path
}

#[test]
fn list_refresh_rejudges_writes_after_a_folder_change_without_reopening_the_record() {
    let _lock = test_lock();
    let fixture = scoped_fixture();
    let first = scoped_folder(&fixture, "first");
    let second = scoped_folder(&fixture, "second");
    let pane = fixture.pane_at(&first);
    let transcript = record(&fixture, "session");
    let before = first.join("before.txt");
    let after = second.join("after.txt");
    fs::write(&before, "first").unwrap();
    fs::write(&after, "second").unwrap();
    write_record(
        &transcript,
        &(claude_write(&before, "first", 1) + &claude_write(&after, "second", 2)),
    );
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    name_file(&fixture, &pane, &transcript);
    let initial = ready(&fixture, &pane, WORK);
    assert_eq!(outside_names(&initial), ["before.txt"]);
    assert_eq!(initial["named"], false, "{initial}");
    let opens = audit(&fixture).matches("open record worker").count();
    super::super::checkouts::move_pane(&fixture, &pane, &second);
    let next = ask(&fixture, &pane, WORK);
    assert_ne!(next["named"], true, "{next}");
    let complete = ready(&fixture, &pane, WORK);
    assert_eq!(complete["named"], false, "{complete}");
    assert_eq!(outside_names(&complete), ["after.txt"]);
    assert_eq!(audit(&fixture).matches("open record worker").count(), opens);
}

#[test]
fn list_refresh_keeps_distinct_views_of_a_childs_writes() {
    let _lock = test_lock();
    let fixture = scoped_fixture();
    let first = scoped_folder(&fixture, "first");
    let second = scoped_folder(&fixture, "second");
    let parent = fixture.pane_at(&first);
    let by = work::agent(&fixture, &parent);
    let child = work::started(&by, &parent, &second);
    by.stop();
    let transcript = record(&fixture, "session");
    let a = first.join("first.txt");
    let b = second.join("second.txt");
    fs::write(&a, "first").unwrap();
    fs::write(&b, "second").unwrap();
    write_record(
        &transcript,
        &(claude_write(&a, "first", 1) + &claude_write(&b, "second", 2)),
    );
    report_session(&fixture, &child, "claude", "session", Some(&transcript), 1);
    let one = ready(&fixture, &parent, WORK);
    assert_eq!(outside_names(&one), ["first.txt"], "{one}");
    let two = ready(&fixture, &child, WORK);
    assert_eq!(outside_names(&two), ["second.txt"], "{two}");
    for pane in [&parent, &child, &parent, &child] {
        let result = ask(&fixture, pane, WORK);
        assert_eq!(state(&result), "ready", "{result}");
        assert_eq!(
            outside_names(&result),
            if pane == &parent {
                ["first.txt"]
            } else {
                ["second.txt"]
            },
            "{result}"
        );
    }
    assert_eq!(audit(&fixture).matches("open record worker").count(), 1);
    assert_eq!(audit(&fixture).matches("inspect file worker").count(), 2);
}
