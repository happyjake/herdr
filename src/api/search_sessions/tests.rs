use super::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

mod folding;
mod headless;
mod outside;

struct FixtureHome {
    root: PathBuf,
    catalog: Arc<Catalog>,
    processes: Arc<Mutex<Vec<crate::platform::SessionProcess>>>,
}

impl FixtureHome {
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "herdr-session-search-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let processes = Arc::new(Mutex::new(Vec::new()));
        let view = Arc::clone(&processes);
        let catalog = Arc::new(Catalog::new(Desk {
            home: Some(root.clone()),
            processes: Box::new(move || Ok(view.lock().unwrap().clone())),
            registry_retry_sleep: Box::new(|_| {}),
            logbook: root.join("logbook.jsonl"),
        }));
        Self {
            root,
            catalog,
            processes,
        }
    }

    fn dir(&self, relative: &str) -> String {
        let path = self.root.join(relative);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn write(&self, relative: &str, lines: &[Value]) -> PathBuf {
        // Use the platform's separators, as the catalog does in its keys.
        let path = self
            .root
            .join(Path::new(relative).components().collect::<PathBuf>());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, text).unwrap();
        path
    }

    // Core search tests include headless records and folded children.
    fn search_all(&self, mut params: Value, panes: Vec<Value>) -> Value {
        params["include_headless"] = json!(true);
        self.search(params, panes)
    }

    fn search(&self, params: Value, panes: Vec<Value>) -> Value {
        let mut state = crate::app::AppState::test_new();
        for pane in panes {
            let pane: crate::api::schema::PaneInfo = serde_json::from_value(pane).unwrap();
            let mut workspace = crate::workspace::Workspace::test_new("project");
            workspace.id = pane.workspace_id;
            if pane.private {
                workspace.mark_private_for_test();
            }
            let terminal_id = workspace.tabs[0]
                .terminal_id(workspace.tabs[0].root_pane)
                .unwrap()
                .clone();
            let mut terminal =
                crate::terminal::TerminalState::new(terminal_id.clone(), self.root.clone());
            terminal.set_detected_state(
                pane.agent
                    .as_deref()
                    .and_then(crate::detect::parse_agent_label),
                crate::detect::AgentState::Idle,
            );
            if let Some(session) = pane.agent_session {
                terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                    source: session.source,
                    agent: session.agent,
                    session_ref: crate::agent_resume::AgentSessionRef {
                        kind: session.kind,
                        value: session.value,
                        record_path: session.record_path,
                    },
                });
            }
            state.terminals.insert(terminal_id, terminal);
            state.workspaces.push(workspace);
        }
        let live = serde_json::to_string(&crate::session_search::active_sessions(&state)).unwrap();
        serde_json::from_str::<Value>(&respond(
            "search".into(),
            &serde_json::from_value(params).unwrap(),
            Sources {
                live: Box::new(move || live),
                catalog: Arc::clone(&self.catalog),
                now: Arc::new(Instant::now),
            },
        ))
        .unwrap()
    }
}

impl Drop for FixtureHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A resume command as this platform's shell takes it.
fn resume_command(argv: &[&str]) -> String {
    let argv: Vec<String> = argv.iter().map(|arg| (*arg).into()).collect();
    crate::platform::interactive_shell_command(&argv, "sh").unwrap()
}

fn claude_prompt(id: &str, cwd: &str, text: &str, timestamp: &str) -> Value {
    json!({"type": "user", "sessionId": id, "cwd": cwd, "gitBranch": "feature/search",
        "timestamp": timestamp, "message": {"role": "user", "content": text}})
}

#[test]
fn browse_reads_a_claude_session_and_offers_resume() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".claude/projects/-home-user-project/session-a.jsonl",
        &[
            claude_prompt(
                "session-a",
                &cwd,
                "Fix the keyboard",
                "2026-10-03T00:00:00.123Z",
            ),
            json!({"type": "ai-title", "aiTitle": "Keyboard focus", "sessionId": "session-a"}),
            claude_prompt("session-a", &cwd, "Check focus", "2026-10-03T01:00:00.456Z"),
        ],
    );
    home.catalog.refresh();

    let response = home.search_all(json!({}), vec![]);
    assert_eq!(
        response["result"],
        json!({
            "type": "server_search_sessions", "scanned": 1, "partial": false,
            "sessions": [{
                "key": {"agent": "claude", "kind": "id", "value": "session-a"},
                "agent": "claude", "cwd": cwd, "place_state": "present",
                "branch": "feature/search", "title": "Keyboard focus",
                "first_prompt": "Fix the keyboard", "recent_prompts": ["Fix the keyboard", "Check focus"],
                "started_at_ms": 1790985600123_u64, "last_active_at_ms": 1790989200456_u64,
                "labels": [], "state": "ended", "resume": {"command": resume_command(&["claude", "--resume", "session-a"]), "cwd": cwd},
                "headless": false, "subagent_count": 0, "why": null, "score": 0.0
            }]
        })
    );
}

fn codex_prompt(text: &str, timestamp: &str) -> Value {
    json!({"type": "response_item", "timestamp": timestamp, "payload": {
        "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]
    }})
}

fn by_key<'a>(response: &'a Value, key: &str) -> &'a Value {
    response["result"]["sessions"]
        .as_array()
        .expect("session rows")
        .iter()
        .find(|row| row["key"]["value"] == key)
        .unwrap_or_else(|| panic!("missing {key}: {response}"))
}

#[test]
fn browse_covers_codex_pi_and_both_prompt_histories() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(".codex/sessions/2026/10/03/rollout-2026-10-03-codex-a.jsonl", &[
        json!({"type": "session_meta", "timestamp": "2026-10-03T00:00:00Z",
            "payload": {"id": "codex-a", "cwd": cwd, "source": "exec", "git": {"branch": "feature/codex"}}}),
        codex_prompt("Review the keyboard", "2026-10-03T00:01:00Z"),
    ]);
    home.write(
        ".codex/session_index.jsonl",
        &[
            json!({"id": "codex-a", "thread_name": "Old name"}),
            json!({"id": "codex-a", "thread_name": "Keyboard review"}),
        ],
    );
    let pi_path = home.write(".pi/agent/sessions/--home-user-project--/2026-10-03_pi-a.jsonl", &[
        json!({"type": "session", "id": "pi-a", "cwd": cwd, "timestamp": "2026-10-03T00:00:00Z"}),
        json!({"type": "message", "timestamp": "2026-10-03T00:02:00Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "Check layout"}]}}),
    ]);
    home.write(".claude/history.jsonl", &[
        json!({"display": "Recover the old prompt", "project": cwd, "sessionId": "claude-gone", "timestamp": 1790985600000_u64}),
        json!({"display": "First legacy prompt", "project": cwd, "timestamp": 1790985600000_u64}),
        json!({"display": "Second legacy prompt", "project": cwd, "timestamp": 1790989200000_u64}),
    ]);
    home.write(
        ".codex/history.jsonl",
        &[
            json!({"session_id": "codex-gone", "ts": 1790985600, "text": "Recover another prompt"}),
            json!({"session_id": "codex-a", "ts": 1790985660, "text": "Review the keyboard"}),
        ],
    );
    home.catalog.refresh();

    let response = home.search_all(json!({}), vec![]);
    assert_eq!(response["result"]["scanned"], 5);
    assert_eq!(response["result"]["partial"], false);
    let codex = by_key(&response, "codex-a");
    assert_eq!(codex["title"], "Keyboard review");
    assert_eq!(codex["branch"], "feature/codex");
    assert_eq!(codex["recent_prompts"], json!(["Review the keyboard"]));
    assert_eq!(
        codex["resume"],
        json!({"command": resume_command(&["codex", "resume", "codex-a"]), "cwd": cwd})
    );
    let pi = by_key(&response, pi_path.to_str().unwrap());
    assert_eq!(pi["key"]["kind"], "path");
    assert_eq!(pi["first_prompt"], "Check layout");
    assert_eq!(
        pi["resume"]["command"],
        resume_command(&["pi", "--session", pi_path.to_str().unwrap()])
    );
    assert!(pi.get("title").is_none());
    for key in ["claude-gone", "codex-gone"] {
        let row = by_key(&response, key);
        assert_eq!(row["state"], "record_gone");
        assert_eq!(row["resume_blocked"], "record_gone");
        assert_eq!(row["resume"], Value::Null);
    }
    assert_eq!(by_key(&response, "claude-gone")["cwd"], cwd);
    assert_eq!(by_key(&response, "codex-gone")["cwd"], Value::Null);
    let day = by_key(&response, &format!("{cwd}|2026-10-03"));
    assert_eq!(day["key"]["kind"], "day");
    assert_eq!(
        day["recent_prompts"],
        json!(["First legacy prompt", "Second legacy prompt"])
    );
    assert_eq!(day["resume"], Value::Null);
}

fn live_pane(agent: &str, kind: &str, value: &str) -> Value {
    json!({
        "pane_id": "w1:p1", "terminal_id": "terminal-a", "workspace_id": "w1", "tab_id": "w1:t1",
        "focused": false, "agent": agent, "agent_status": "idle", "revision": 0,
        "label": "A pane label is not folded into search",
        "agent_session": {"agent": agent, "source": format!("herdr:{agent}"), "kind": kind, "value": value}
    })
}

#[test]
fn private_pane_session_is_omitted_from_results_and_counts() {
    let home = FixtureHome::new();
    let cwd = home.dir("work");
    home.write(
        ".claude/projects/work/session-a.jsonl",
        &[claude_prompt(
            "session-a",
            &cwd,
            "marked prompt",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.catalog.refresh();
    let mut pane = live_pane("claude", "id", "session-a");
    assert_eq!(
        home.search_all(json!({}), vec![pane.clone()])["result"]["scanned"],
        1
    );
    pane["private"] = true.into();
    pane["workspace_id"] = "w2".into();
    let both = home.search_all(
        json!({}),
        vec![pane.clone(), live_pane("claude", "id", "session-a")],
    );
    assert_eq!(both["result"]["scanned"], 1);
    assert_eq!(by_key(&both, "session-a")["live_pane_id"], "w1:p1");
    let result = home.search_all(json!({}), vec![pane]);
    assert_eq!(result["result"]["scanned"], 0);
    assert_eq!(result["result"]["sessions"], json!([]));
}

#[test]
fn moved_claude_session_keeps_its_key_and_live_state_blocks_resume() {
    let home = FixtureHome::new();
    let cwd = home.dir("projects/original");
    let original = home.write(
        ".claude/projects/original/session-a.jsonl",
        &[claude_prompt(
            "session-a",
            &cwd,
            "Original prompt",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.write(".claude/history.jsonl", &[
        json!({"display": "Original prompt", "project": cwd, "sessionId": "session-a", "timestamp": 1790985600000_u64}),
    ]);
    home.catalog.refresh();
    let before = home.search_all(json!({}), vec![]);
    assert_eq!(by_key(&before, "session-a")["state"], "ended");

    let ancestor = home.dir("projects/destination");
    let gone = format!("{ancestor}/removed/worktree");
    let moved = home
        .root
        .join(".claude/projects/destination/session-a.jsonl");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(original, &moved).unwrap();
    use std::io::Write;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(moved)
            .unwrap(),
        "{}",
        claude_prompt("session-a", &gone, "Resumed prompt", "2026-10-03T01:00:00Z")
    )
    .unwrap();
    home.catalog.refresh();

    let after = home.search_all(json!({}), vec![live_pane("codex", "id", "session-a")]);
    assert_eq!(after["result"]["sessions"].as_array().unwrap().len(), 1);
    let row = by_key(&after, "session-a");
    assert_eq!(row["state"], "ended");
    assert_eq!(row["cwd"], gone);
    assert_eq!(row["place_state"], "gone");
    assert_eq!(row["nearest_existing"], ancestor);
    assert_eq!(
        row["resume"],
        json!({"command": resume_command(&["claude", "--resume", "session-a"]), "cwd": ancestor})
    );
    assert!(row.get("resume_blocked").is_none());

    let live = home.search_all(json!({}), vec![live_pane("claude", "id", "session-a")]);
    let row = by_key(&live, "session-a");
    assert_eq!(row["state"], "live");
    assert_eq!(row["live_pane_id"], "w1:p1");
    assert_eq!(row["resume"], Value::Null);
    assert_eq!(row["resume_blocked"], "live");
    assert_eq!(row["labels"], json!([]));
}

#[test]
fn literal_or_scoring_explains_hits_and_hard_filters_use_session_windows() {
    let home = FixtureHome::new();
    let cwd = home.dir("Project");
    let prompts = [
        "Start here",
        "KEYBOARD sim [focus] breadcrumbs",
        "third",
        "fourth",
        "fifth",
        "sixth",
    ];
    let lines: Vec<_> = prompts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            claude_prompt(
                "all-terms",
                &cwd,
                text,
                &format!("2026-10-03T0{index}:00:00Z"),
            )
        })
        .collect();
    home.write(".claude/projects/project/all-terms.jsonl", &lines);
    home.write(
        ".claude/projects/project/some-terms.jsonl",
        &[claude_prompt(
            "some-terms",
            &cwd,
            "keyboard only",
            "2026-10-04T00:00:00Z",
        )],
    );
    home.write(
        ".claude/projects/project/unrelated.jsonl",
        &[claude_prompt(
            "unrelated",
            &cwd,
            "unrelated newest prompt",
            "2026-10-05T00:00:00Z",
        )],
    );
    home.catalog.refresh();

    let response = home.search_all(json!({"terms": ["keyboard", "sim"]}), vec![]);
    let rows = response["result"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["key"]["value"], "all-terms");
    assert_eq!(rows[1]["key"]["value"], "some-terms");
    assert!(rows[0]["score"].as_f64().unwrap() > rows[1]["score"].as_f64().unwrap());
    assert_eq!(
        rows[0]["why"],
        json!({"field": "prompt", "line": "KEYBOARD sim [focus] breadcrumbs", "terms": ["keyboard", "sim"]})
    );
    assert_eq!(
        rows[0]["recent_prompts"],
        json!(["fourth", "fifth", "sixth"])
    );
    assert_eq!(response["result"]["scanned"], 3);

    for (terms, field) in [
        (json!(["[focus]"]), "prompt"),
        (json!(["Start here"]), "first_prompt"),
        (json!(["feature/search"]), "branch"),
        (json!(["PROJECT"]), "cwd"),
    ] {
        let response = home.search_all(json!({"terms": terms}), vec![]);
        assert_eq!(by_key(&response, "all-terms")["why"]["field"], field);
    }
    let filtered = home.search_all(
        json!({"terms": ["keyboard", "sim"], "agent": "claude",
        "place": "pRoJeCt", "since_ms": 1790991000000_u64, "until_ms": 1790992800000_u64}),
        vec![],
    );
    assert_eq!(filtered["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        filtered["result"]["sessions"][0]["key"]["value"],
        "all-terms"
    );
    for params in [
        json!({"place": "missing-place"}),
        json!({"agent": "Claude"}),
        json!({"since_ms": 1791200000000_u64}),
        json!({"until_ms": 1790900000000_u64}),
    ] {
        assert_eq!(
            home.search_all(params, vec![])["result"]["sessions"],
            json!([])
        );
    }
    let limited = home.search_all(json!({"terms": ["keyboard", "sim"], "limit": 1}), vec![]);
    assert_eq!(limited["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        limited["result"]["sessions"][0]["key"]["value"],
        "all-terms"
    );
    let browse = home.search_all(
        json!({"terms": [], "include_headless": true, "embedding": [0.1]}),
        vec![],
    );
    assert_eq!(browse["result"]["sessions"][0]["key"]["value"], "unrelated");
    assert_eq!(browse["result"]["sessions"][0]["why"], Value::Null);
    assert_eq!(browse, home.search_all(json!({}), vec![]));
}

#[test]
fn search_excludes_injected_material_and_judges_both_harness_titles() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let mut meta = claude_prompt("claude-a", &cwd, "excluded-meta", "2026-10-03T00:01:00Z");
    meta["isMeta"] = json!(true);
    let mut compact = claude_prompt("claude-a", &cwd, "excluded-summary", "2026-10-03T00:02:00Z");
    compact["isCompactSummary"] = json!(true);
    home.write(".claude/projects/project/claude-a.jsonl", &[
        claude_prompt("claude-a", &cwd, "A genuine question", "2026-10-03T00:00:00Z"), meta, compact,
        json!({"type": "ai-title", "aiTitle": "Claude Code"}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": "excluded-assistant"}}),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "content": "excluded-tool"}, {"type": "text", "text": "excluded-companion"}
        ]}}),
        claude_prompt("claude-a", &cwd, "<command-message>clear</command-message><command-name>/clear</command-name>", "2026-10-03T00:03:00Z"),
    ]);
    home.write(
        ".claude/projects/project/claude-a/subagents/agent-child.jsonl",
        &[claude_prompt(
            "claude-child",
            &cwd,
            "delegated-child",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.write(".codex/sessions/2026/10/03/rollout-codex-a.jsonl", &[
        json!({"type": "session_meta", "payload": {"id": "codex-a", "cwd": cwd, "source": "cli"}}),
        codex_prompt("# AGENTS.md instructions excluded-preamble", "2026-10-03T00:00:00Z"),
        codex_prompt("<environment_context>excluded-environment</environment_context>", "2026-10-03T00:00:00Z"),
        codex_prompt("Another genuine question", "2026-10-03T00:01:00Z"),
        json!({"type": "event_msg", "payload": {"type": "user_message", "message": "excluded-duplicate-event"}}),
        json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "excluded-output"}]}}),
    ]);
    for (id, source) in [
        ("review-child", json!({"subagent": "review"})),
        (
            "spawn-child",
            json!({"subagent": {"thread_spawn": {"parent_thread_id": "codex-a"}}}),
        ),
    ] {
        home.write(&format!(".codex/sessions/2026/10/03/rollout-{id}.jsonl"), &[
            json!({"type": "session_meta", "payload": {"id": id, "cwd": cwd, "source": source, "parent_thread_id": "codex-a"}}),
            codex_prompt("delegated-subagent", "2026-10-03T00:00:00Z"),
        ]);
    }
    home.write(
        ".codex/session_index.jsonl",
        &[
            json!({"id": "codex-a", "thread_name": "Useful old title"}),
            json!({"id": "codex-a", "thread_name": "ANOTHER genuine question"}),
        ],
    );
    home.write(".codex/history.jsonl", &[
        json!({"session_id": "review-child", "ts": 1790985600, "text": "delegated-child-history"}),
        json!({"session_id": "codex-a", "ts": 1790985600, "text": "<user_instructions>excluded-history</user_instructions>"}),
    ]);
    home.write(".claude/history.jsonl", &[
        json!({"sessionId": "claude-a", "project": cwd, "timestamp": 1790985600000_u64, "display": "<system-reminder>excluded-history</system-reminder>"}),
    ]);
    home.write(
        "logbook.jsonl",
        &[
            folding::reported("claude", "claude-a", "w1:p1", &cwd, 1790985600000),
            folding::reported("codex", "codex-a", "w1:p2", &cwd, 1790985600000),
        ],
    );
    home.catalog.refresh();

    let browse = home.search(json!({}), vec![]);
    assert_eq!(browse["result"]["sessions"].as_array().unwrap().len(), 2);
    for id in ["claude-a", "codex-a"] {
        let row = by_key(&browse, id);
        assert!(row.get("title").is_none());
        assert_eq!(row["headless"], false);
        assert!(row.get("parent").is_none());
        assert!(row.get("outside").is_none());
    }
    assert_eq!(
        home.search_all(json!({"terms": ["genuine"]}), vec![])["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        home.search(json!({"terms": ["excluded", "command-name"]}), vec![])["result"]["sessions"],
        json!([])
    );
    assert_eq!(
        home.search_all(json!({"terms": ["excluded", "command-name"]}), vec![])["result"]
            ["sessions"],
        json!([])
    );

    home.write(
        ".codex/session_index.jsonl",
        &[json!({"id": "codex-a", "thread_name": "Project synthesis"})],
    );
    home.catalog.refresh();
    let renamed = home.search_all(json!({"terms": ["synthesis"]}), vec![]);
    assert_eq!(
        by_key(&renamed, "codex-a")["why"],
        json!({"field": "title", "line": "Project synthesis", "terms": ["synthesis"]})
    );
}

#[test]
fn older_zstd_rollouts_are_searchable_and_resumable_by_id() {
    let home = FixtureHome::new();
    let path = home.write(
        ".codex/sessions/2025/01/01/rollout-compressed-a.jsonl.zst",
        &[],
    );
    // Two concatenated frames; codex.jsonl holds the uncompressed source.
    std::fs::write(path, include_bytes!("fixtures/codex.jsonl.zst")).unwrap();
    home.catalog.refresh();
    let response = home.search_all(json!({"terms": ["archived"]}), vec![]);
    let row = by_key(&response, "compressed-a");
    assert_eq!(response["result"]["partial"], false);
    assert_eq!(row["first_prompt"], "Find the archived keyboard work");
    assert_eq!(row["branch"], "archive");
    assert_eq!(row["started_at_ms"], 1735689600000_u64);
    assert_eq!(row["last_active_at_ms"], 1735689720000_u64);
    assert_eq!(
        row["recent_prompts"],
        json!([
            "Find the archived keyboard work",
            "Read the second frame too"
        ])
    );
    assert_eq!(
        row["resume"]["command"],
        resume_command(&["codex", "resume", "compressed-a"])
    );
}

#[test]
fn the_request_deadline_includes_a_stalled_app() {
    let home = FixtureHome::new();
    home.catalog.refresh();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let began = std::time::Instant::now();
    let response = respond_with_budget(
        "search".into(),
        &ServerSearchSessionsParams::default(),
        Sources {
            live: Box::new(move || {
                let _ = held.recv_timeout(Duration::from_secs(2));
                json!([]).to_string()
            }),
            catalog: Arc::clone(&home.catalog),
            now: Arc::new(Instant::now),
        },
        Duration::from_millis(100),
    );
    drop(release);
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "request waited out the app"
    );
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["result"]["partial"], true);
    assert_eq!(response["result"]["sessions"], json!([]));
}

#[test]
fn a_scan_deadline_preserves_the_rows_already_found() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    for (id, at) in [
        ("older", "2026-10-03T00:00:00Z"),
        ("newer", "2026-10-04T00:00:00Z"),
    ] {
        home.write(
            &format!(".claude/projects/project/{id}.jsonl"),
            &[claude_prompt(id, &cwd, "Find me", at)],
        );
    }
    home.catalog.refresh();
    assert_eq!(
        home.search_all(json!({}), vec![])["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let ticks = std::sync::atomic::AtomicUsize::new(0);
    let start = Instant::now();
    let response = respond_with_budget(
        "search".into(),
        &ServerSearchSessionsParams {
            include_headless: Some(true),
            ..Default::default()
        },
        Sources {
            live: Box::new(|| json!([]).to_string()),
            catalog: Arc::clone(&home.catalog),
            now: Arc::new(move || {
                // Allow the ownership fold and one row; the following row
                // encounters an expired scan deadline.
                if ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 6 {
                    start
                } else {
                    start + Duration::from_secs(10)
                }
            }),
        },
        Duration::from_secs(2),
    );
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["result"]["partial"], true);
    assert_eq!(response["result"]["scanned"], 1);
    assert_eq!(response["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(response["result"]["sessions"][0]["key"]["value"], "newer");
}

#[test]
fn timed_out_searches_keep_their_permits_until_the_work_finishes() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let home = FixtureHome::new();
    home.catalog.refresh();
    let started = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let mut callers = Vec::new();
    for _ in 0..2 {
        let started = Arc::clone(&started);
        let entered = entered_tx.clone();
        let held = Arc::clone(&release_rx);
        let catalog = Arc::clone(&home.catalog);
        callers.push(std::thread::spawn(move || {
            respond_with_budget(
                "search".into(),
                &ServerSearchSessionsParams::default(),
                Sources {
                    live: Box::new(move || {
                        started.fetch_add(1, Ordering::SeqCst);
                        entered.send(()).unwrap();
                        let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(5));
                        json!([]).to_string()
                    }),
                    catalog,
                    now: Arc::new(Instant::now),
                },
                Duration::from_millis(200),
            )
        }));
    }
    for _ in 0..2 {
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    for caller in callers {
        let response: Value = serde_json::from_str(&caller.join().unwrap()).unwrap();
        assert_eq!(response["result"]["partial"], true);
    }
    assert_eq!(permits().available_permits(), 0);
    let counted = Arc::clone(&started);
    let third = respond_with_budget(
        "search".into(),
        &ServerSearchSessionsParams::default(),
        Sources {
            live: Box::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                String::new()
            }),
            catalog: Arc::clone(&home.catalog),
            now: Arc::new(Instant::now),
        },
        Duration::from_millis(100),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&third).unwrap()["result"]["partial"],
        true
    );
    assert_eq!(started.load(Ordering::SeqCst), 2);
    for _ in 0..2 {
        release_tx.send(()).unwrap();
    }
    let until = Instant::now() + Duration::from_secs(2);
    while permits().available_permits() != 2 {
        assert!(
            Instant::now() < until,
            "finished searches did not release permits"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        home.search_all(json!({}), vec![])["result"]["partial"],
        false
    );
    assert_eq!(
        started.load(Ordering::SeqCst),
        2,
        "an expired queued search ran later"
    );
}

#[test]
fn cached_records_refresh_by_mtime_and_size_and_deleted_records_use_history() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let path = home.write(
        ".claude/projects/project/cache-a.jsonl",
        &[claude_prompt(
            "cache-a",
            &cwd,
            "alpha",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.write(".claude/history.jsonl", &[
        json!({"sessionId": "cache-a", "project": cwd, "display": "history survives", "timestamp": 1790900000000_u64}),
    ]);
    home.catalog.refresh();
    assert_eq!(
        by_key(
            &home.search_all(json!({"terms": ["alpha"]}), vec![]),
            "cache-a"
        )["state"],
        "ended"
    );
    let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
    let original = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, original.replace("alpha", "bravo")).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_modified(stamp).unwrap();
    home.catalog.refresh();
    // With the same path, mtime and size, maintenance and queries reuse the
    // parsed record. A reader that opens every file again would return bravo.
    assert_eq!(
        home.search_all(json!({"terms": ["bravo"]}), vec![])["result"]["sessions"],
        json!([])
    );
    file.set_modified(stamp + Duration::from_secs(1)).unwrap();
    home.catalog.refresh();
    assert_eq!(
        by_key(
            &home.search_all(json!({"terms": ["bravo"]}), vec![]),
            "cache-a"
        )["state"],
        "ended"
    );
    assert_eq!(
        home.search_all(json!({"terms": ["alpha"]}), vec![])["result"]["sessions"],
        json!([])
    );
    use std::io::Write;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap(),
        "{}",
        claude_prompt("cache-a", &cwd, "grown prompt", "2026-10-04T00:00:00Z")
    )
    .unwrap();
    file.set_modified(stamp + Duration::from_secs(1)).unwrap();
    assert_eq!(
        home.search_all(json!({"terms": ["grown"]}), vec![])["result"]["sessions"],
        json!([])
    );
    home.catalog.refresh();
    assert_eq!(
        by_key(
            &home.search_all(json!({"terms": ["grown"]}), vec![]),
            "cache-a"
        )["last_active_at_ms"],
        1791072000000_u64
    );
    drop(file);
    std::fs::remove_file(&path).unwrap();
    home.catalog.refresh();
    let gone = home.search_all(json!({}), vec![]);
    let row = by_key(&gone, "cache-a");
    assert_eq!(row["state"], "record_gone");
    assert_eq!(row["resume_blocked"], "record_gone");
    assert_eq!(row["first_prompt"], "history survives");
    assert_eq!(row["recent_prompts"], json!(["history survives"]));
    let live = home.search_all(json!({}), vec![live_pane("claude", "id", "cache-a")]);
    assert_eq!(by_key(&live, "cache-a")["state"], "live");
}

#[test]
fn resume_uses_existing_ancestors_for_codex_and_pi_and_blocks_unknown_places() {
    let home = FixtureHome::new();
    let ancestor = home.dir("projects");
    let gone = format!("{ancestor}/removed/worktree");
    home.write(".codex/sessions/2026/10/03/rollout-codex-a.jsonl", &[
        json!({"type": "session_meta", "payload": {"id": "codex-a", "cwd": gone, "source": "cli"}}),
    ]);
    home.write(
        ".codex/sessions/2026/10/03/rollout-unknown.jsonl",
        &[json!({"type": "session_meta", "payload": {"id": "unknown", "source": "cli"}})],
    );
    let pi = home.write(".pi/agent/sessions/project/with space.jsonl", &[
        json!({"type": "session", "id": "pi-a", "cwd": gone, "timestamp": "2026-10-03T00:00:00Z"})
    ]);
    home.catalog.refresh();
    let response = home.search_all(json!({}), vec![]);
    for key in ["codex-a", pi.to_str().unwrap()] {
        let row = by_key(&response, key);
        assert_eq!(row["state"], "ended");
        assert_eq!(row["place_state"], "gone");
        assert_eq!(row["nearest_existing"], ancestor);
        assert_eq!(row["resume"]["cwd"], ancestor);
        assert!(row.get("resume_blocked").is_none());
    }
    let unknown = by_key(&response, "unknown");
    assert_eq!(unknown["cwd"], Value::Null);
    assert_eq!(unknown["resume"], Value::Null);
    assert_eq!(unknown["resume_blocked"], "folder_gone");
    let live = home.search_all(
        json!({}),
        vec![live_pane("pi", "path", pi.to_str().unwrap())],
    );
    assert_eq!(by_key(&live, pi.to_str().unwrap())["live_pane_id"], "w1:p1");
}

#[test]
fn browse_defaults_to_fifty_and_caps_the_requested_limit_at_two_hundred() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let history: Vec<_> = (0..201)
        .map(|index| {
            json!({
                "sessionId": format!("session-{index:03}"), "project": cwd,
                "display": format!("Prompt {index}"), "timestamp": 1790985600000_u64 + index * 1000
            })
        })
        .collect();
    home.write(".claude/history.jsonl", &history);
    home.catalog.refresh();
    for (params, count) in [
        (json!({}), 50),
        (json!({"limit": 999}), 200),
        (json!({"limit": 0}), 0),
    ] {
        let response = home.search_all(params, vec![]);
        assert_eq!(response["result"]["scanned"], 201);
        assert_eq!(
            response["result"]["sessions"].as_array().unwrap().len(),
            count
        );
        if count > 0 {
            assert_eq!(
                response["result"]["sessions"][0]["key"]["value"],
                "session-200"
            );
        }
    }
}

#[test]
fn a_cold_catalog_is_partial_and_an_indexed_empty_catalog_is_complete() {
    let home = FixtureHome::new();
    let response = respond_with_budget(
        "search".into(),
        &ServerSearchSessionsParams::default(),
        Sources {
            live: Box::new(|| json!([]).to_string()),
            catalog: Arc::clone(&home.catalog),
            now: Arc::new(Instant::now),
        },
        Duration::from_millis(100),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap()["result"]["partial"],
        true
    );
    home.catalog.refresh();
    assert_eq!(
        home.search_all(json!({}), vec![])["result"]["partial"],
        false
    );
}

#[test]
fn an_unavailable_app_cannot_turn_a_live_session_into_a_resume_offer() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".claude/projects/project/session-a.jsonl",
        &[claude_prompt(
            "session-a",
            &cwd,
            "Find me",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.catalog.refresh();
    let response = respond(
        "search".into(),
        &ServerSearchSessionsParams::default(),
        Sources {
            live: Box::new(|| {
                json!({"id": "panes", "error": {"code": "server_unavailable", "message": "app unavailable"}}).to_string()
            }),
            catalog: Arc::clone(&home.catalog),
            now: Arc::new(Instant::now),
        },
    );
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["error"]["code"], "server_unavailable");
    assert!(response.get("result").is_none());
}

#[test]
fn long_prompts_are_searchable_beyond_previews_and_why_keeps_the_matching_text() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let text = format!("{}終点 keyboard", "İ fox 🦊 ".repeat(200));
    home.write(
        ".claude/projects/project/session-a.jsonl",
        &[claude_prompt(
            "session-a",
            &cwd,
            &text,
            "2026-10-03T00:00:00Z",
        )],
    );
    home.catalog.refresh();
    let response = home.search_all(json!({"terms": ["終点"]}), vec![]);
    let row = by_key(&response, "session-a");
    assert!(row["first_prompt"].as_str().unwrap().chars().count() <= 401);
    assert!(row["recent_prompts"][0].as_str().unwrap().chars().count() <= 241);
    assert!(!row["first_prompt"].as_str().unwrap().contains("終点"));
    assert!(row["why"]["line"].as_str().unwrap().contains("終点"));
    assert_eq!(row["why"]["field"], "prompt");
    assert_eq!(row["why"]["terms"], json!(["終点"]));
    assert_eq!(
        home.search_all(
            json!({"terms": ["pane label"]}),
            vec![live_pane("claude", "id", "session-a")]
        )["result"]["sessions"],
        json!([])
    );
}

#[test]
fn appended_codex_metadata_keeps_the_original_prompt_and_session_window() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let path = home.write(
        ".codex/sessions/2026/10/03/rollout-codex-a.jsonl",
        &[
            json!({"type": "session_meta", "timestamp": "2026-10-03T00:00:00Z",
            "payload": {"id": "codex-a", "cwd": cwd, "source": "cli"}}),
            codex_prompt("Original question", "2026-10-03T00:01:00Z"),
        ],
    );
    home.catalog.refresh();
    let before = home.search_all(json!({}), vec![]);
    assert_eq!(
        by_key(&before, "codex-a")["first_prompt"],
        "Original question"
    );
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type": "session_meta", "timestamp": "2026-10-04T00:00:00Z",
        "payload": {"id": "codex-a", "cwd": cwd, "source": "cli"}})
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        codex_prompt("Continued question", "2026-10-04T00:01:00Z")
    )
    .unwrap();
    drop(file);
    home.catalog.refresh();
    let after = home.search_all(json!({}), vec![]);
    let row = by_key(&after, "codex-a");
    assert_eq!(row["first_prompt"], "Original question");
    assert_eq!(
        row["recent_prompts"],
        json!(["Original question", "Continued question"])
    );
    assert_eq!(row["started_at_ms"], 1790985600000_u64);
    assert_eq!(row["last_active_at_ms"], 1791072060000_u64);
}

#[test]
fn search_sessions_excludes_injected_turns_and_normalizes_claude_commands() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let injections = [
        "<subagent_notification>{\"agent_id\":\"child\",\"status\":{\"completed\":\"injected-result\"}}</subagent_notification>",
        "<recommended_plugins>injected-plugins</recommended_plugins>",
        "<codex_internal_context source=\"goal\">injected-context</codex_internal_context>",
        "<skill><name>example</name><path>/workspace/skill.md</path>injected-skill</skill>",
        "<user_action><context>Review requested</context><action>review</action><results>injected-review</results></user_action>",
    ];
    let mut codex = vec![
        json!({"type": "session_meta", "payload": {"id": "codex-a", "cwd": cwd, "source": "cli"}}),
    ];
    codex.extend(
        injections
            .iter()
            .map(|text| codex_prompt(text, "2026-10-03T00:00:00Z")),
    );
    codex.push(codex_prompt(
        "Actual keyboard request",
        "2026-10-03T00:01:00Z",
    ));
    home.write(".codex/sessions/2026/10/03/rollout-codex-a.jsonl", &codex);
    home.write(
        ".codex/history.jsonl",
        &injections
            .iter()
            .map(|text| json!({"session_id": "codex-a", "ts": 1790985600, "text": text}))
            .collect::<Vec<_>>(),
    );
    home.write(".claude/projects/project/claude-a.jsonl", &[
        claude_prompt("claude-a", &cwd, "<local-command-caveat>injected-caveat</local-command-caveat>", "2026-10-03T00:00:00Z"),
        claude_prompt("claude-a", &cwd, "<command-name>/inspect</command-name><command-message>inspect</command-message><command-args>the parser</command-args>", "2026-10-03T00:01:00Z"),
        claude_prompt("claude-a", &cwd, "<command-message>inspect</command-message><command-name>/inspect</command-name><command-args>the cache</command-args>", "2026-10-03T00:02:00Z"),
    ]);
    home.catalog.refresh();
    let browse = home.search_all(json!({}), vec![]);
    assert_eq!(
        by_key(&browse, "codex-a")["first_prompt"],
        "Actual keyboard request"
    );
    assert_eq!(
        by_key(&browse, "codex-a")["recent_prompts"],
        json!(["Actual keyboard request"])
    );
    assert_eq!(
        by_key(&browse, "claude-a")["first_prompt"],
        "/inspect the parser"
    );
    assert_eq!(
        by_key(&browse, "claude-a")["recent_prompts"],
        json!(["/inspect the parser", "/inspect the cache"])
    );
    assert_eq!(
        home.search_all(
            json!({"terms": ["injected", "command-name", "subagent_notification"]}),
            vec![]
        )["result"]["sessions"],
        json!([])
    );
    let found = home.search_all(json!({"terms": ["parser"]}), vec![]);
    assert_eq!(
        by_key(&found, "claude-a")["why"]["line"],
        "/inspect the parser"
    );
}

#[test]
fn search_sessions_retained_reference_is_not_an_active_occupant() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".claude/projects/project/claude-a.jsonl",
        &[claude_prompt(
            "claude-a",
            &cwd,
            "Actual request",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.catalog.refresh();
    let mut retained = live_pane("claude", "id", "claude-a");
    retained["agent"] = json!("codex");
    let response = home.search_all(json!({}), vec![retained]);
    let row = by_key(&response, "claude-a");
    assert_eq!(row["state"], "ended");
    assert!(row["resume"].is_object());
    assert!(row.get("live_pane_id").is_none());
    assert!(row.get("resume_blocked").is_none());
}

#[test]
fn search_sessions_reads_live_identity_while_a_terminal_core_is_locked() {
    for count in [1, 80] {
        let home = FixtureHome::new();
        let cwd = home.dir("project");
        home.write(
            ".claude/projects/project/claude-a.jsonl",
            &[claude_prompt(
                "claude-a",
                &cwd,
                "Actual request",
                "2026-10-03T00:00:00Z",
            )],
        );
        home.catalog.refresh();
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let app_thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let _entered = runtime.enter();
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let mut app = crate::app::App::new(
                &crate::config::Config::default(),
                crate::app::AppPolicy::TEST,
                None,
                rx,
                crate::api::EventHub::default(),
            );
            let mut ws = crate::workspace::Workspace::test_new("project");
            ws.id = "w1".into();
            for _ in 1..count {
                ws.test_split(ratatui::layout::Direction::Vertical);
            }
            let root = ws.tabs[0].root_pane;
            let root_terminal = ws.tabs[0].terminal_id(root).unwrap().clone();
            app.state.workspaces = vec![ws];
            app.state.ensure_test_terminals();
            for (id, terminal) in &mut app.state.terminals {
                terminal.set_detected_state(
                    Some(crate::detect::Agent::Claude),
                    crate::detect::AgentState::Idle,
                );
                terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                    source: "herdr:claude".into(),
                    agent: "claude".into(),
                    session_ref: crate::agent_resume::AgentSessionRef::id(
                        if *id == root_terminal {
                            "claude-a".into()
                        } else {
                            format!("session-{id}")
                        },
                    )
                    .unwrap(),
                });
                app.terminal_runtimes.insert(
                    id.clone(),
                    crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"populated"),
                );
            }
            let (release, held) = app
                .terminal_runtimes
                .get(&root_terminal)
                .unwrap()
                .test_hold_core();
            ready_tx.send(release).unwrap();
            let request = api_rx.blocking_recv().unwrap();
            let response = handle_active_session_snapshot(&request.request, &app.state)
                .unwrap_or_else(|| {
                    app.handle_api_request_after_internal_events_drained(request.request)
                });
            let _ = request.respond_to.send(response);
            held.join().unwrap();
        });
        let release = ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let response = respond(
            "search".into(),
            &ServerSearchSessionsParams::default(),
            Sources {
                live: Box::new(move || live_sessions(&api_tx)),
                catalog: Arc::clone(&home.catalog),
                now: Arc::new(Instant::now),
            },
        );
        release.send(()).unwrap();
        app_thread.join().unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            by_key(&response, "claude-a")["state"],
            "live",
            "{count} panes"
        );
        assert_eq!(by_key(&response, "claude-a")["live_pane_id"], "w1:p1");
    }
}

#[test]
fn search_sessions_bad_records_do_not_hide_history_or_wait_for_impossible_completion() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".claude/projects/project/valid.jsonl",
        &[claude_prompt(
            "valid",
            &cwd,
            "Readable session",
            "2026-10-03T00:00:00Z",
        )],
    );
    home.write(".claude/history.jsonl", &[
        json!({"sessionId": "claude-gone", "project": cwd, "display": "Claude history", "timestamp": 1790985600000_u64}),
        json!({"project": cwd, "display": "Legacy history", "timestamp": 1790985600000_u64}),
    ]);
    home.write(
        ".codex/history.jsonl",
        &[json!({"session_id": "codex-gone", "ts": 1790985600, "text": "Codex history"})],
    );
    let archive = home.write(
        ".codex/sessions/2025/01/01/rollout-compressed-a.jsonl.zst",
        &[],
    );
    std::fs::write(&archive, include_bytes!("fixtures/codex.jsonl.zst")).unwrap();
    home.catalog.refresh();
    assert_eq!(
        home.search_all(json!({}), vec![])["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    std::fs::write(&archive, b"invalid zstd").unwrap();
    let oversized = home.write(".claude/projects/project/oversized.jsonl", &[]);
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(crate::prompt_trail::MAX_LINE_BYTES as u64 + 1)
        .unwrap();
    for _ in 0..2 {
        home.catalog.refresh();
        let began = Instant::now();
        let response = home.search_all(json!({}), vec![]);
        let elapsed = began.elapsed();
        assert_eq!(response["result"]["sessions"].as_array().unwrap().len(), 4);
        for key in ["claude-gone", "codex-gone", &format!("{cwd}|2026-10-03")] {
            assert_eq!(by_key(&response, key)["state"], "record_gone");
        }
        assert_eq!(by_key(&response, "valid")["state"], "ended");
        assert!(
            elapsed < Duration::from_secs(1),
            "finished refresh held query for {elapsed:?}"
        );
        assert_eq!(response["result"]["partial"], true);
    }
    std::fs::remove_file(oversized).unwrap();
    std::fs::write(archive, include_bytes!("fixtures/codex.jsonl.zst")).unwrap();
    home.catalog.refresh();
    let repaired = home.search_all(json!({}), vec![]);
    assert_eq!(repaired["result"]["partial"], false);
    assert_eq!(by_key(&repaired, "compressed-a")["state"], "ended");
}

fn skippable_frames_preserve_session(leading: bool) {
    for magic in 0x184d2a50_u32..=0x184d2a5f {
        let home = FixtureHome::new();
        let path = home.write(
            ".codex/sessions/2025/01/01/rollout-compressed-a.jsonl.zst",
            &[],
        );
        let archive = include_bytes!("fixtures/codex.jsonl.zst");
        std::fs::write(&path, archive).unwrap();
        home.catalog.refresh();
        let expected = home.search_all(json!({}), vec![]);
        assert_eq!(expected["result"]["sessions"].as_array().unwrap().len(), 1);
        let payload: &[u8] = if magic == 0x184d2a50 {
            b""
        } else {
            b"metadata\x00\xff"
        };
        let mut metadata = magic.to_le_bytes().to_vec();
        metadata.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        metadata.extend_from_slice(payload);
        let bytes = if leading {
            [metadata.as_slice(), archive].concat()
        } else {
            [archive.as_slice(), metadata.as_slice()].concat()
        };
        std::fs::write(path, bytes).unwrap();
        home.catalog.refresh();
        assert_eq!(
            home.search_all(json!({}), vec![]),
            expected,
            "magic {magic:x}, leading={leading}"
        );
    }
}

#[test]
fn search_sessions_zstd_skippable_leading_frames_preserve_prompts() {
    skippable_frames_preserve_session(true);
}

#[test]
fn search_sessions_zstd_skippable_trailing_frames_preserve_prompts() {
    skippable_frames_preserve_session(false);
}

#[test]
fn search_sessions_queued_ask_in_history_and_record_is_listed_once() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".claude/projects/project/session-q.jsonl",
        &[
            claude_prompt(
                "session-q",
                &cwd,
                "Start tracing",
                "2026-10-03T00:00:00.000Z",
            ),
            json!({"type": "attachment", "sessionId": "session-q", "cwd": cwd,
                "timestamp": "2026-10-03T00:00:20.000Z",
                "attachment": {"type": "queued_command", "commandMode": "prompt",
                    "origin": {"kind": "human"}, "prompt": "Inspect the buffer"}}),
        ],
    );
    // The harness's own prompt history holds both asks, dated when typed.
    home.write(".claude/history.jsonl", &[
        json!({"display": "Start tracing", "project": cwd, "sessionId": "session-q", "timestamp": 1790985600000_u64}),
        json!({"display": "Inspect the buffer", "project": cwd, "sessionId": "session-q", "timestamp": 1790985610000_u64}),
    ]);
    home.catalog.refresh();
    let response = home.search_all(json!({}), vec![]);
    let row = by_key(&response, "session-q");
    assert_eq!(
        row["recent_prompts"],
        json!(["Start tracing", "Inspect the buffer"])
    );
}

fn agy_user_explicit(content: &str, created_at: &str) -> Value {
    json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "timestamp": Value::Null,
        "created_at": created_at,
        "content": content
    })
}

#[test]
fn agy_sessions_and_history_are_searchable_clean_and_resumable() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    let mut second_prompt = agy_user_explicit(
        "<USER_REQUEST>\nCheck the beacon\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nmore-excluded-metadata\n</ADDITIONAL_METADATA>",
        "2026-10-03T01:00:00.500Z",
    );
    second_prompt["timestamp"] = json!("not-a-timestamp");
    home.write(
        ".gemini/antigravity-cli/brain/agy-a/.system_generated/logs/transcript_full.jsonl",
        &[
            agy_user_explicit(
                "<USER_REQUEST>\nFix the relay\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nexcluded-metadata\n</ADDITIONAL_METADATA>",
                "2026-10-03T00:00:00.100Z",
            ),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-10-03T00:01:00.200Z",
                "thinking": "excluded-thinking",
                "content": "excluded-assistant",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "excluded-tool"}}]
            }),
            json!({
                "step_index": 2,
                "source": "SYSTEM",
                "type": "USER_INPUT",
                "created_at": "2026-10-03T00:02:00.000Z",
                "content": "excluded-system-input"
            }),
            second_prompt,
        ],
    );
    // Truncated transcript.jsonl alone and invalid brain directory names must never be indexed.
    home.write(
        ".gemini/antigravity-cli/brain/agy-truncated-only/.system_generated/logs/transcript.jsonl",
        &[agy_user_explicit(
            "excluded-truncated-transcript",
            "2026-10-03T00:00:00Z",
        )],
    );
    for invalid_dir in [".hidden-agy", "-leading-dash", "has space"] {
        home.write(
            &format!(
                ".gemini/antigravity-cli/brain/{invalid_dir}/.system_generated/logs/transcript_full.jsonl"
            ),
            &[agy_user_explicit("excluded-invalid-dir", "2026-10-03T00:00:00Z")],
        );
    }
    home.write(
        ".gemini/antigravity-cli/history.jsonl",
        &[
            json!({
                "display": "<USER_REQUEST>\nFix the relay\n</USER_REQUEST>\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>",
                "timestamp": 1790985600100_u64,
                "workspace": cwd,
                "conversationId": "  agy-a  "
            }),
            json!({
                "display": "Check the beacon",
                "timestamp": 1790989200500_u64,
                "workspace": "",
                "conversationId": "agy-a"
            }),
            json!({
                "display": "/clear",
                "timestamp": 1790985605000_u64,
                "workspace": cwd,
                "conversationId": "agy-a",
                "type": "slash_command"
            }),
            json!({
                "display": "excluded-missing-id",
                "timestamp": 1790985610000_u64,
                "workspace": cwd
            }),
            json!({
                "display": "excluded-empty-id",
                "timestamp": 1790985610000_u64,
                "workspace": cwd,
                "conversationId": "   "
            }),
            json!({
                "display": "excluded-traversal-id",
                "timestamp": 1790985610000_u64,
                "workspace": cwd,
                "conversationId": "../example"
            }),
            json!({
                "display": "   ",
                "timestamp": 1790985610000_u64,
                "workspace": cwd,
                "conversationId": "agy-empty-display"
            }),
            json!({
                "display": "Recover deleted transcript",
                "timestamp": 1790985620000_u64,
                "workspace": cwd,
                "conversationId": "agy-gone"
            }),
        ],
    );
    home.catalog.refresh();

    let browse = home.search(json!({}), vec![]);
    assert_eq!(browse["result"]["partial"], false);
    assert_eq!(browse["result"]["scanned"], 2);
    assert_eq!(browse["result"]["sessions"].as_array().unwrap().len(), 2);

    let expected_resume = crate::platform::interactive_shell_command(
        &["agy".into(), "--conversation".into(), "agy-a".into()],
        "sh",
    )
    .unwrap();
    let agy = by_key(&browse, "agy-a");
    assert_eq!(agy["agent"], "agy");
    assert_eq!(agy["cwd"], cwd);
    assert_eq!(agy["place_state"], "present");
    assert_eq!(agy["first_prompt"], "Fix the relay");
    assert_eq!(
        agy["recent_prompts"],
        json!(["Fix the relay", "Check the beacon"])
    );
    assert_eq!(agy["started_at_ms"], 1790985600100_u64);
    assert_eq!(agy["last_active_at_ms"], 1790989200500_u64);
    assert_eq!(agy["state"], "ended");
    assert_eq!(
        agy["resume"],
        json!({"command": expected_resume, "cwd": cwd})
    );
    assert_eq!(agy["headless"], false);

    let gone = by_key(&browse, "agy-gone");
    assert_eq!(gone["agent"], "agy");
    assert_eq!(gone["cwd"], cwd);
    assert_eq!(gone["first_prompt"], "Recover deleted transcript");
    assert_eq!(gone["state"], "record_gone");
    assert_eq!(gone["resume_blocked"], "record_gone");
    assert_eq!(gone["resume"], Value::Null);

    assert_eq!(
        home.search_all(
            json!({"terms": ["excluded", "/clear", "agy-empty-display"]}),
            vec![]
        )["result"]["sessions"],
        json!([])
    );

    let hit = home.search(json!({"terms": ["beacon"], "agent": "agy"}), vec![]);
    assert_eq!(by_key(&hit, "agy-a")["why"]["line"], "Check the beacon");

    let live = home.search(json!({}), vec![live_pane("agy", "id", "agy-a")]);
    assert_eq!(by_key(&live, "agy-a")["state"], "live");
    assert_eq!(by_key(&live, "agy-a")["resume_blocked"], "live");
}

#[test]
fn agy_empty_transcript_preserves_interactive_history_and_cwd() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".gemini/antigravity-cli/brain/agy-empty/.system_generated/logs/transcript_full.jsonl",
        &[],
    );
    home.write(
        ".gemini/antigravity-cli/history.jsonl",
        &[
            json!({
                "display": "Interactive prompt before flush",
                "timestamp": 1790985600100_u64,
                "workspace": cwd,
                "conversationId": "agy-empty"
            }),
            json!({
                "display": "Follow-up without workspace",
                "timestamp": 1790985605100_u64,
                "workspace": "",
                "conversationId": "agy-empty"
            }),
        ],
    );
    home.catalog.refresh();

    let visible = home.search(json!({}), vec![]);
    assert_eq!(visible["result"]["sessions"].as_array().unwrap().len(), 1);
    let row = by_key(&visible, "agy-empty");
    assert_eq!(row["headless"], false);
    assert_eq!(row["state"], "ended");
    assert_eq!(row["cwd"], cwd);
    assert_eq!(row["first_prompt"], "Interactive prompt before flush");
    assert_eq!(
        row["recent_prompts"],
        json!([
            "Interactive prompt before flush",
            "Follow-up without workspace"
        ])
    );
}

#[test]
fn agy_reconciles_cross_second_prompts_without_collapsing_repeats() {
    let home = FixtureHome::new();
    let cwd = home.dir("project");
    home.write(
        ".gemini/antigravity-cli/brain/agy-boundary/.system_generated/logs/transcript_full.jsonl",
        &[
            agy_user_explicit(
                "<USER_REQUEST>\nCross boundary\n</USER_REQUEST>",
                "2026-10-03T00:00:01.000Z",
            ),
            agy_user_explicit(
                "<USER_REQUEST>\nRepeat fast\n</USER_REQUEST>",
                "2026-10-03T00:00:05.050Z",
            ),
            agy_user_explicit(
                "<USER_REQUEST>\nRepeat fast\n</USER_REQUEST>",
                "2026-10-03T00:00:05.550Z",
            ),
        ],
    );
    home.write(
        ".gemini/antigravity-cli/history.jsonl",
        &[
            json!({
                "display": "Cross boundary",
                "timestamp": 1790985600992_u64,
                "workspace": cwd,
                "conversationId": "agy-boundary"
            }),
            json!({
                "display": "Repeat fast",
                "timestamp": 1790985605000_u64,
                "workspace": cwd,
                "conversationId": "agy-boundary"
            }),
            json!({
                "display": "Repeat fast",
                "timestamp": 1790985605500_u64,
                "workspace": cwd,
                "conversationId": "agy-boundary"
            }),
        ],
    );
    home.catalog.refresh();

    let visible = home.search(json!({}), vec![]);
    let row = by_key(&visible, "agy-boundary");
    assert_eq!(row["first_prompt"], "Cross boundary");
    assert_eq!(
        row["recent_prompts"],
        json!(["Cross boundary", "Repeat fast", "Repeat fast"])
    );
}

#[cfg(unix)]
#[test]
fn agy_catalog_skips_symlinks_in_brain_and_history() {
    let setup_target = |home: &FixtureHome| {
        home.write(
            "outside-target.jsonl",
            &[agy_user_explicit(
                "Should stay hidden",
                "2026-10-03T00:00:00Z",
            )],
        )
    };

    // 1. Symlinked .gemini directory.
    {
        let home = FixtureHome::new();
        let cwd = home.dir("project");
        let target = setup_target(&home);
        let linked = home.root.join("linked-gemini");
        std::fs::create_dir_all(
            linked.join("antigravity-cli/brain/agy-gemini/.system_generated/logs"),
        )
        .unwrap();
        std::fs::copy(
            &target,
            linked.join(
                "antigravity-cli/brain/agy-gemini/.system_generated/logs/transcript_full.jsonl",
            ),
        )
        .unwrap();
        std::fs::write(
            linked.join("antigravity-cli/history.jsonl"),
            format!(
                "{}\n",
                json!({"display": "Hidden gemini", "timestamp": 1790985600000_u64, "workspace": cwd, "conversationId": "agy-gemini"})
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&linked, home.root.join(".gemini")).unwrap();
        home.catalog.refresh();
        let response = home.search_all(json!({}), vec![]);
        assert_eq!(response["result"]["partial"], false);
        assert_eq!(response["result"]["sessions"], json!([]));
    }

    // 2. Symlinked .gemini/antigravity-cli directory.
    {
        let home = FixtureHome::new();
        let cwd = home.dir("project");
        let target = setup_target(&home);
        let linked = home.root.join("linked-agy");
        std::fs::create_dir_all(linked.join("brain/agy-cli/.system_generated/logs")).unwrap();
        std::fs::copy(
            &target,
            linked.join("brain/agy-cli/.system_generated/logs/transcript_full.jsonl"),
        )
        .unwrap();
        std::fs::write(
            linked.join("history.jsonl"),
            format!(
                "{}\n",
                json!({"display": "Hidden cli", "timestamp": 1790985600000_u64, "workspace": cwd, "conversationId": "agy-cli"})
            ),
        )
        .unwrap();
        std::fs::create_dir_all(home.root.join(".gemini")).unwrap();
        std::os::unix::fs::symlink(&linked, home.root.join(".gemini/antigravity-cli")).unwrap();
        home.catalog.refresh();
        let response = home.search_all(json!({}), vec![]);
        assert_eq!(response["result"]["partial"], false);
        assert_eq!(response["result"]["sessions"], json!([]));
    }

    // 3. Symlinked brain directory.
    {
        let home = FixtureHome::new();
        let target = setup_target(&home);
        let linked = home.root.join("linked-brain");
        std::fs::create_dir_all(linked.join("agy-brain/.system_generated/logs")).unwrap();
        std::fs::copy(
            &target,
            linked.join("agy-brain/.system_generated/logs/transcript_full.jsonl"),
        )
        .unwrap();
        std::fs::create_dir_all(home.root.join(".gemini/antigravity-cli")).unwrap();
        std::os::unix::fs::symlink(&linked, home.root.join(".gemini/antigravity-cli/brain"))
            .unwrap();
        home.catalog.refresh();
        let response = home.search_all(json!({}), vec![]);
        assert_eq!(response["result"]["partial"], false);
        assert_eq!(response["result"]["sessions"], json!([]));
    }

    // 4. Symlinked conversation dir, .system_generated, logs, subagents, files, and history.jsonl.
    {
        let home = FixtureHome::new();
        let cwd = home.dir("project");
        let target = setup_target(&home);
        let brain = home.root.join(".gemini/antigravity-cli/brain");
        std::fs::create_dir_all(&brain).unwrap();

        // Symlinked conversation directory.
        let linked_conv_target = home.root.join("linked-conv-target");
        std::fs::create_dir_all(linked_conv_target.join(".system_generated/logs")).unwrap();
        std::fs::copy(
            &target,
            linked_conv_target.join(".system_generated/logs/transcript_full.jsonl"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&linked_conv_target, brain.join("agy-linked-dir")).unwrap();

        // Symlinked .system_generated directory.
        let linked_sys_target = home.root.join("linked-sys-target");
        std::fs::create_dir_all(linked_sys_target.join("logs")).unwrap();
        std::fs::copy(
            &target,
            linked_sys_target.join("logs/transcript_full.jsonl"),
        )
        .unwrap();
        std::fs::create_dir_all(brain.join("agy-linked-sys")).unwrap();
        std::os::unix::fs::symlink(
            &linked_sys_target,
            brain.join("agy-linked-sys/.system_generated"),
        )
        .unwrap();

        // Symlinked logs directory.
        let linked_logs_target = home.root.join("linked-logs-target");
        std::fs::create_dir_all(&linked_logs_target).unwrap();
        std::fs::copy(&target, linked_logs_target.join("transcript_full.jsonl")).unwrap();
        std::fs::create_dir_all(brain.join("agy-linked-logs/.system_generated")).unwrap();
        std::os::unix::fs::symlink(
            &linked_logs_target,
            brain.join("agy-linked-logs/.system_generated/logs"),
        )
        .unwrap();

        // Symlinked transcript_full.jsonl inside real logs directory.
        let logs = brain.join("agy-linked-file/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::os::unix::fs::symlink(&target, logs.join("transcript_full.jsonl")).unwrap();

        // Symlinked subagents directory and symlinked subagent JSON file.
        let linked_subagents_dir = home.root.join("linked-subagents-dir");
        std::fs::create_dir_all(&linked_subagents_dir).unwrap();
        std::fs::write(
            linked_subagents_dir.join("sub-from-linked-dir.json"),
            json!({"conversationId": "sub-from-linked-dir"}).to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(brain.join("agy-parent-linked-sub/.system_generated")).unwrap();
        std::os::unix::fs::symlink(
            &linked_subagents_dir,
            brain.join("agy-parent-linked-sub/.system_generated/subagents"),
        )
        .unwrap();

        let sub_target = home.root.join("linked-subagent.json");
        std::fs::write(
            &sub_target,
            json!({"conversationId": "sub-from-linked-file"}).to_string(),
        )
        .unwrap();
        let real_subagents = brain.join("agy-parent-real/.system_generated/subagents");
        std::fs::create_dir_all(&real_subagents).unwrap();
        std::os::unix::fs::symlink(
            &sub_target,
            real_subagents.join("sub-from-linked-file.json"),
        )
        .unwrap();
        home.write(
            ".gemini/antigravity-cli/brain/sub-from-linked-dir/.system_generated/logs/transcript_full.jsonl",
            &[agy_user_explicit("Child one", "2026-10-03T00:00:00Z")],
        );
        home.write(
            ".gemini/antigravity-cli/brain/sub-from-linked-file/.system_generated/logs/transcript_full.jsonl",
            &[agy_user_explicit("Child two", "2026-10-03T00:00:00Z")],
        );

        // Symlinked history.jsonl.
        let history_target = home.write(
            "history-target.jsonl",
            &[json!({"display": "Hidden history", "timestamp": 1790985600000_u64, "workspace": cwd, "conversationId": "agy-linked-history"})],
        );
        std::os::unix::fs::symlink(
            history_target,
            home.root.join(".gemini/antigravity-cli/history.jsonl"),
        )
        .unwrap();

        home.catalog.refresh();
        let response = home.search_all(json!({}), vec![]);
        assert_eq!(response["result"]["partial"], false);
        assert_eq!(
            response["result"]["sessions"].as_array().unwrap().len(),
            2,
            "only real child transcripts exist, without linked parent or linked history"
        );
        for id in ["sub-from-linked-dir", "sub-from-linked-file"] {
            assert!(by_key(&response, id).get("parent").is_none());
        }
    }
}
