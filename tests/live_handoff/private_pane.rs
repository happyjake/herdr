use super::*;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

fn call(socket: &Path, method: &str, params: Value) -> Value {
    request(
        socket,
        json!({"id":"request","method":method,"params":params}),
    )
}

fn ok(socket: &Path, method: &str, params: Value) -> Value {
    let response = call(socket, method, params);
    assert!(response.get("result").is_some(), "{method}: {response}");
    response["result"].clone()
}

#[test]
fn private_spawn_requires_a_launcher() {
    let base = std::env::temp_dir().join(format!("priv-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let runtime = base.join("r");
    let socket = runtime.join("s");
    let home = base.to_str().unwrap();
    let port = unused_local_port();
    let ws_config = websocket_config(port, "local-test-token");
    let mut server = spawn_server_with_config_and_env(
        &base.join("config"),
        &runtime,
        &socket,
        &ws_config,
        &[
            ("HERDR_LOG", "trace,tungstenite::protocol::frame=trace"),
            ("HOME", home),
            ("TMPDIR", home),
            ("PATH", "/usr/bin:/bin"),
            ("XDG_STATE_HOME", home),
            ("XDG_DATA_HOME", home),
            ("XDG_CACHE_HOME", home),
        ],
    );
    wait_for_api(&socket, Duration::from_secs(10));
    let response = request(
        &socket,
        serde_json::json!({"id":"spawn","method":"pane.spawn_private","params":{"key":"test","cwd":home}}),
    );
    assert_eq!(response["error"]["code"], "private_unavailable");
    let launcher = base.join("launcher");
    use std::os::unix::fs::PermissionsExt;
    fs::write(
        &launcher,
        "#!/bin/sh\nprintf '%s\\n' '{\"version\":1,\"rigs\":[]}'\n",
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    write_config_everywhere(
        &base.join("config"),
        &format!("{ws_config}\n[private_panes]\nlauncher = {launcher:?}\n"),
    );
    assert_ok(request(
        &socket,
        serde_json::json!({"id":"reload","method":"server.reload_config","params":{}}),
    ));
    let inventory = request(
        &socket,
        serde_json::json!({"id":"rigs","method":"server.private_rigs","params":{}}),
    );
    let ping = request(
        &socket,
        serde_json::json!({"id":"ping","method":"ping","params":{}}),
    );
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    wait_for_websocket_listener(address, Duration::from_secs(5));
    let mut ws = websocket_connect(address, "local-test-token");
    let ws_call = |ws: &mut WebSocket<TcpStream>, method: &str, params: Value| {
        ws.send(Message::text(
            json!({"id":"ws","method":method,"params":params}).to_string(),
        ))
        .unwrap();
        let Message::Text(reply) = ws.read().unwrap() else {
            panic!("missing reply")
        };
        serde_json::from_str::<Value>(reply.as_str()).unwrap()
    };
    assert_eq!(
        ws_call(&mut ws, "server.private_rigs", json!({}))["result"],
        inventory["result"]
    );
    let rig = json!({"key":"test","agent":"fixture","model":null,"permissions":["plan"],"ready":false,"reason":"no_pass","stays":[{"who":"provider","keeps":"counts","level":"warn"}]});
    let current = json!({"version":1,"rigs":[rig],"extension":true});
    fs::write(
        &launcher,
        format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", current),
    )
    .unwrap();
    assert_eq!(
        ok(&socket, "server.private_rigs", json!({}))["rigs"],
        json!([rig])
    );
    let plan = json!({"argv":["/bin/cat"],"env":{},"stays":[]});
    fs::write(
        &launcher,
        format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n", plan),
    )
    .unwrap();
    let spawned = ws_call(
        &mut ws,
        "pane.spawn_private",
        json!({"key":"test","cwd":base,"focus":true}),
    );
    let server_log = fs::read_to_string(base.join("config/herdr-dev/herdr-server.log")).unwrap();
    assert!(server_log.contains("api.request"));
    assert!(
        !server_log.contains("tungstenite::"),
        "WebSocket library emitted a log record"
    );
    let id = spawned["result"]["pane_id"].as_str().unwrap();
    let instance = spawned["result"]["private_instance"].as_str().unwrap();
    assert_eq!(
        ok(&socket, "pane.get", json!({"pane_id":id}))["pane"]["private_instance"],
        instance
    );
    assert_eq!(
        ok(&socket, "session.snapshot", json!({}))["snapshot"]["focused_pane_id"],
        id
    );
    ok(&socket, "pane.close", json!({"pane_id":id}));
    ws.close(None).unwrap();
    check_rejected_launches(&socket, &launcher, &base);
    assert_ok(request(
        &socket,
        serde_json::json!({"id":"stop","method":"server.stop","params":{}}),
    ));
    server.child.wait().unwrap();
    drop(server);
    fs::remove_dir_all(base).unwrap();
    assert_eq!(
        inventory["result"],
        serde_json::json!({"type":"private_rigs","rigs":[]})
    );
    assert_eq!(ping["result"]["capabilities"]["private_panes"], true);
}

fn check_rejected_launches(socket: &Path, launcher: &Path, base: &Path) {
    let before = ok(socket, "session.snapshot", json!({}))["snapshot"].clone();
    let mut events = UnixStream::connect(socket).unwrap();
    events
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(events,"{}",json!({"id":"events","method":"events.subscribe","params":{"live_only":true,"subscriptions":[{"type":"workspace.created"},{"type":"tab.created"},{"type":"pane.created"}]}})).unwrap();
    let mut events = BufReader::new(events).lines();
    let mut next_event =
        || serde_json::from_str::<Value>(&events.next().unwrap().unwrap()).unwrap();
    assert!(next_event().get("result").is_some());
    let place = base.join("rejected-place-mark");
    fs::create_dir(&place).unwrap();
    let request = json!({"cwd":place,"permissions":"plan","key":"test"});
    let malformed = call(
        socket,
        "pane.spawn_private",
        json!({"key":"test","cwd":place,"focus":"rejected-place-mark"}),
    );
    assert_eq!(malformed["error"]["code"], "invalid_request");
    assert!(!malformed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("rejected-place-mark"));
    let stdin = base.join("plan-stdin");
    fs::write(
        launcher,
        format!(
            "#!/bin/sh\ncat > '{}'\nprintf '%s\\n' '{{\"reason\":\"stale_verdict\"}}'\nexit 3\n",
            stdin.display()
        ),
    )
    .unwrap();
    let refusal = call(socket, "pane.spawn_private", request.clone());
    assert_eq!(refusal["error"]["code"], "private_rig_not_ready");
    assert_eq!(refusal["error"]["message"], "stale_verdict");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(stdin).unwrap()).unwrap()["permissions"],
        "plan"
    );
    assert_eq!(
        call(socket, "server.private_rigs", json!({}))["error"]["code"],
        "private_unavailable"
    );
    for body in [
        "cat; echo rejected-place-mark >&2".to_string(),
        format!(
            "cat >/dev/null; printf '%s\\n' '{}'",
            json!({"argv":[place.join("missing-program")],"env":{},"stays":[]})
        ),
        format!(
            "cat >/dev/null; printf '%s\\n' \"$$\" > '{}'; exec /bin/sleep 30",
            base.join("timed-pid").display()
        ),
    ] {
        fs::write(launcher, format!("#!/bin/sh\n{body}\n")).unwrap();
        let failure = call(socket, "pane.spawn_private", request.clone());
        assert_eq!(failure["error"]["code"], "private_unavailable");
        assert!(!failure.to_string().contains("rejected-place-mark"));
    }
    let timed_pid = fs::read_to_string(base.join("timed-pid"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert_ne!(unsafe { libc::kill(timed_pid, 0) }, 0);
    fs::remove_dir(&place).unwrap();
    assert_eq!(
        call(socket, "pane.spawn_private", request)["error"]["code"],
        "cwd_not_found"
    );
    let after = ok(socket, "session.snapshot", json!({}))["snapshot"].clone();
    for field in [
        "panes",
        "tabs",
        "workspaces",
        "focused_pane_id",
        "focused_tab_id",
        "focused_workspace_id",
    ] {
        assert_eq!(before[field], after[field]);
    }
    for dir in base.read_dir().unwrap().flatten().filter(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("herdr-private-")
    }) {
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }
    for (_, bytes) in disk_files(&base.join("config")) {
        assert!(!bytes.windows(19).any(|w| w == b"rejected-place-mark"));
    }
    // A subsequent successful start is a barrier for every preceding refusal.
    let plan = json!({"argv":["/bin/cat"],"env":{},"stays":[]});
    fs::write(
        launcher,
        format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n", plan),
    )
    .unwrap();
    let spawned = ok(
        socket,
        "pane.spawn_private",
        json!({"key":"control","cwd":base}),
    );
    for kind in ["workspace", "tab", "pane"] {
        let event = next_event();
        assert_eq!(event["event"], format!("{kind}_created"));
        let object = &event["data"][kind];
        assert_eq!(object["private"], true);
        let id = format!("{kind}_id");
        assert_eq!(object[&id], spawned[&id]);
        if kind == "pane" {
            assert_eq!(object["private_rig"], json!({"key":"control","stays":[]}));
            assert_eq!(object["private_instance"], spawned["private_instance"]);
        }
    }
    ok(socket, "pane.close", json!({"pane_id":spawned["pane_id"]}));
}

fn disk_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in root.read_dir().unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        if ty.is_dir() {
            files.extend(disk_files(&entry.path()));
        } else if ty.is_file() {
            files.push((entry.path(), fs::read(entry.path()).unwrap()));
        }
    }
    files
}

#[test]
fn cold_start_reaps_an_orphan_and_leaves_its_upload_to_expire() {
    let base = std::env::temp_dir().join(format!("c{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let launcher = base.join("launcher");
    let plan = json!({"argv":["/bin/sh","-c","trap '' HUP; echo ready-for-restart; exec /bin/sleep 45"],"env":{},"stays":[]});
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n",
            plan.to_string().replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = base.join("r");
    let socket = runtime.join("s");
    let config = format!("onboarding=false\n[private_panes]\nlauncher={launcher:?}\n");
    let home = base.to_str().unwrap();
    let start = || {
        let server = spawn_server_with_config_and_env(
            &base,
            &runtime,
            &socket,
            &config,
            &[
                ("HOME", home),
                ("TMPDIR", home),
                ("PATH", "/usr/bin:/bin"),
                ("XDG_STATE_HOME", home),
                ("XDG_DATA_HOME", home),
                ("XDG_CACHE_HOME", home),
            ],
        );
        wait_for_api(&socket, Duration::from_secs(10));
        server
    };
    let mut old = start();
    let pane = ok(
        &socket,
        "pane.spawn_private",
        json!({"key":"test","cwd":base}),
    )["pane_id"]
        .clone();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let read = ok(
            &socket,
            "pane.read",
            json!({"pane_id":pane,"source":"recent"}),
        );
        if read["read"]["text"]
            .as_str()
            .is_some_and(|s| s.contains("ready-for-restart"))
        {
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(30));
    }
    let folder = base
        .join(format!("herdr-private-{}", unsafe { libc::geteuid() }))
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let record = fs::read_to_string(folder.join("leader")).unwrap();
    let pid = record
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    let upload = ok(
        &socket,
        "attachment.create",
        json!({"for_pane":pane,"name":"file","bytes_b64":"eA=="}),
    );
    let file = PathBuf::from(upload["path"].as_str().unwrap());
    let partial = ok(
        &socket,
        "attachment.begin",
        json!({"for_pane":pane,"name":"unfinished","size":2}),
    );
    let old_pid = old.child.process_id().unwrap();
    // Only the server owned by this test is stopped. Its child ignores the PTY hangup.
    assert_eq!(unsafe { libc::kill(old_pid as i32, libc::SIGKILL) }, 0);
    old.child.wait().unwrap();
    drop(old);
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    assert!(folder.exists());
    let mut replacement = start();
    assert!(!folder.exists());
    let until = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < until, "orphan process survived");
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read(&file).unwrap(), b"x");
    assert!(ok(&socket, "pane.list", json!({}))["panes"]
        .as_array()
        .unwrap()
        .is_empty());
    ok(&socket, "workspace.create", json!({"cwd":base}));
    assert_eq!(
        call(
            &socket,
            "attachment.create",
            json!({"for_pane":pane,"name":"old-target","bytes_b64":"eA=="})
        )["error"]["code"],
        "pane_not_found"
    );
    assert_eq!(
        call(
            &socket,
            "attachment.commit",
            json!({"upload_id":partial["upload_id"],"size":0})
        )["error"]["code"],
        "attachment_unknown_upload"
    );
    ok(&socket, "server.stop", json!({}));
    replacement.child.wait().unwrap();
    drop(replacement);
    fs::File::open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let mut sweeping = start();
    let until = Instant::now() + Duration::from_secs(5);
    while file.exists() {
        assert!(Instant::now() < until, "expired attachment survived");
        thread::sleep(Duration::from_millis(30));
    }
    ok(&socket, "server.stop", json!({}));
    sweeping.child.wait().unwrap();
    drop(sweeping);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn closed_private_panes_leave_no_markers_in_server_files() {
    for private in [false, true] {
        trace_arm(private);
    }
}

fn trace_arm(private: bool) {
    let base = std::env::temp_dir().join(format!("trace-{}-{private}", std::process::id()));
    let home = base.join("h");
    let work = base.join("place-mark-307");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(work.join("opened-mark-812.txt"), "fixture").unwrap();
    let reporter = support::InPaneReporter::write_showing(
        &base,
        "claude",
        &home.join("r/s"),
        "\x1b]2;title-mark-683\x07screen-mark-629\n./opened-mark-812.txt",
    );
    let argv = json!([reporter.command(), "screen-mark-629"]);
    let launcher = base.join("launcher");
    let plan = json!({"argv":argv,"env":{},"stays":[]});
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n",
            plan.to_string().replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let config=format!("onboarding=false\n[private_panes]\nlauncher={launcher:?}\n[experimental]\npane_history=true\n[named_files]\nextra_roots=[{base:?}]\n");
    let runtime = home.join("r");
    let socket = runtime.join("s");
    let root = home.to_str().unwrap();
    let mut server = spawn_server_with_config_and_env(
        &home,
        &runtime,
        &socket,
        &config,
        &[
            ("HOME", root),
            ("HERDR_LOG", "herdr=debug"),
            ("HERDR_DEBUG_OSC_EVIDENCE", "1"),
            ("TMPDIR", root),
            ("PATH", "/usr/bin:/bin"),
            ("XDG_STATE_HOME", root),
            ("XDG_DATA_HOME", root),
            ("XDG_CACHE_HOME", root),
        ],
    );
    wait_for_api(&socket, Duration::from_secs(10));
    let ordinary = ok(
        &socket,
        "workspace.create",
        json!({"cwd":base,"focus":true}),
    );
    let pane = if private {
        ok(
            &socket,
            "pane.spawn_private",
            json!({"key":"test","cwd":work}),
        )["pane_id"]
            .clone()
    } else {
        ok(&socket,"layout.apply",json!({"workspace_id":ordinary["workspace"]["workspace_id"],"root":{"type":"pane","cwd":work,"command":argv}}))["layout"]["focused_pane_id"].clone()
    };
    let target = pane.as_str().unwrap();
    reporter.wait_until_started(Duration::from_secs(10));
    let until = Instant::now() + Duration::from_secs(10);
    while ok(&socket, "pane.get", json!({"pane_id":pane}))["pane"]["agent"] != "claude" {
        assert!(
            Instant::now() < until,
            "stand-in did not register in the pane"
        );
        thread::sleep(Duration::from_millis(40));
    }
    reporter.ok(&[
        "pane",
        "report-agent-session",
        target,
        "--source=herdr:claude",
        "--agent=claude",
        "--seq=1",
        "--agent-session-id=session-mark-491",
        "--session-start-source=startup",
    ]);
    let deadline = Instant::now() + Duration::from_secs(12);
    let file_id = loop {
        let read = ok(
            &socket,
            "pane.read",
            json!({"pane_id":pane,"source":"recent","format":"text","named_files":true}),
        );
        let files = ok(&socket, "pane.files", json!({"pane_id":pane}));
        if let Some(entry) = files["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "opened-mark-812.txt")
        {
            assert!(read["read"]["text"]
                .as_str()
                .unwrap()
                .contains("screen-mark-629"));
            break entry["id"].clone();
        }
        assert!(Instant::now() < deadline, "{read} {files}");
        thread::sleep(Duration::from_millis(60));
    };
    ok(
        &socket,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":file_id}),
    );
    assert_eq!(
        ok(&socket, "pane.get", json!({"pane_id":pane}))["pane"]["agent_session"]["value"],
        "session-mark-491"
    );
    ok(
        &socket,
        "pane.rename",
        json!({"pane_id":pane,"label":"label-mark-403"}),
    );
    ok(
        &socket,
        "pane.set_pinned",
        json!({"pane_id":pane,"pinned":true}),
    );
    ok(
        &socket,
        "pane.set_flag",
        json!({"pane_id":pane,"note":"note-mark-973"}),
    );
    let file = ok(
        &socket,
        "attachment.create",
        json!({"for_pane":pane,"name":"upload-mark-721","bytes_b64":"dXBsb2FkLW1hcmstNzIx"}),
    );
    assert_eq!(
        fs::read(file["path"].as_str().unwrap()).unwrap(),
        b"upload-mark-721"
    );
    let config_dir = home.join(if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    });
    let saved = config_dir.join("session.json");
    let history = config_dir.join("session-history.json");
    let deadline = Instant::now() + Duration::from_secs(16);
    loop {
        if let (Ok(layout), Ok(screen)) = (fs::read_to_string(&saved), fs::read_to_string(&history))
        {
            if private {
                assert!(!layout.contains("note-mark-973"));
                assert!(!screen.contains("screen-mark-629"));
                break;
            }
            if layout.contains("note-mark-973") && screen.contains("screen-mark-629") {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "session save did not complete: {saved:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    // Exercise the next rotation immediately in both arms.
    for entry in config_dir.join("session-snapshots").read_dir().unwrap() {
        fs::File::open(entry.unwrap().path())
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
    }
    ok(&socket, "pane.close", json!({"pane_id":pane}));
    ok(&socket, "server.stop", json!({}));
    server.child.wait().unwrap();
    drop(server);
    let log = fs::read_to_string(config_dir.join("herdr-server.log")).unwrap();
    assert_eq!(log.contains("title-mark-683"), !private);
    let opened = fs::read_to_string(config_dir.join("named-files.log")).unwrap_or_default();
    assert_eq!(opened.contains("opened-mark-812"), !private);
    let journal = fs::read_to_string(config_dir.join("logbook.jsonl")).unwrap();
    let entries: Vec<_> = journal
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|e| e["pane"] == pane)
        .collect();
    assert_eq!(entries.is_empty(), private);
    if !private {
        for kind in ["session_reported", "label_worn", "pane_closed"] {
            assert!(
                entries.iter().any(|e| e["type"] == kind),
                "{kind}: {entries:?}"
            );
        }
    }
    let files = disk_files(&home);
    assert!(files
        .iter()
        .any(|(path, bytes)| path.ends_with("herdr-server.log") && !bytes.is_empty()));
    for mark in [
        "place-mark-307",
        "opened-mark-812",
        "session-mark-491",
        "screen-mark-629",
        "label-mark-403",
        "note-mark-973",
        "upload-mark-721",
    ] {
        let found = files
            .iter()
            .filter(|(path, data)| {
                path.to_string_lossy().contains(mark)
                    || data.windows(mark.len()).any(|w| w == mark.as_bytes())
            })
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        assert_eq!(
            found.is_empty(),
            private,
            "{mark} found in {found:?}, private={private}"
        );
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn private_spawn_marks_the_process_and_its_workspace_before_publication() {
    let base = std::env::temp_dir().join(format!("s{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let launcher = base.join("launcher");
    let cwd = base.join("work");
    fs::create_dir(&cwd).unwrap();
    let plan = json!({"argv":["/bin/sh","-c", "printf '%s\\n' \"$HERDR_PRIVATE\" \"$TMPDIR\" \"$TMP\" \"$TEMP\"; read line || exit; printf '\\033]2;restored-title-marker\\007restored-ready\\n'; exec /bin/cat"],"env":{"HERDR_PRIVATE":"0","TMP":"wrong"},"stays":[{"who":"provider","keeps":"counts","level":"ok"}]});
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\n[ \"$1\" = plan ] || exit 1\ncat > '{}'\nprintf '%s\\n' '{}'\n",
            base.join("stdin").display(),
            plan.to_string().replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = base.join("r");
    let socket = runtime.join("s");
    let home = base.to_str().unwrap();
    let mut server = spawn_server_with_config_and_env(
        &base,
        &runtime,
        &socket,
        &format!("onboarding = false\n[private_panes]\nlauncher = {launcher:?}\n"),
        &[
            ("HERDR_LOG", "herdr=debug"),
            ("HERDR_DEBUG_OSC_EVIDENCE", "1"),
            ("HOME", home),
            ("TMPDIR", home),
            ("PATH", "/usr/bin:/bin"),
            ("XDG_STATE_HOME", home),
            ("XDG_DATA_HOME", home),
            ("XDG_CACHE_HOME", home),
        ],
    );
    wait_for_api(&socket, Duration::from_secs(10));
    let spawned = ok(
        &socket,
        "pane.spawn_private",
        json!({"key":"rig","cwd":cwd}),
    );
    assert_eq!(spawned["type"], "private_pane_spawned");
    let instance = spawned["private_instance"]
        .as_str()
        .expect("spawn returned a private instance");
    assert!(!instance.is_empty());
    let input: Value = serde_json::from_slice(&fs::read(base.join("stdin")).unwrap()).unwrap();
    assert_eq!(
        input,
        json!({"key":"rig","permissions":null,"cwd":cwd.canonicalize().unwrap()})
    );
    let pane = &spawned["pane_id"];
    let info = ok(&socket, "pane.get", json!({"pane_id":pane}));
    assert_eq!(info["pane"]["private"], true);
    assert_eq!(info["pane"]["private_instance"], instance);
    assert_eq!(
        info["pane"]["private_rig"],
        json!({"key":"rig","stays":plan["stays"]})
    );
    for (method, key, kind) in [
        ("workspace.get", "workspace_id", "workspace"),
        ("tab.get", "tab_id", "tab"),
    ] {
        assert_eq!(
            ok(&socket, method, json!({(key):spawned[key]}))[kind]["private"],
            true
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let folder = loop {
        let read = ok(
            &socket,
            "pane.read",
            json!({"pane_id":pane,"source":"recent_unwrapped","format":"text"}),
        );
        let lines: Vec<_> = read["read"]["text"]
            .as_str()
            .unwrap_or("")
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if let [sign, dir, tmp, temp] = lines.as_slice() {
            assert_eq!(*sign, "1");
            assert_eq!(dir, tmp);
            assert_eq!(dir, temp);
            break PathBuf::from(dir);
        }
        assert!(Instant::now() < deadline, "{read}");
        thread::sleep(Duration::from_millis(30));
    };
    assert_eq!(
        fs::metadata(&folder).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_ne!(folder.file_name().unwrap().to_str().unwrap(), instance);
    let upload = ok(
        &socket,
        "attachment.create",
        json!({"for_pane":pane,"name":"attached","bytes_b64":"d29ya3M="}),
    );
    let file = PathBuf::from(upload["path"].as_str().unwrap());
    let begin = ok(
        &socket,
        "attachment.begin",
        json!({"for_pane":pane,"name":"partial","size":6}),
    );
    let handle = &begin["upload_id"];
    ok(
        &socket,
        "attachment.append",
        json!({"upload_id":handle,"offset":0,"bytes_b64":"YWJj"}),
    );
    assert_eq!(fs::read(&file).unwrap(), b"works");
    let ordinary = ok(&socket, "workspace.create", json!({"cwd":base}));
    assert!(ordinary["root_pane"].get("private_instance").is_none());
    let other = &ordinary["root_pane"]["pane_id"];
    let plugin = base.join("plugin");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("herdr-plugin.toml"),
        r#"
id = "example.pane"
name = "Example Pane"
version = "0.1.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos"]
[[panes]]
id = "example"
title = "Example"
command = ["/bin/cat"]
"#,
    )
    .unwrap();
    ok(&socket, "plugin.link", json!({"path":plugin}));
    ok(&socket, "pane.focus", json!({"pane_id":pane}));
    for placement in ["tab", "split", "zoomed", "overlay"] {
        assert_eq!(
            call(
                &socket,
                "plugin.pane.open",
                json!({"plugin_id":"example.pane","entrypoint":"example","placement":placement})
            )["error"]["code"],
            "private_pane",
            "{placement}"
        );
    }
    for (method, params) in [
        ("pane.edit_scrollback", json!({"pane_id":pane})),
        (
            "pane.split",
            json!({"target_pane_id":pane,"direction":"right"}),
        ),
        (
            "tab.create",
            json!({"workspace_id":spawned["workspace_id"]}),
        ),
        (
            "layout.apply",
            json!({"tab_id":spawned["tab_id"],"root":{"type":"pane"}}),
        ),
        (
            "pane.move",
            json!({"pane_id":pane,"destination":{"type":"new_workspace"}}),
        ),
        (
            "pane.move",
            json!({"pane_id":other,"destination":{"type":"tab","tab_id":spawned["tab_id"],"split":"right"}}),
        ),
        (
            "pane.move",
            json!({"pane_id":other,"destination":{"type":"new_tab","workspace_id":spawned["workspace_id"]}}),
        ),
    ] {
        assert_eq!(
            call(&socket, method, params)["error"]["code"],
            "private_pane",
            "{method}"
        );
    }
    ok(
        &socket,
        "pane.set_flag",
        json!({"pane_id":pane,"note":"handoff-note-82"}),
    );
    ok(
        &socket,
        "pane.rename",
        json!({"pane_id":pane,"label":"handoff-label-23"}),
    );
    let sibling = ok(
        &socket,
        "pane.spawn_private",
        json!({"key":"rig","cwd":cwd}),
    );
    let sibling_instance = sibling["private_instance"].as_str().unwrap();
    assert_ne!(sibling_instance, instance);
    let sibling = &sibling["pane_id"];
    let sibling_file = ok(
        &socket,
        "attachment.create",
        json!({"for_pane":sibling,"name":"sibling","bytes_b64":"eA=="}),
    );
    let sibling_file = PathBuf::from(sibling_file["path"].as_str().unwrap());
    let _stop_replacement = StopTestServerOnDrop(socket.clone());
    let importer = base.join("importer");
    fs::write(
        &importer,
        format!(
            "#!/bin/sh\nexport HERDR_TEST_HANDOFF_IMPORT_FAIL=after_restored\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_herdr").replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&importer, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(call(
        &socket,
        "server.live_handoff",
        json!({"import_exe":importer})
    )
    .get("error")
    .is_some());
    assert!(folder.is_dir());
    assert_eq!(fs::read(&file).unwrap(), b"works");
    let replacement_pid = base.join("replacement-pid");
    fs::write(
        &importer,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\nexec '{}' \"$@\"\n",
            replacement_pid.display(),
            env!("CARGO_BIN_EXE_herdr").replace('\'', "'\\''")
        ),
    )
    .unwrap();
    ok(
        &socket,
        "server.live_handoff",
        json!({"import_exe":importer}),
    );
    server.child.wait().unwrap();
    wait_for_api(&socket, Duration::from_secs(10));
    let restored = ok(&socket, "pane.get", json!({"pane_id":pane}));
    assert_eq!(restored["pane"]["private_rig"], info["pane"]["private_rig"]);
    assert_eq!(restored["pane"]["private_instance"], instance);
    ok(
        &socket,
        "pane.send_keys",
        json!({"pane_id":pane,"keys":["Enter"]}),
    );
    wait_for_output(&socket, pane.as_str().unwrap(), "restored-ready");
    let snapshot = ok(&socket, "session.snapshot", json!({}));
    let panes = snapshot["snapshot"]["panes"].as_array().unwrap();
    for (id, expected) in [(pane, instance), (sibling, sibling_instance)] {
        assert_eq!(
            panes.iter().find(|entry| entry["pane_id"] == *id).unwrap()["private_instance"],
            expected
        );
    }
    assert!(folder.is_dir());
    assert_eq!(fs::read(&file).unwrap(), b"works");
    ok(
        &socket,
        "attachment.append",
        json!({"upload_id":handle,"offset":3,"bytes_b64":"ZGVm"}),
    );
    let committed = ok(
        &socket,
        "attachment.commit",
        json!({"upload_id":handle,"size":6}),
    );
    let committed = PathBuf::from(committed["path"].as_str().unwrap());
    fs::remove_file(&launcher).unwrap();
    assert!(ok(&socket, "ping", json!({}))["capabilities"]
        .get("private_panes")
        .is_none());
    assert_eq!(
        ok(&socket, "pane.get", json!({"pane_id":pane}))["pane"]["private"],
        true
    );
    assert_eq!(fs::read(&committed).unwrap(), b"abcdef");
    let begin = ok(
        &socket,
        "attachment.begin",
        json!({"for_pane":pane,"name":"unfinished","size":6}),
    );
    let handle = &begin["upload_id"];
    ok(&socket, "pane.close", json!({"pane_id":pane}));
    assert!(!file.exists());
    assert!(!committed.exists());
    assert_eq!(fs::read(&sibling_file).unwrap(), b"x");
    ok(
        &socket,
        "pane.send_keys",
        json!({"pane_id":sibling,"keys":["ctrl+d"]}),
    );
    let until = Instant::now() + Duration::from_secs(5);
    while call(&socket, "pane.get", json!({"pane_id":sibling}))
        .get("result")
        .is_some()
    {
        assert!(
            Instant::now() < until,
            "a private command was replaced by another process"
        );
        thread::sleep(Duration::from_millis(30));
    }
    assert!(!sibling_file.exists());
    assert_eq!(
        call(
            &socket,
            "attachment.create",
            json!({"for_pane":pane,"bytes_b64":"YQ==","name":"gone"})
        )["error"]["code"],
        "pane_not_found"
    );
    for (_, bytes) in disk_files(&base.join(if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    })) {
        for mark in [
            "handoff-label-23",
            "handoff-note-82",
            "restored-title-marker",
            instance,
            sibling_instance,
        ] {
            assert!(!bytes.windows(mark.len()).any(|w| w == mark.as_bytes()));
        }
    }
    for (method, params) in [
        (
            "attachment.append",
            json!({"upload_id":handle,"offset":3,"bytes_b64":"ZGVm"}),
        ),
        ("attachment.commit", json!({"upload_id":handle,"size":3})),
    ] {
        assert_eq!(
            call(&socket, method, params)["error"]["code"],
            "attachment_unknown_upload"
        );
    }
    assert!(!folder.exists());
    ok(&socket, "server.stop", json!({}));
    let replacement = fs::read_to_string(replacement_pid)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::kill(replacement, 0) } == 0 {
        assert!(Instant::now() < until, "replacement server did not exit");
        thread::sleep(Duration::from_millis(30));
    }
    drop(server);
    fs::remove_dir_all(base).unwrap();
}
