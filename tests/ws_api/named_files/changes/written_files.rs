use super::checkouts::{base, lane_calls, name_file, stand_in};
use super::*;
use std::io::BufWriter;

const MARKER: &str = "discarded_payload_marker";
const AUDIT: (&str, &str) = ("HERDR_TEST_WRITTEN_AUDIT", "1");
const CHANGE: &str = "pane.changes";
const WORK: &str = "pane.work";
const NAMED: &str = "pane.files";
const READ: &str = "pane.read";

#[path = "written_files/door.rs"]
mod door;
#[path = "written_files/measure.rs"]
mod measure;
#[path = "written_files/review.rs"]
mod review;

fn reply(fixture: &NamedFileServer, method: &str, params: Value) -> Value {
    let answer = fixture.request(method, params);
    assert!(
        !answer.to_string().contains(MARKER),
        "record text escaped into a reply"
    );
    answer
}

fn ask(fixture: &NamedFileServer, pane: &str, method: &str) -> Value {
    let params = if method == READ {
        json!({"pane_id":pane, "source":"recent", "lines":50})
    } else {
        json!({"pane_id":pane})
    };
    let answer = reply(fixture, method, params);
    assert!(
        answer.get("error").is_none(),
        "{method} was refused with code {}",
        answer["error"]["code"],
    );
    answer["result"].clone()
}

#[track_caller]
fn eventually<T>(mut check: impl FnMut() -> Option<T>) -> T {
    // Thousands of records in a debug build take this long on a busy host.
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < end, "NOT complete after 60 s");
        thread::sleep(Duration::from_millis(50));
    }
}

fn state(result: &Value) -> &str {
    let state = result["written"].as_str().expect("written status missing");
    assert!(matches!(state, "none" | "reading" | "ready"));
    if state == "reading" {
        assert_eq!(result["retry_ms"], 500);
    }
    state
}

fn ready(fixture: &NamedFileServer, pane: &str, method: &str) -> Value {
    eventually(|| {
        let result = ask(fixture, pane, method);
        (state(&result) == "ready" && result["partial"] != true).then_some(result)
    })
}

fn rows(result: &Value) -> &[Value] {
    result["files"].as_array().map_or(&[], Vec::as_slice)
}

fn sections(result: &Value) -> &[Value] {
    result["sections"].as_array().map_or(&[], Vec::as_slice)
}

fn marked(result: &Value, path: &str) -> bool {
    rows(result)
        .iter()
        .any(|row| row["path"] == path && row["written"] == true)
}

fn report_session(
    fixture: &NamedFileServer,
    pane: &str,
    agent: &str,
    session: &str,
    record: Option<&Path>,
    seq: u64,
) {
    let socket = fixture.server.as_ref().unwrap().ws_addr;
    let mut peer = WsClient::connect(socket, TEST_TOKEN);
    let source = if agent == "agy" {
        "antigravity_cli"
    } else {
        agent
    };
    let answer = peer.request(&request(
        "pane.report_agent_session",
        json!({
            "pane_id": pane,
            "source": format!("herdr:{source}"),
            "agent": agent,
            "seq": seq,
            "agent_session_id": session,
            "agent_session_path": record,
            "session_start_source": if seq == 1 { "startup" } else { "clear" },
        }),
    ));
    assert!(!answer.to_string().contains(MARKER));
    assert_eq!(answer["result"]["type"], "ok");
}

fn record(fixture: &NamedFileServer, name: &str) -> PathBuf {
    fixture.home.join(format!("{name}.jsonl"))
}

fn write_record(path: &Path, lines: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines).unwrap();
}

fn edited(root: &Path) -> PathBuf {
    repo(root, "main");
    let path = root.join("base.txt");
    fs::write(&path, b"edited\n").unwrap();
    path
}

fn claude_write(path: &Path, id: &str, time: u32) -> String {
    let call = json!({"type":"assistant","message":{"content":[
        {"type":"tool_use","name":"Write","id":id,"input":{"file_path":path,"content":MARKER}}
    ]}});
    let result = json!({"type":"user","timestamp":format!("1970-01-01T00:00:01.{time:03}Z"),
        "message":{"content":[{"type":"tool_result","tool_use_id":id,"content":MARKER}]}});
    format!("{call}\n{result}\n")
}

fn codex_write(path: &Path, id: &str, time: u32) -> String {
    let line = json!({"type":"event_msg","timestamp":format!("1970-01-01T00:00:01.{time:03}Z"),
        "payload":{"type":"patch_apply_end","call_id":id,"success":true,
            "changes":{(path.to_str().unwrap()):{"type":"add","content":MARKER}}}});
    format!("{line}\n")
}

fn rollout(fixture: &NamedFileServer, name: &str) -> PathBuf {
    let day = time::OffsetDateTime::now_utc();
    fixture.home.join(format!(
        ".codex/sessions/{}/{:02}/{:02}/rollout-{}-{name}.jsonl",
        day.year(),
        u8::from(day.month()),
        day.day(),
        day.date()
    ))
}

fn agy_write(path: &Path) -> String {
    format!(
        "{}\n",
        json!({"type":"PLANNER_RESPONSE","created_at":"1970-01-01T00:00:02Z",
        "tool_calls":[{"name":"edit_file","args":{"Path":path,"Target":MARKER,"Replacement":MARKER}}]})
    )
}

fn agy_brain(fixture: &NamedFileServer, session: &str) -> PathBuf {
    fixture
        .home
        .join(".gemini/antigravity-cli/brain")
        .join(session)
}

fn agy_log(brain: &Path) -> PathBuf {
    brain.join(".system_generated/logs/transcript_full.jsonl")
}

fn audit(fixture: &NamedFileServer) -> String {
    let text = fs::read_to_string(fixture.home.join("written-audit")).unwrap_or_default();
    assert!(!text.contains(MARKER));
    text
}

fn job_bytes(fixture: &NamedFileServer) -> Vec<u64> {
    audit(fixture)
        .lines()
        .filter_map(|line| {
            line.strip_prefix("end ")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .collect()
}

fn hold(fixture: &NamedFileServer) -> PathBuf {
    let path = fixture.home.join("written-hold");
    fs::write(&path, b"").unwrap();
    path
}

fn expect_record_open(fixture: &NamedFileServer, previous: usize) {
    eventually(|| {
        (audit(fixture)
            .lines()
            .filter(|line| *line == "open record worker")
            .count()
            > previous)
            .then_some(())
    });
}

fn large_record(path: &Path, written: &Path) {
    let mut out = BufWriter::new(fs::File::create(path).unwrap());
    for index in 0..4_000 {
        let path = if index == 3_999 {
            written.to_path_buf()
        } else {
            written.with_file_name(format!("generated-{index:04}.txt"))
        };
        out.write_all(codex_write(&path, &format!("event-{index}"), 1).as_bytes())
            .unwrap();
    }
    let line = format!(
        "{}\n",
        json!({"type":"response_item","payload":{
            "type":"message","content":MARKER.repeat(320)
        }})
    );
    for _ in 4_000..30_000 {
        out.write_all(line.as_bytes()).unwrap();
    }
    out.flush().unwrap();
    let bytes = fs::metadata(path).unwrap().len();
    assert!((200_000_000..=215_000_000).contains(&bytes));
}

#[test]
fn written_files_appear_in_changes_work_named_and_search() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let pane = fixture.pane_at(&root);
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&path, "write", 1));
    let pong = reply(&fixture, "ping", json!({}));
    assert_eq!(
        pong["result"]["capabilities"]["named_files"]["written"],
        true
    );
    assert_eq!(state(&ask(&fixture, &pane, NAMED)), "none");
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    name_file(&fixture, &pane, &path);
    name_file(&fixture, &pane, &transcript);
    let named = ready(&fixture, &pane, NAMED);
    assert!(rows(&named)
        .iter()
        .any(|row| row["name"] == "base.txt" && row["written"] == true));
    assert!(rows(&named)
        .iter()
        .any(|row| row["name"] == "session.jsonl" && row["record"] == true));
    let changes = ready(&fixture, &pane, CHANGE);
    assert_eq!(changes["agent"], 1);
    assert!(marked(&changes, "base.txt"));
    let work = eventually(|| {
        let result = ask(&fixture, &pane, WORK);
        (result["partial"] == false && !sections(&result).is_empty()).then_some(result)
    });
    assert_eq!(state(&work), "ready");
    assert_eq!(sections(&work)[0]["agent"], 1);
    assert!(marked(&sections(&work)[0], "base.txt"));
    for method in [WORK, CHANGE] {
        let count = reply(&fixture, method, json!({"pane_id":pane,"count_only":true}));
        assert!(count["result"].get("written").is_none());
        assert!(count["result"].get("agent").is_none());
    }
    let search = eventually(|| {
        let answer = reply(
            &fixture,
            "pane.file.search",
            json!({"pane_id":pane,"query":"base"}),
        );
        (answer["result"]["partial"] == false).then_some(answer)
    });
    assert!(marked(&search["result"], "base.txt"));
}

#[test]
fn written_files_agy_requires_the_written_file_to_exist() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let session = "12345678-abcd-4321-9876-123456789abc";
    let brain = agy_brain(&fixture, session);
    let present = fixture.home.join("present.txt");
    fs::write(&present, b"present").unwrap();
    write_record(
        &agy_log(&brain),
        &(agy_write(&present) + &agy_write(&fixture.home.join("absent.txt"))),
    );
    report_session(&fixture, &pane, "agy", session, None, 1);
    let result = ready(&fixture, &pane, WORK);
    assert_eq!(result["outside"]["total"], 1);
    assert_eq!(result["outside"]["files"][0]["name"], "present.txt");
}

#[test]
fn written_files_private_fields_stay_out_of_replies_and_logs() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let transcript = rollout(&fixture, "session");
    let path = fixture.home.join("allowed.txt");
    fs::write(&path, b"allowed").unwrap();
    let line = json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec",
        "input":MARKER,"output":MARKER},"message":MARKER});
    write_record(
        &transcript,
        &format!("{line}\n{}", codex_write(&path, "private-event-id", 3)),
    );
    report_session(&fixture, &pane, "codex", "session", None, 1);
    assert_eq!(ready(&fixture, &pane, WORK)["outside"]["total"], 1);
    for method in [CHANGE, NAMED, READ] {
        ask(&fixture, &pane, method);
    }
    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    for path in [log.with_file_name("named-files.log"), log] {
        let output = fs::read_to_string(path).unwrap_or_default();
        for private in [MARKER, "private-event-id", "patch_apply_end", "allowed.txt"] {
            assert!(!output.contains(private), "record data reached a log");
        }
    }
}

#[test]
fn written_files_large_record_keeps_socket_responsive() {
    let _lock = test_lock();
    let stand_in = stand_in(&[AUDIT]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let pane = fixture.pane_at(&root);
    let transcript = rollout(fixture, "large");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    large_record(&transcript, &path);
    listed(fixture, &pane);
    report_session(fixture, &pane, "codex", "large", None, 1);
    let blocked = hold(fixture);
    assert_eq!(state(&ask(fixture, &pane, NAMED)), "reading");
    expect_record_open(fixture, 0);
    for method in [WORK, CHANGE, NAMED, READ] {
        let start = Instant::now();
        let result = ask(fixture, &pane, method);
        let elapsed = start.elapsed();
        assert!(
            elapsed <= Duration::from_millis(250),
            "{method} took {elapsed:?}"
        );
        if method != READ {
            assert_eq!(state(&result), "reading");
        } else {
            assert_eq!(result["type"], "pane_read");
        }
    }
    fs::remove_file(blocked).unwrap();
    assert!(marked(&ready(fixture, &pane, CHANGE), "base.txt"));
    assert!(job_bytes(fixture)[0] >= 200_000_000);
}

#[test]
fn written_files_append_replace_and_rewrite_keep_the_held_table() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT]);
    let pane = fixture.pane();
    let transcript = record(&fixture, "session");
    let first_path = fixture.home.join("first.txt");
    let second_path = fixture.home.join("second.txt");
    for path in [&first_path, &second_path] {
        fs::write(path, b"regular").unwrap();
    }
    let first = claude_write(&first_path, "first", 1);
    let second = claude_write(&second_path, "later", 2);
    let padding = format!(
        "{{\"type\":\"progress\",\"text\":\"{}\"}}\n",
        MARKER.repeat(12000)
    );
    write_record(&transcript, &format!("{padding}{first}"));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    assert_eq!(ready(&fixture, &pane, WORK)["outside"]["total"], 1);
    let mut append = fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    append.write_all(second.trim_end().as_bytes()).unwrap();
    let mut previous = job_bytes(&fixture).len();
    eventually(|| {
        let work = ask(&fixture, &pane, WORK);
        (job_bytes(&fixture).len() > previous && work["outside"]["total"] == 1).then_some(())
    });
    append.write_all(b"\n").unwrap();
    drop(append);
    let appended = eventually(|| {
        let work = ask(&fixture, &pane, WORK);
        (work["outside"]["total"] == 2).then_some(work)
    });
    assert_eq!(appended["outside"]["files"][0]["written_ms"], 1002);
    assert!(job_bytes(&fixture).last().unwrap() < &1024);
    for replace in [false, true] {
        let next_path = if replace { &second_path } else { &first_path };
        let rest = format!("{padding}{}", claude_write(next_path, "revised", 9));
        let old_len = fs::metadata(&transcript).unwrap().len() as usize;
        let rest = if replace {
            rest
        } else {
            format!("{}{rest}", " ".repeat(old_len.saturating_sub(rest.len())))
        };
        if replace {
            let replacement = record(&fixture, "replacement");
            write_record(&replacement, &rest);
            fs::rename(replacement, &transcript).unwrap();
        } else {
            write_record(&transcript, &rest);
        }
        previous = audit(&fixture)
            .lines()
            .filter(|line| *line == "open record worker")
            .count();
        let blocked = hold(&fixture);
        eventually(|| {
            let work = ask(&fixture, &pane, WORK);
            assert_eq!(state(&work), "ready");
            (audit(&fixture)
                .lines()
                .filter(|line| *line == "open record worker")
                .count()
                > previous)
                .then_some(())
        });
        assert_eq!(
            ask(&fixture, &pane, WORK)["outside"]["total"],
            if replace { 1 } else { 2 }
        );
        fs::remove_file(blocked).unwrap();
        let result = eventually(|| {
            let work = ask(&fixture, &pane, WORK);
            (work["outside"]["total"] == 1
                && work["outside"]["files"][0]["name"]
                    == next_path.file_name().unwrap().to_str().unwrap())
            .then_some(work)
        });
        assert_eq!(result["outside"]["files"][0]["written_ms"], 1009);
        assert!(job_bytes(&fixture).last().unwrap() >= &(rest.len() as u64));
    }
}

#[test]
fn written_files_subagents_are_read_for_claude_codex_and_agy() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let path = fixture.home.join("child.txt");
    fs::write(&path, b"child").unwrap();
    let claude = record(&fixture, "claude-parent");
    let claude_child = fixture
        .home
        .join("claude-parent/subagents/agent-child.jsonl");
    write_record(&claude, &claude_write(&path, "parent", 3));
    write_record(&claude_child, &claude_write(&path, "child", 6));
    let codex = rollout(&fixture, "codex-parent");
    let child = rollout(&fixture, "codex-child");
    let nested = rollout(&fixture, "codex-nested");
    write_record(&codex, "");
    let first_meta = json!({"type":"session_meta","payload":{"id":"codex-parent","source":MARKER}});
    let child_meta = json!({"type":"session_meta","payload":{"id":"codex-child","parent_thread_id":"codex-parent"}});
    write_record(&child, &format!("{first_meta}\n{child_meta}\n"));
    let nested_meta = json!({"type":"session_meta","payload":{"id":"codex-nested",
        "source":{"subagent":{"thread_spawn":{"parent_thread_id":"codex-child"}}}}});
    write_record(
        &nested,
        &format!("{nested_meta}\n{}", codex_write(&path, "nested", 7)),
    );
    let agy = "12345678-abcd-4321-9876-123456789abc";
    let agy_child = "12345678-abcd-4321-9876-123456789def";
    let brain = agy_brain(&fixture, agy);
    write_record(&agy_log(&brain), "");
    write_record(
        &brain.join(".system_generated/subagents/child.json"),
        &json!({"conversationId":agy_child,"text":MARKER}).to_string(),
    );
    write_record(&agy_log(&agy_brain(&fixture, agy_child)), &agy_write(&path));
    for (agent, id, path, time) in [
        ("claude", "claude-parent", Some(claude.as_path()), 1006),
        ("codex", "codex-parent", None, 1007),
        ("agy", agy, None, 2000),
    ] {
        let pane = fixture.pane();
        report_session(&fixture, &pane, agent, id, path, 1);
        let result = ready(&fixture, &pane, WORK);
        assert_eq!(result["outside"]["total"], 1, "{agent}");
        assert_eq!(result["outside"]["files"][0]["name"], "child.txt");
        assert_eq!(result["outside"]["files"][0]["written_ms"], time);
        if agent == "claude" {
            write_record(&claude_child, "");
            eventually(|| {
                let result = ask(&fixture, &pane, WORK);
                (result["outside"]["files"][0]["written_ms"] == 1003).then_some(())
            });
        }
    }
}

#[test]
fn written_files_a_new_session_clears_marks_at_once() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT]);
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let pane = fixture.pane_at(&root);
    let first = record(&fixture, "first");
    let second = record(&fixture, "second");
    write_record(&first, &claude_write(&path, "write", 1));
    write_record(&second, "");
    report_session(&fixture, &pane, "claude", "first", Some(&first), 1);
    name_file(&fixture, &pane, &path);
    let named = |result: &Value| {
        rows(result)
            .iter()
            .find(|row| row["name"] == "base.txt")
            .map(|row| row["written"] == true)
    };
    assert_eq!(named(&ready(&fixture, &pane, NAMED)), Some(true));
    let blocked = hold(&fixture);
    report_session(&fixture, &pane, "claude", "first", Some(&first), 2);
    assert_eq!(named(&ask(&fixture, &pane, NAMED)), Some(true));
    report_session(&fixture, &pane, "claude", "second", Some(&second), 3);
    assert_eq!(named(&ask(&fixture, &pane, NAMED)), Some(false));
    fs::remove_file(blocked).unwrap();
    assert_eq!(ready(&fixture, &pane, CHANGE)["agent"], 0);
}

#[test]
fn written_files_a_second_repository_is_work_until_the_write_lands() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_WORK_SECTION_REFRESH_MS", "100")],
    );
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    let other = fixture.home.join("second");
    let path = edited(&other);
    let pane = fixture.pane_at(&root);
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&path, "write", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let section = eventually(|| {
        let work = ask(&fixture, &pane, WORK);
        sections(&work)
            .iter()
            .find(|item| item["checkout"]["name"] == "second" && item["files"].is_array())
            .cloned()
    });
    assert_eq!(section["why"], json!(["written"]));
    assert_eq!(section["agent"], 1);
    let checkout = &section["checkout"]["id"];
    let answer = reply(
        &fixture,
        CHANGE,
        json!({"pane_id":pane,"checkout_id":checkout}),
    );
    assert_eq!(answer["result"]["type"], "pane_changes");
    // A reply without the checkout's row only says that git still runs.
    let row = eventually(|| {
        let listed = reply(&fixture, "pane.checkouts", json!({"pane_id":pane}));
        let rows = listed["result"]["checkouts"].as_array()?;
        rows.iter().find(|entry| &entry["id"] == checkout).cloned()
    });
    assert_eq!(row["work"], true, "{row}");
    commit(&other);
    eventually(|| {
        let work = ask(&fixture, &pane, WORK);
        (work["partial"] == false && sections(&work).len() == 1).then_some(())
    });
}

#[test]
fn written_files_a_deleted_file_brings_its_linked_checkout_into_work() {
    deleted_file_brings_its_linked_checkout_into_work("linked/base.txt");
}

#[test]
fn written_files_a_parent_relative_deletion_brings_its_checkout_into_work() {
    deleted_file_brings_its_linked_checkout_into_work("checkout/../linked/base.txt");
}

fn deleted_file_brings_its_linked_checkout_into_work(spelling: &str) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    repo(&root, "main");
    git(&root, &["worktree", "add", "-qb", "linked", "../linked"]);
    let home = fixture.home.canonicalize().unwrap();
    fs::remove_file(home.join("linked/base.txt")).unwrap();
    let deleted = home.join(spelling);
    let pane = fixture.pane_at(&root);
    let transcript = rollout(&fixture, "session");
    let deletion = json!({"type":"event_msg","timestamp":"1970-01-01T00:00:01Z",
        "payload":{"type":"patch_apply_end","call_id":"delete","success":true,
            "changes":{(deleted.to_str().unwrap()):{"type":"delete"}}}});
    write_record(&transcript, &format!("{deletion}\n"));
    report_session(&fixture, &pane, "codex", "session", Some(&transcript), 1);

    let work = ready(&fixture, &pane, WORK);
    let section = sections(&work)
        .iter()
        .find(|item| item["checkout"]["name"] == "linked")
        .expect("the deletion should bring its checkout into Work");
    assert_eq!(section["why"], json!(["written"]));
    assert_eq!(section["agent"], 1);
    assert!(marked(section, "base.txt"));
    assert!(rows(&work["outside"]).is_empty());
}

#[test]
fn written_files_marks_a_pi_write_relative_to_the_parent_directory() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let nested = root.canonicalize().unwrap().join("nested");
    fs::create_dir(&nested).unwrap();
    let pane = fixture.pane_at(&root);
    let transcript = record(&fixture, "session");
    let header = json!({"type":"session","cwd":nested});
    let call = json!({"type":"message","message":{"role":"assistant","content":[
        {"type":"toolCall","name":"write","id":"write","arguments":{"path":"../base.txt","content":MARKER}}
    ]}});
    let result = json!({"type":"message","timestamp":"1970-01-01T00:00:01Z",
        "message":{"role":"toolResult","toolCallId":"write","isError":false}});
    write_record(&transcript, &format!("{header}\n{call}\n{result}\n"));
    name_file(&fixture, &pane, &path);
    let agent = work::agent(&fixture, &pane);
    report_session(&fixture, &pane, "pi", "session", Some(&transcript), 1);

    let named = ready(&fixture, &pane, NAMED);
    let file = rows(&named)
        .iter()
        .find(|row| row["name"] == "base.txt")
        .expect("the pane should name the written file");
    assert_eq!(file["written"], true, "{file}");
    agent.stop();
}

#[test]
fn written_files_outside_caps_rows_and_rejudges_file_ids() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let transcript = record(&fixture, "session");
    let mut lines = String::new();
    for index in 0..101 {
        let path = fixture.home.join(format!("draft-{index:03}.txt"));
        fs::write(&path, b"sample").unwrap();
        lines.push_str(&claude_write(&path, &format!("write-{index}"), index));
    }
    let secret = fixture.home.join(".env");
    fs::write(&secret, b"secret fixture").unwrap();
    lines.push_str(&claude_write(&secret, "secret", 900));
    lines.push_str(&claude_write(&fixture.home.join("gone.txt"), "gone", 901));
    write_record(&transcript, &lines);
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let result = ready(&fixture, &pane, WORK);
    let outside = &result["outside"];
    assert_eq!(outside["total"], 101);
    assert_eq!(outside["cut"], 1);
    let files = rows(outside);
    assert_eq!(files.len(), 100);
    for (row, index) in files.iter().zip((1..=100).rev()) {
        assert_eq!(row["name"], format!("draft-{index:03}.txt"));
        assert_eq!(row["written_ms"], 1000 + index);
        assert_eq!(row["size"], 6);
    }
    let id = &files[0]["id"];
    let open = || {
        reply(
            &fixture,
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id}),
        )
    };
    assert_eq!(open()["result"]["text"]["content"], "sample");
    let latest = fixture.home.join("draft-100.txt");
    fs::remove_file(&latest).unwrap();
    std::os::unix::fs::symlink(&secret, &latest).unwrap();
    assert_eq!(open()["error"]["code"], "file_unknown");
    let next = record(&fixture, "next");
    write_record(&next, "");
    report_session(&fixture, &pane, "claude", "next", Some(&next), 2);
    assert_eq!(open()["error"]["code"], "file_unknown");
}

#[test]
fn written_files_live_family_marks_disappear_when_the_child_closes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let parent = fixture.pane_at(&root);
    let owner = work::agent(&fixture, &parent);
    let child = work::started(&owner, &parent, &root);
    let transcript = record(&fixture, "child");
    write_record(&transcript, &claude_write(&path, "child", 1));
    report_session(&fixture, &child, "claude", "child", Some(&transcript), 1);
    assert!(marked(&ready(&fixture, &parent, CHANGE), "base.txt"));
    assert_eq!(
        reply(&fixture, "pane.close", json!({"pane_id":child}))["result"]["type"],
        "ok"
    );
    let after = ask(&fixture, &parent, CHANGE);
    assert!(rows(&after).iter().any(|row| row["path"] == "base.txt"));
    assert!(!marked(&after, "base.txt"));
    assert_eq!(state(&after), "none");
    owner.stop();
}

#[test]
fn written_files_requests_do_no_record_or_written_file_io_during_stalls() {
    let _lock = test_lock();
    let stand_in = stand_in(&[AUDIT]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("checkout");
    edited(&root);
    let outside = fixture.home.join("outside.txt");
    fs::write(&outside, b"outside").unwrap();
    let pane = fixture.pane_at(&root);
    let paused_git = base(&stand_in).join("stall-status");
    fs::write(&paused_git, b"").unwrap();
    let transcript = record(fixture, "session");
    write_record(&transcript, &claude_write(&outside, "write", 1));
    report_session(fixture, &pane, "claude", "session", Some(&transcript), 1);
    let paused_reader = hold(fixture);
    ask(fixture, &pane, WORK);
    expect_record_open(fixture, 0);
    eventually(|| {
        lane_calls(&stand_in)
            .iter()
            .any(|call| call.contains(" status "))
            .then_some(())
    });
    for _ in 0..5 {
        for method in [WORK, CHANGE, NAMED, READ] {
            ask(fixture, &pane, method);
        }
    }
    let held = audit(fixture);
    assert_eq!(
        held.lines()
            .filter(|line| *line == "open record worker")
            .count(),
        1
    );
    assert!(!held.lines().any(|line| line.contains(" request")));
    assert!(!held.lines().any(|line| line.starts_with("inspect file ")));
    fs::remove_file(paused_git).unwrap();
    fs::remove_file(paused_reader).unwrap();
    assert_eq!(ready(fixture, &pane, WORK)["outside"]["total"], 1);
    assert!(audit(fixture)
        .lines()
        .any(|line| line == "inspect file worker"));
}

#[test]
fn written_files_counts_the_held_listing_beyond_the_reply_limit() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_WORK_FILES_LIMIT", "100")],
    );
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let mut events = claude_write(&path, "first", 1);
    for idx in 1..300 {
        let other = root.join(format!("file-{idx:03}.txt"));
        fs::write(&other, b"untracked").unwrap();
        events.push_str(&claude_write(&other, &format!("call-{idx}"), idx));
    }
    let pane = fixture.pane_at(&root);
    let transcript = record(&fixture, "session");
    write_record(&transcript, &events);
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let ready = ready(&fixture, &pane, WORK);
    let section = &sections(&ready)[0];
    assert_eq!(rows(section).len(), 100);
    assert_eq!(section["cut"], 200);
    assert_eq!(section["agent"], 300);
    assert_eq!(section["total"], 300);
}

#[test]
fn written_files_skips_an_oversize_line_and_keeps_following() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let transcript = record(&fixture, "session");
    let skipped = fixture.home.join("skipped.txt");
    let present = fixture.home.join("present.txt");
    for path in [&skipped, &present] {
        fs::write(path, b"regular").unwrap();
    }
    let overlong_call = json!({"type":"assistant","message":{"content":[
        {"type":"tool_use","name":"Write","id":"long","input":{
            "file_path":skipped,"content":MARKER.repeat(16 * 1024 * 1024 / MARKER.len() + 1)
        }}
    ]}});
    let result = json!({"type":"user","timestamp":"1970-01-01T00:00:01.001Z",
        "message":{"content":[{"type":"tool_result","tool_use_id":"long","content":MARKER}]}});
    write_record(
        &transcript,
        &format!(
            "{overlong_call}\n{result}\n{}",
            claude_write(&present, "regular", 2)
        ),
    );
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    let listing = ready(&fixture, &pane, WORK);
    assert_eq!(listing["outside"]["total"], 1);
    assert_eq!(listing["outside"]["files"][0]["name"], "present.txt");
}

#[test]
fn written_files_outside_combines_live_family_paths_once() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = &fixture.home;
    let parent = fixture.pane();
    let owner = work::agent(&fixture, &parent);
    let first = work::started(&owner, &parent, root);
    let second = work::started(&owner, &parent, root);
    let common = root.join("common.txt");
    let other = root.join("other.txt");
    for path in [&common, &other] {
        fs::write(path, b"regular").unwrap();
    }
    let first_record = record(&fixture, "first");
    let second_record = record(&fixture, "second");
    write_record(&first_record, &claude_write(&common, "first", 4));
    write_record(
        &second_record,
        &(claude_write(&common, "second", 8) + &claude_write(&other, "other", 6)),
    );
    report_session(&fixture, &first, "claude", "first", Some(&first_record), 1);
    report_session(
        &fixture,
        &second,
        "claude",
        "second",
        Some(&second_record),
        1,
    );
    let listing = ready(&fixture, &parent, WORK);
    let rows = rows(&listing["outside"]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "common.txt");
    assert_eq!(rows[0]["written_ms"], 1008);
    assert_eq!(rows[1]["name"], "other.txt");
    assert_eq!(
        reply(&fixture, "pane.close", json!({"pane_id":second}))["result"]["type"],
        "ok"
    );
    let after = ask(&fixture, &parent, WORK);
    assert_eq!(after["outside"]["total"], 1);
    assert_eq!(after["outside"]["files"][0]["written_ms"], 1004);
    owner.stop();
}

#[test]
fn written_files_work_search_keeps_written_reach_ahead_of_named_reach() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("own");
    repo(&root, "main");
    let other = fixture.home.join("written");
    let path = edited(&other);
    let pane = fixture.pane_at(&root);
    let transcript = record(&fixture, "session");
    write_record(&transcript, &claude_write(&path, "write", 1));
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    eventually(|| {
        let answer = ready(&fixture, &pane, WORK);
        sections(&answer)
            .iter()
            .any(|item| item["checkout"]["name"] == "written" && item["why"] == json!(["written"]))
            .then_some(())
    });

    let paths: Vec<_> = (0..15)
        .map(|n| {
            let root = fixture.home.join(format!("named-{n:02}"));
            repo(&root, "main");
            root.join("base.txt").display().to_string()
        })
        .collect();
    super::checkouts::name_files(&fixture, &pane, &paths);
    let reach = super::checkouts::checkouts(&fixture, &pane);
    assert_eq!(reach["checkouts"].as_array().unwrap().len(), 16);
    assert_eq!(reach["cut"], 1);
    let checkout = super::checkouts::entry(&reach, "written");
    let grouped = super::checkouts::complete(
        &fixture,
        "pane.work.search",
        json!({"pane_id":pane,"query":"base"}),
    );
    assert_eq!(grouped["result"]["type"], "pane_work_search", "{grouped}");
    let group = grouped["result"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["checkout"]["id"] == checkout["id"])
        .unwrap_or_else(|| panic!("written checkout missing: {grouped}"));
    assert_eq!(group["files"][0]["path"], "base.txt");
    assert_eq!(group["files"][0]["written"], true);
    assert_eq!(group["files"][0]["changed"], true);
}

#[test]
fn all_files_work_reports_named_files_except_the_session_record() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT]);
    let pane = fixture.pane();
    let check = |expected| {
        for count_only in [true, false] {
            let work = super::checkouts::complete(
                &fixture,
                WORK,
                json!({"pane_id":pane,"count_only":count_only}),
            );
            assert_eq!(work["result"]["named"], Value::Bool(expected), "{work}");
        }
    };
    let initial =
        super::checkouts::complete(&fixture, WORK, json!({"pane_id":pane,"count_only":true}));
    assert!(initial["result"].get("named").is_none(), "{initial}");
    let scan = fixture.request(
        READ,
        json!({"pane_id":pane,"source":"recent","named_files":true,"lines":24}),
    );
    assert_eq!(scan["result"]["read"]["files"], json!([]));
    check(false);
    let gate = hold(&fixture);
    let transcript = record(&fixture, "session");
    write_record(&transcript, "");
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    name_file(&fixture, &pane, &transcript);
    assert_eq!(state(&ask(&fixture, &pane, NAMED)), "reading");
    expect_record_open(&fixture, 0);
    for count_only in [true, false] {
        let work = super::checkouts::complete(
            &fixture,
            WORK,
            json!({"pane_id":pane,"count_only":count_only}),
        );
        assert!(work["result"].get("named").is_none(), "{work}");
    }
    fs::remove_file(gate).unwrap();
    let named = ready(&fixture, &pane, NAMED);
    assert_eq!(rows(&named)[0]["record"], true);
    check(false);
    let note = fixture.home.join("note.txt");
    fs::write(&note, "text").unwrap();
    name_file(&fixture, &pane, &note);
    check(true);
}

#[test]
fn all_files_work_follows_the_named_listing_when_a_file_becomes_private() {
    use std::os::unix::fs::symlink;
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let file = fixture.home.join("note.txt");
    fs::write(&file, "ordinary").unwrap();
    name_file(&fixture, &pane, &file);
    let work = || {
        super::checkouts::complete(&fixture, WORK, json!({"pane_id":pane,"count_only":true}))
            ["result"]
            .clone()
    };
    assert_eq!(work()["named"], true);
    let hidden = fixture.home.join(".env");
    fs::write(&hidden, "hidden").unwrap();
    fs::remove_file(&file).unwrap();
    symlink(&hidden, &file).unwrap();
    assert!(rows(&ask(&fixture, &pane, NAMED)).is_empty());
    until(|| (work()["named"] == false).then_some(()));
}

#[test]
fn list_refresh_waits_for_the_first_mark_scan_even_when_it_finds_no_candidates() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let work = |count_only| {
        super::checkouts::complete(
            &fixture,
            WORK,
            json!({"pane_id":pane,"count_only":count_only}),
        )["result"]
            .clone()
    };
    for count_only in [false, true] {
        assert!(work(count_only).get("named").is_none());
    }
    ask(&fixture, &pane, READ);
    ask(&fixture, &pane, NAMED);
    assert!(work(true).get("named").is_none());
    let read = fixture.request(
        READ,
        json!({"pane_id":pane,"source":"recent","named_files":true,"lines":1}),
    );
    assert_eq!(read["result"]["read"]["files"], json!([]));
    assert_eq!(work(true)["named"], false);
    assert_eq!(work(false)["named"], false);
}

#[test]
fn list_refresh_count_requests_another_poll_while_records_are_read() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT]);
    let pane = fixture.pane();
    let transcript = record(&fixture, "session");
    write_record(&transcript, "");
    let gate = hold(&fixture);
    report_session(&fixture, &pane, "claude", "session", Some(&transcript), 1);
    name_file(&fixture, &pane, &transcript);
    assert_eq!(state(&ask(&fixture, &pane, NAMED)), "reading");
    expect_record_open(&fixture, 0);
    let reply =
        super::checkouts::complete(&fixture, WORK, json!({"pane_id":pane,"count_only":true}));
    fs::remove_file(gate).unwrap();
    assert!(reply["result"].get("named").is_none(), "{reply}");
    assert_eq!(reply["result"]["retry_ms"], 500, "{reply}");
}
