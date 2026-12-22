use super::*;

struct Reader {
    fixture: NamedFileServer,
    root: PathBuf,
    pane: String,
    ws: WsClient,
}

impl Reader {
    fn new() -> Self {
        Self::with_server(NamedFileServer::start())
    }

    fn with_server(fixture: NamedFileServer) -> Self {
        let root = fixture.home.join("checkout");
        changes::repo(&root, "main");
        Self::at(fixture, root)
    }

    fn at(fixture: NamedFileServer, root: PathBuf) -> Self {
        let cwd = root.join("working");
        fs::create_dir(&cwd).unwrap();
        let pane = fixture.pane_at(&cwd);
        let ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
        Self {
            fixture,
            root,
            pane,
            ws,
        }
    }

    fn judge_reach(&mut self) {
        changes::until(|| {
            let reply = self.call("pane.checkouts", json!({"pane_id":self.pane}));
            (reply["result"]["partial"] == false
                && reply["result"]["checkouts"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty()))
            .then_some(())
        });
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.ws.request(&request(method, params))
    }

    fn named(&self, path: &Path) -> String {
        open::listed(&self.fixture, &self.pane, &[path.to_str().unwrap()])[path.to_str().unwrap()]
            .clone()
    }

    fn open(&mut self, file_id: &str) -> Value {
        self.call(
            "pane.file.open",
            json!({"pane_id":self.pane,"file_id":file_id}),
        )
    }

    fn links_params(&self, file_id: &str, opened: &Value) -> Value {
        assert_eq!(opened["result"]["file"]["kind"], "text", "{opened}");
        json!({
            "pane_id":self.pane, "file_id":file_id, "version":opened["result"]["file"]["version"],
            "start_byte":opened["result"]["text"]["start_byte"],
            "end_byte":opened["result"]["text"]["end_byte"],
        })
    }

    fn links_for(&mut self, file_id: &str) -> Value {
        let opened = self.open(file_id);
        let params = self.links_params(file_id, &opened);
        changes::until(|| {
            let reply = self.call("pane.file.links", params.clone());
            (reply["error"]["code"] != "file_busy").then_some(reply)
        })
    }
}

#[test]
fn file_links_reuse_a_named_id_without_reordering_files() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let base = reader.root.join("base.txt").canonicalize().unwrap();
    let source = reader.root.join("source.txt");
    fs::write(&source, "base.txt\n").unwrap();
    let ids = open::listed(
        &reader.fixture,
        &reader.pane,
        &[base.to_str().unwrap(), source.to_str().unwrap()],
    );
    let before = reader.call("pane.files", json!({"pane_id":reader.pane}));
    let reply = reader.links_for(&ids[source.to_str().unwrap()]);
    assert_eq!(
        reply["result"]["links"][0]["id"],
        ids[base.to_str().unwrap()],
        "{reply}"
    );
    let after = reader.call("pane.files", json!({"pane_id":reader.pane}));
    assert_eq!(before["result"], after["result"]);
}

#[test]
fn file_links_keep_a_destination_bound_when_a_named_alias_changes() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let base = reader.root.join("base.txt");
    let alias = reader.root.join("alias.txt");
    let source = reader.root.join("source.txt");
    let unreached = reader.fixture.home.join("elsewhere.txt");
    fs::write(&unreached, "outside checkout reach").unwrap();
    fs::write(&source, "base.txt\n").unwrap();
    std::os::unix::fs::symlink(&base, &alias).unwrap();
    let ids = open::listed(
        &reader.fixture,
        &reader.pane,
        &[alias.to_str().unwrap(), source.to_str().unwrap()],
    );
    let source_id = &ids[source.to_str().unwrap()];
    let named_id = &ids[alias.to_str().unwrap()];
    let before = reader.links_for(source_id);
    let first = before["result"]["links"][0]["id"].as_str().unwrap();
    assert_ne!(first, named_id, "{before}");

    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(unreached, alias).unwrap();
    assert_eq!(
        reader.open(first)["result"]["text"]["content"],
        "original\n"
    );
    let after = reader.links_for(source_id);
    let link_id = after["result"]["links"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{after}"));
    assert_ne!(link_id, named_id);
    assert_eq!(
        reader.open(link_id)["result"]["text"]["content"],
        "original\n"
    );
}

#[test]
fn file_links_keep_independent_spellings_bound() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let alias = reader.root.join("alias.txt");
    std::os::unix::fs::symlink(reader.root.join("base.txt"), &alias).unwrap();
    let source = reader.root.join("source.txt");
    fs::write(&source, "base.txt\nalias.txt\n").unwrap();
    let source_id = reader.named(&source);
    let reply = reader.links_for(&source_id);
    let direct = reply["result"]["links"][0]["id"].as_str().unwrap();
    let alternate = reply["result"]["links"][1]["id"].as_str().unwrap();
    fs::remove_file(alias).unwrap();
    assert_eq!(
        reader.open(direct)["result"]["text"]["content"],
        "original\n"
    );
    assert_eq!(reader.open(alternate)["error"]["code"], "file_refused");
}

#[test]
fn file_links_leave_commit_preview_destinations_inert() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let body = format!("a\n{}", "x".repeat(2 * 1024 * 1024));
    fs::write(reader.root.join("source.md"), &body).unwrap();
    changes::commit(&reader.root);
    let hash = changes::git(&reader.root, &["rev-parse", "HEAD"]);
    reader
        .fixture
        .print(&reader.pane, &format!("{}\nrows ready\n", hash.trim()));
    let commit = changes::until(|| {
        let reply = reader.call("pane.read", json!({
            "pane_id":reader.pane,"source":"recent","named_files":true,"named_commits":true,"lines":20,
        }));
        reply["result"]["read"]["commits"][0]["id"]
            .as_str()
            .map(str::to_owned)
    });
    let file = changes::until(|| {
        let reply = reader.call(
            "pane.commit.files",
            json!({"pane_id":reader.pane,"id":commit}),
        );
        reply["result"]["files"][0]["id"]
            .as_str()
            .map(str::to_owned)
    });
    let opened = changes::until(|| {
        let reply = reader.call(
            "pane.file.open",
            json!({
                "pane_id":reader.pane,"file_id":file,"place":{"before_byte":20}
            }),
        );
        (reply["error"]["code"] != "file_busy").then_some(reply)
    });
    assert_eq!(opened["result"]["text"]["content"], &body[..20], "{opened}");
    let params = reader.links_params(&file, &opened);
    let reply = changes::until(|| {
        let reply = reader.call("pane.file.links", params.clone());
        (reply["error"]["code"] != "file_busy").then_some(reply)
    });
    assert_eq!(
        reply["result"],
        json!({
            "type":"pane_file_links", "version":params["version"], "links":[], "partial":false
        }),
        "{reply}"
    );
    let mut stale = params.clone();
    stale["version"] = json!("stale");
    let reply = reader.call("pane.file.links", stale);
    assert_eq!(reply["error"]["code"], "file_changed", "{reply}");
    let mut beyond_end = params;
    beyond_end["start_byte"] = json!(body.len());
    beyond_end["end_byte"] = json!(body.len() + 1);
    let reply = reader.call("pane.file.links", beyond_end);
    assert_eq!(reply["error"]["code"], "invalid_params", "{reply}");
}

#[test]
fn file_links_find_checkout_before_a_census() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    changes::repo(&root, "main");
    let mut reader = Reader::at(fixture, root);
    let source = reader.root.join("source.md");
    fs::write(&source, "[notes](base.txt)\n").unwrap();
    let id = reader.named(&source);
    let reply = reader.links_for(&id);
    let target = reply["result"]["links"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(
        reader.open(target)["result"]["text"]["content"],
        "original\n"
    );
}

#[test]
fn file_links_window_stays_valid_when_checkout_header_appears() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = fixture.home.join("checkout");
    changes::repo(&root, "main");
    let mut reader = Reader::at(fixture, root);
    let source = reader.root.join("source.txt");
    fs::write(&source, "x".repeat(2 * 1024 * 1024)).unwrap();
    let id = reader.named(&source);
    let before = reader.open(&id);
    assert!(before["result"].get("checkout").is_none());
    let params = reader.links_params(&id, &before);
    reader.judge_reach();
    let after = reader.open(&id);
    assert!(after["result"]["checkout"].is_object());
    assert!(
        before["result"]["text"]["end_byte"].as_u64()
            > after["result"]["text"]["end_byte"].as_u64()
    );
    let reply = reader.call("pane.file.links", params);
    assert_eq!(reply["result"]["type"], "pane_file_links", "{reply}");
}

#[test]
fn file_links_open_hunks_for_an_edited_target() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let source = reader.root.join("source.txt");
    fs::write(&source, "base.txt\n").unwrap();
    fs::write(reader.root.join("base.txt"), "edited\n").unwrap();
    let id = reader.named(&source);
    let reply = reader.links_for(&id);
    let target = &reply["result"]["links"][0]["id"];
    assert!(target.as_str().unwrap().starts_with("fl_"));
    let hunks = changes::until(|| {
        let reply = reader.call(
            "pane.change.hunks",
            json!({"pane_id":reader.pane,"id":target}),
        );
        (reply["result"]["pending"] != true).then_some(reply)
    });
    assert_eq!(hunks["result"]["type"], "pane_change_hunks", "{hunks}");
    assert_eq!(hunks["result"]["id"], *target);
    assert_eq!(hunks["result"]["hunks"][0]["removed"], "original\n");
    let base = reader.root.join("base.txt");
    let replacement = reader.root.join("replacement.txt");
    fs::write(&replacement, "other file\n").unwrap();
    fs::remove_file(&base).unwrap();
    std::os::unix::fs::symlink(replacement, base).unwrap();
    let reply = reader.call(
        "pane.change.hunks",
        json!({"pane_id":reader.pane,"id":target}),
    );
    assert_eq!(reply["error"]["code"], "change_refused", "{reply}");
}

fn scan_fixture() -> (Reader, PathBuf, Value) {
    let base = unique_test_dir();
    let probe = base.join("link-probe");
    fs::create_dir_all(&probe).unwrap();
    fs::write(probe.join("hold"), "").unwrap();
    let fixture = NamedFileServer::start_with(
        base,
        "",
        &[("HERDR_TEST_FILE_LINKS_PROBE", probe.to_str().unwrap())],
    );
    let mut reader = Reader::with_server(fixture);
    let source = reader.root.join("source.txt");
    fs::write(&source, "missing.txt\nbase.txt\n").unwrap();
    let id = reader.named(&source);
    let opened = reader.open(&id);
    let params = reader.links_params(&id, &opened);
    (reader, probe, params)
}

fn start_held_scan(reader: &mut Reader, probe: &Path, params: &Value) {
    reader
        .ws
        .send(&json!({"id":"scan","method":"pane.file.links","params":params}).to_string());
    changes::until(|| probe.join("started").exists().then_some(()));
}

fn held_scan() -> (Reader, PathBuf, Value) {
    let (mut reader, probe, params) = scan_fixture();
    start_held_scan(&mut reader, &probe, &params);
    (reader, probe, params)
}

#[test]
fn file_links_release_disk_slot_while_a_prompt_waits() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = test_lock();
    let (mut reader, probe, params) = scan_fixture();
    let agent = reader.fixture.pane();
    let script = probe.join("pi");
    fs::write(&script, "#!/bin/sh\nprintf '%s-%s\\n' fixture ready\nwhile IFS= read -r line; do printf '%s:%s\\n' received \"$line\"; done\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let sent = reader.fixture.request(
        "pane.send_input",
        json!({
            "pane_id":agent,"keys":["Enter"],"text":script.to_str().unwrap(),
        }),
    );
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    let wait_for = |reader: &Reader, text: &str| {
        let reply = reader.fixture.request("pane.wait_for_output", json!({
            "pane_id":agent,"source":"recent","match":{"type":"substring","value":text},"timeout_ms":4000,
        }));
        if reply["result"]["type"] != "output_matched" {
            let pane = reader.fixture.request(
                "pane.read",
                json!({"pane_id":agent,"source":"recent","lines":12}),
            );
            panic!("waiting for {text}: {reply}, pane output: {pane}");
        }
    };
    wait_for(&reader, "fixture-ready");
    let report = |reader: &Reader, state, seq| {
        reader.fixture.request(
            "pane.report_agent",
            json!({
                "pane_id":agent,"source":"custom:fixture","agent":"pi","state":state,"seq":seq,
            }),
        )
    };
    assert_eq!(report(&reader, "working", 1)["result"]["type"], "ok");
    start_held_scan(&mut reader, &probe, &params);
    reader.ws.send(&json!({
        "id":"prompt","method":"agent.prompt","params":{"target":agent,"text":"ping","wait":{"until":["idle"],"timeout_ms":8000}},
    }).to_string());
    wait_for(&reader, "received:ping");
    let addr = reader.fixture.server.as_ref().unwrap().ws_addr;
    let mut other = WsClient::connect(addr, TEST_TOKEN);
    let message = request("pane.file.links", params);
    assert_eq!(other.request(&message)["error"]["code"], "file_busy");
    fs::remove_file(probe.join("hold")).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let reply = other.request(&message);
        if reply["result"]["links"][0]["text"] == "base.txt" {
            break;
        }
        assert!(
            Instant::now() < until,
            "finished disk worker still owns the slot: {reply}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(report(&reader, "idle", 2)["result"]["type"], "ok");
}

#[test]
fn file_links_yield_to_subscription_events_when_disk_stalls() {
    let _lock = test_lock();
    let (mut reader, probe, params) = scan_fixture();
    let subscribed = reader.call(
        "events.subscribe",
        json!({
            "subscriptions":[{"type":"workspace.created"}],"live_only":true,
        }),
    );
    assert_eq!(subscribed["result"]["type"], "subscription_started");
    start_held_scan(&mut reader, &probe, &params);
    reader.fixture.pane();
    let pending = reader.ws.read_json(Duration::from_secs(2));
    assert_eq!(pending["id"], "scan", "{pending}");
    assert_eq!(pending["error"]["code"], "file_busy", "{pending}");
    let event = reader.ws.read_json(Duration::from_secs(2));
    assert_eq!(event["event"], "workspace_created", "{event}");
    assert!(probe.join("hold").exists());
}

#[test]
fn file_links_judge_each_id_once_in_its_request_resolver() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let probe = base.join("judgment-probe");
    fs::create_dir_all(&probe).unwrap();
    let fixture = NamedFileServer::start_with(
        base,
        "",
        &[("HERDR_TEST_FILE_LINK_JUDGMENT", probe.to_str().unwrap())],
    );
    let mut reader = Reader::with_server(fixture);
    let source = reader.root.join("source.txt");
    fs::write(&source, "base.txt\n").unwrap();
    let source_id = reader.named(&source);
    let reply = reader.links_for(&source_id);
    let params = json!({"pane_id":reader.pane,"file_id":reply["result"]["links"][0]["id"]});
    let stat = reader.call("pane.file.stat", params.clone());
    assert_eq!(stat["result"]["type"], "pane_file_stat", "{stat}");
    assert_eq!(
        fs::read_to_string(probe.join("count"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    fs::remove_file(probe.join("started")).unwrap();
    fs::write(probe.join("hold"), "").unwrap();
    reader.ws.send(&request("pane.file.history", params));
    changes::until(|| probe.join("started").exists().then_some(()));
    let pending = reader.ws.read_json(Duration::from_secs(2));
    assert_eq!(pending["result"]["type"], "pane_file_history", "{pending}");
    assert_eq!(pending["result"]["partial"], true, "{pending}");
    assert!(probe.join("hold").exists());
    fs::remove_file(probe.join("hold")).unwrap();
    let count = fs::read_to_string(probe.join("count")).unwrap();
    assert_eq!(count.lines().count(), 2);
}

#[test]
fn file_links_keep_opens_and_pane_input_moving_during_disk_work() {
    let _lock = test_lock();
    let (mut reader, probe, params) = held_scan();
    let opened = reader.open(params["file_id"].as_str().unwrap());
    assert_eq!(opened["result"]["type"], "pane_file", "{opened}");
    let input = reader.call(
        "pane.send_text",
        json!({"pane_id":reader.pane, "text":"continue"}),
    );
    assert_eq!(input["result"]["type"], "ok", "{input}");
    let prompt = reader.call(
        "agent.prompt",
        json!({"target":"missing-agent", "text":"continue", "wait":{"until":["idle"],"timeout_ms":1000}}),
    );
    assert_eq!(prompt["error"]["code"], "agent_not_found", "{prompt}");
    thread::sleep(Duration::from_millis(270));
    fs::remove_file(probe.join("hold")).unwrap();
    let scan = reader.ws.read_json(Duration::from_secs(5));
    assert_eq!(scan["id"], "scan", "{scan}");
    assert_eq!(scan["result"]["partial"], true, "{scan}");
    assert_eq!(scan["result"]["links"][0]["text"], "base.txt", "{scan}");
}

#[test]
fn file_links_drop_disk_work_when_pane_retires() {
    let _lock = test_lock();
    let (mut reader, _, _) = held_scan();
    let closed = reader.call("pane.close", json!({"pane_id":reader.pane}));
    assert!(closed.get("error").is_none(), "{closed}");
    let scan = reader.ws.read_json(Duration::from_secs(5));
    assert_eq!(scan["id"], "scan", "{scan}");
    assert_eq!(scan["error"]["code"], "file_unknown", "{scan}");
}

#[test]
fn file_links_drop_disk_work_when_socket_closes() {
    let _lock = test_lock();
    let (reader, probe, params) = held_scan();
    let addr = reader.fixture.server.as_ref().unwrap().ws_addr;
    let mut other = WsClient::connect(addr, TEST_TOKEN);
    let message = request("pane.file.links", params);
    let held = other.request(&message);
    assert_eq!(held["error"]["code"], "file_busy", "{held}");
    drop(reader.ws);
    let ready = changes::until(|| {
        let reply = other.request(&message);
        (reply["error"]["code"] != "file_busy").then_some(reply)
    });
    assert!(probe.join("hold").exists());
    assert_eq!(ready["result"]["links"][0]["text"], "base.txt", "{ready}");
}

#[test]
fn file_links_hide_missing_secret_and_unreached_targets() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let fixture = NamedFileServer::start_with(
        base.clone(),
        "",
        &[("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")],
    );
    let mut reader = Reader::with_server(fixture);
    let other = reader.fixture.home.join("other");
    changes::repo(&other, "main");
    fs::write(reader.root.join(".env"), "hidden").unwrap();
    std::os::unix::fs::symlink(other.join("base.txt"), reader.root.join("alias.txt")).unwrap();
    let source = reader.root.join("source.txt");
    let outside = other.join("base.txt");
    let inside = reader.root.join("base.txt");
    let forbidden_spelling = base.join("outside.txt");
    std::os::unix::fs::symlink(&inside, &forbidden_spelling).unwrap();
    fs::write(&source, format!("missing.txt\n./.env\nalias.txt\n{outside_path}\n~/other/base.txt\n../other/base.txt\n{forbidden_path}\n{inside_path}\n~/checkout/base.txt\n",
        outside_path = outside.display(), inside_path = inside.display(), forbidden_path = forbidden_spelling.display())).unwrap();
    let file_id = reader.named(&source);
    let opened = reader.open(&file_id);
    let params = reader.links_params(&file_id, &opened);
    let control = reader.call("pane.file.links", params);
    assert_eq!(control["result"]["type"], "pane_file_links", "{control}");
    assert_eq!(control["result"]["partial"], false);
    let links = control["result"]["links"].as_array().unwrap();
    assert_eq!(links.len(), 2, "{control}");
    assert_eq!(links[0]["text"], inside.to_str().unwrap());
    assert_eq!(links[1]["text"], "~/checkout/base.txt");
    for start in [
        "missing.txt",
        "./.env",
        "alias.txt",
        outside.to_str().unwrap(),
        "~/other/base.txt",
        "../other/base.txt",
        forbidden_spelling.to_str().unwrap(),
    ] {
        let content = opened["result"]["text"]["content"].as_str().unwrap();
        let end = content.find(start).unwrap() + start.len();
        let page = reader.call(
            "pane.file.open",
            json!({
                "pane_id":reader.pane, "file_id":file_id, "place":{"before_byte":end},
            }),
        );
        let params = reader.links_params(&file_id, &page);
        let raw = raw_reply(&mut reader.ws, "pane.file.links", params);
        assert_eq!(
            raw,
            format!(
                r#"{{"id":"named-file-test","result":{{"type":"pane_file_links","version":{},"links":[],"partial":false}}}}"#,
                opened["result"]["file"]["version"]
            )
        );
    }
    let checks = reader.call("pane.checkouts", json!({"pane_id":reader.pane}));
    assert!(checks["result"]["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["name"] != "other"));
}

#[test]
fn file_links_cannot_grow_reach_when_followed() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let other = reader.fixture.home.join("other");
    changes::repo(&other, "main");
    let source = reader.root.join("source.txt");
    fs::write(&source, "next.txt\n").unwrap();
    fs::write(reader.root.join("next.txt"), "../other/base.txt\n").unwrap();
    let source_id = reader.named(&source);
    let first = reader.links_for(&source_id);
    let next = first["result"]["links"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{first}"));
    let second = reader.links_for(next);
    assert_eq!(second["result"]["links"], json!([]), "{second}");
    assert_eq!(second["result"]["partial"], false);
    let other_pane = reader.fixture.pane_at(&other);
    let denied = reader.call(
        "pane.file.open",
        json!({"pane_id":other_pane, "file_id":next}),
    );
    assert_eq!(denied["error"]["code"], "file_unknown", "{denied}");
}

#[test]
fn file_links_use_the_preview_checkout_when_the_pane_reaches_two() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let main = fixture.home.join("main");
    changes::repo(&main, "main");
    let linked = fixture.home.join("linked");
    changes::git(
        &main,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    fs::write(linked.join("base.txt"), "linked version").unwrap();
    let docs = main.join("docs");
    fs::create_dir(&docs).unwrap();
    let source = docs.join("source.txt");
    fs::write(&source, "base.txt\n~/linked/base.txt\n").unwrap();
    let mut reader = Reader::at(fixture, linked);
    let source_id = reader.named(&source);
    let reply = reader.links_for(&source_id);
    let links = reply["result"]["links"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(links.len(), 2, "{reply}");
    assert_eq!(
        reader.open(links[0]["id"].as_str().unwrap())["result"]["text"]["content"],
        "original\n"
    );
    assert_eq!(
        reader.open(links[1]["id"].as_str().unwrap())["result"]["text"]["content"],
        "linked version"
    );
}

#[test]
fn file_links_ids_recheck_policy_and_targets_on_every_use() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let source = reader.root.join("source.txt");
    let target = reader.root.join("target.txt");
    let sound = reader.root.join("sound.ogg");
    fs::write(&source, "target.txt\nsound.ogg\nbase.txt\n").unwrap();
    fs::write(&sound, include_bytes!("fixtures/audio.ogg")).unwrap();
    fs::write(&target, "regular contents").unwrap();
    let source_id = reader.named(&source);
    let reply = reader.links_for(&source_id);
    let id = reply["result"]["links"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"));
    let sound_id = &reply["result"]["links"][1]["id"];
    let unchanged_id = reply["result"]["links"][2]["id"].as_str().unwrap();
    let base = reader.open(unchanged_id);
    let line_params = json!({
        "pane_id":reader.pane,"file_id":unchanged_id,"line":1,"version":base["result"]["file"]["version"]
    });
    let commit = changes::until(|| {
        let reply = reader.call("pane.line.change", line_params.clone());
        reply["result"]["commit"]["id"].as_str().map(str::to_owned)
    });
    let patch = changes::until(|| {
        let reply = reader.call(
            "pane.commit.change",
            json!({
                "pane_id":reader.pane,"file_id":unchanged_id,"id":commit
            }),
        );
        (reply["result"]["pending"] != true).then_some(reply)
    });
    assert_eq!(patch["result"]["type"], "pane_commit_change", "{patch}");
    assert!(patch["result"]["patch"]
        .as_str()
        .is_some_and(|patch| patch.contains("+original")));
    let sound_stat = reader.call(
        "pane.file.stat",
        json!({"pane_id":reader.pane, "file_id":sound_id}),
    );
    let ticket_params = json!({
        "pane_id":reader.pane, "file_id":sound_id, "version":sound_stat["result"]["version"],
    });
    let ticket = reader.call("pane.file.ticket", ticket_params.clone());
    assert_eq!(ticket["result"]["type"], "pane_file_ticket", "{ticket}");
    fs::rename(&sound, reader.root.join("copy.ogg")).unwrap();
    std::os::unix::fs::symlink(reader.root.join("copy.ogg"), &sound).unwrap();
    let denied_ticket = reader.call("pane.file.ticket", ticket_params);
    assert_eq!(
        denied_ticket["error"]["code"], "file_refused",
        "{denied_ticket}"
    );
    let opened = reader.open(id);
    assert_eq!(opened["result"]["text"]["content"], "regular contents");
    let version = &opened["result"]["file"]["version"];
    let requests = [
        ("pane.file.stat", json!({}), "pane_file_stat"),
        (
            "pane.file.chunk",
            json!({"version":version, "offset":0}),
            "pane_file_chunk",
        ),
        ("pane.file.related", json!({}), "pane_file_related"),
        ("pane.file.history", json!({}), "pane_file_history"),
        (
            "pane.line.change",
            json!({"version":version, "line":1}),
            "pane_line_change",
        ),
        ("pane.file.open", json!({}), "pane_file"),
    ];
    for (method, extra, kind) in &requests {
        let mut params = extra.clone();
        params["pane_id"] = json!(reader.pane);
        params["file_id"] = json!(id);
        let reply = reader.call(method, params);
        assert_eq!(reply["result"]["type"], *kind, "{method}: {reply}");
    }
    fs::remove_file(&target).unwrap();
    std::os::unix::fs::symlink(reader.root.join("base.txt"), &target).unwrap();
    for (method, extra, _) in &requests {
        let mut params = extra.clone();
        params["pane_id"] = json!(reader.pane);
        params["file_id"] = json!(id);
        let reply = reader.call(method, params);
        assert_eq!(reply["error"]["code"], "file_refused", "{method}: {reply}");
    }
    fs::remove_file(&target).unwrap();
    fs::write(&target, "regular contents").unwrap();
    reader.fixture.reload("extra_secrets = ['target.txt']\n");
    let refreshed = reader.links_for(&source_id);
    assert!(
        refreshed["result"]["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["id"] == unchanged_id),
        "{refreshed}"
    );
    assert_eq!(reader.open(unchanged_id)["result"]["type"], "pane_file");
    let denied = reader.open(id);
    assert_eq!(denied["error"]["code"], "file_refused", "{denied}");
}

#[test]
fn file_links_mark_markdown_destinations_and_plain_locations() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let md = reader.root.join("source.md");
    let code = reader.root.join("source.rs");
    fs::write(&md, "😀 [a](a.md) [b](b.md#part) [c](<b c.md>)\n[d](encoded%20name.md)\n[x]: ref.md\n[omit](https://example.invalid/a.md) [omit](custom:a.md) [omit](//a.md)\n").unwrap();
    fs::write(
        &code,
        "// base.txt:12 and base.txt:4:6\n// [a](encoded%20name.md)\n// custom:a.md\nwrapped/\nfile.txt\n",
    )
    .unwrap();
    for file in ["a.md", "b.md", "b c.md", "encoded name.md", "ref.md"] {
        fs::write(reader.root.join(file), file).unwrap();
    }
    fs::create_dir(reader.root.join("wrapped")).unwrap();
    fs::write(
        reader.root.join("wrapped/file.txt"),
        "only the combined path exists",
    )
    .unwrap();
    let files = open::listed(
        &reader.fixture,
        &reader.pane,
        &[md.to_str().unwrap(), code.to_str().unwrap()],
    );
    let reply = reader.links_for(&files[md.to_str().unwrap()]);
    let links = reply["result"]["links"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(
        links
            .iter()
            .map(|link| (
                link["line"].as_u64().unwrap(),
                link["start"].as_u64().unwrap(),
                link["end"].as_u64().unwrap(),
                link["text"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            (0, 7, 11, "a.md"),
            (0, 17, 21, "b.md"),
            (0, 33, 39, "b c.md"),
            (1, 4, 21, "encoded%20name.md"),
            (2, 5, 11, "ref.md")
        ]
    );
    for (link, destination) in
        links
            .iter()
            .zip(["a.md", "b.md", "b c.md", "encoded name.md", "ref.md"])
    {
        assert_eq!(
            reader.open(link["id"].as_str().unwrap())["result"]["text"]["content"],
            destination
        );
    }
    let plain = reader.links_for(&files[code.to_str().unwrap()]);
    let links = plain["result"]["links"]
        .as_array()
        .unwrap_or_else(|| panic!("{plain}"));
    assert_eq!(links.len(), 2, "{plain}");
    assert_eq!(links[0]["text"], "base.txt:12");
    assert_eq!(links[0]["at"], json!({"line":12}));
    assert_eq!(links[1]["text"], "base.txt:4:6");
    assert_eq!(links[1]["at"], json!({"line":4,"col":6}));
}

#[test]
fn file_links_require_current_version_and_bounded_window() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let source = reader.root.join("source.txt");
    let text = format!("{}\n😀 base.txt\n", " ".repeat(1024 * 1024));
    fs::write(&source, &text).unwrap();
    let id = reader.named(&source);
    let opened = reader.call(
        "pane.file.open",
        json!({
            "pane_id":reader.pane, "file_id":id, "place":{"from_byte":1024 * 1024 + 1},
        }),
    );
    let params = reader.links_params(&id, &opened);
    let result = reader.call("pane.file.links", params.clone());
    assert_eq!(result["result"]["links"][0]["line"], 0, "{result}");
    assert_eq!(result["result"]["links"][0]["start"], 3);
    let mut oversized = params.clone();
    oversized["start_byte"] = json!(0);
    let result = reader.call("pane.file.links", oversized);
    assert_eq!(result["error"]["code"], "invalid_params", "{result}");
    fs::write(&source, "different length\n").unwrap();
    let result = reader.call("pane.file.links", params);
    assert_eq!(result["error"]["code"], "file_changed", "{result}");
}

#[test]
fn file_links_advertise_capability_with_schema() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let pong = reader.call("ping", json!({}));
    assert_eq!(
        pong["result"]["capabilities"]["named_files"]["file_links"],
        true
    );
    let schema = include_str!("../../../docs/next/api/herdr-api.schema.json");
    assert!(schema.contains(r#""pane.file.links""#));
    assert!(schema.contains(r#""pane_file_links""#));
    assert!(schema.contains(r#""file_links""#));
}

#[test]
fn file_links_limit_candidates_and_marks_without_counting_refusals() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let marks = reader.root.join("marks.txt");
    let candidates = reader.root.join("candidates.txt");
    fs::write(&marks, "base.txt\n".repeat(513)).unwrap();
    let body = (0..1025)
        .map(|line| format!("missing-{line}.txt\n"))
        .collect::<String>();
    fs::write(&candidates, body).unwrap();
    let ids = open::listed(
        &reader.fixture,
        &reader.pane,
        &[marks.to_str().unwrap(), candidates.to_str().unwrap()],
    );
    let result = reader.links_for(&ids[marks.to_str().unwrap()]);
    assert_eq!(
        result["result"]["links"].as_array().map(Vec::len),
        Some(512),
        "{result}"
    );
    assert_eq!(result["result"]["partial"], true);
    let result = reader.links_for(&ids[candidates.to_str().unwrap()]);
    assert_eq!(result["result"]["links"], json!([]), "{result}");
    assert_eq!(result["result"]["partial"], true);
}

#[test]
fn file_links_evict_oldest_without_changing_named_files() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let names: Vec<_> = (0..9)
        .map(|page| reader.root.join(format!("page-{page}.txt")))
        .collect();
    for (page, path) in names.iter().enumerate() {
        let mut text = String::from("base.txt\n");
        for number in page * 512..(page + 1) * 512 {
            let name = format!("target-{number}.txt");
            fs::write(reader.root.join(&name), "target").unwrap();
            text.push_str(&format!("{name}\n"));
        }
        // The last page mentions the oldest id again before the table fills.
        if page == 8 {
            text.push_str("target-0.txt\n");
        }
        fs::write(path, text).unwrap();
    }
    let base = reader.root.join("base.txt");
    let printed: Vec<_> = names
        .iter()
        .chain([&base])
        .map(|path| path.to_str().unwrap())
        .collect();
    let ids = open::listed(&reader.fixture, &reader.pane, &printed);
    let initial = reader.call("pane.files", json!({"pane_id":reader.pane}));
    let first = reader.links_for(&ids[printed[0]]);
    let links = first["result"]["links"]
        .as_array()
        .unwrap_or_else(|| panic!("{first}"));
    let oldest = links
        .iter()
        .find(|link| link["text"] == "target-0.txt")
        .unwrap()["id"]
        .clone();
    let evicted = links
        .iter()
        .find(|link| link["text"] == "target-1.txt")
        .unwrap()["id"]
        .clone();
    for path in &printed[1..8] {
        let result = reader.links_for(&ids[*path]);
        assert_eq!(
            result["result"]["links"].as_array().map(Vec::len),
            Some(512),
            "{result}"
        );
    }
    let newest = reader.links_for(&ids[printed[8]]);
    assert_eq!(
        newest["result"]["links"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["id"],
        oldest
    );
    assert_eq!(
        reader.open(oldest.as_str().unwrap())["result"]["text"]["content"],
        "target"
    );
    assert_eq!(
        reader.open(evicted.as_str().unwrap())["error"]["code"],
        "file_unknown"
    );
    assert_eq!(
        reader.open(&ids[base.to_str().unwrap()])["result"]["text"]["content"],
        "original\n"
    );
    let after = reader.call("pane.files", json!({"pane_id":reader.pane}));
    assert_eq!(after["result"], initial["result"]);
}

#[test]
fn file_links_resolve_from_preview_folder_then_checkout() {
    let _lock = test_lock();
    let mut reader = Reader::new();
    let docs = reader.root.join("docs");
    fs::create_dir(&docs).unwrap();
    let source = docs.join("source.txt");
    fs::write(&source, "near.txt fallback.txt cwd-only.txt ../base.txt\n").unwrap();
    for (path, content) in [
        ("docs/near.txt", "preview folder"),
        ("near.txt", "wrong near"),
        ("working/near.txt", "wrong cwd"),
        ("fallback.txt", "checkout root"),
        ("working/fallback.txt", "wrong fallback"),
        ("working/cwd-only.txt", "must not resolve"),
    ] {
        fs::write(reader.root.join(path), content).unwrap();
    }
    let file_id = reader.named(&source);
    let opened = reader.open(&file_id);
    let params = reader.links_params(&file_id, &opened);
    let reply = reader.call("pane.file.links", params.clone());
    assert_eq!(reply["result"]["type"], "pane_file_links", "{reply}");
    assert_eq!(
        reader.fixture.request("pane.file.links", params.clone()),
        reply
    );
    assert_eq!(reply["result"]["version"], params["version"]);
    assert_eq!(reply["result"]["partial"], false);
    let links = reply["result"]["links"].as_array().unwrap();
    assert_eq!(
        links
            .iter()
            .map(|link| link["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["near.txt", "fallback.txt", "../base.txt"]
    );
    for (link, content) in links
        .iter()
        .zip(["preview folder", "checkout root", "original\n"])
    {
        assert_eq!(
            reader.open(link["id"].as_str().unwrap())["result"]["text"]["content"],
            content
        );
    }
}
