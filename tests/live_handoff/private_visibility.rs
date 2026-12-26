use super::*;
use private_pane::{device, device_call};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;

#[path = "public_walk.rs"]
mod public_walk;

const TOKEN: &str = "visibility-test";

#[test]
fn a_noop_in_visible_workspace_order_preserves_the_desk_order() {
    let home = std::env::temp_dir().join(format!("order{}", std::process::id()));
    let mut server = Fixture::start(&home, unused_local_port());
    let mut owner = device(server.address, TOKEN, true);
    let id = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "pane.spawn_private",
        json!({"key":"fixture","cwd":home}),
    ));
    let before = device_call(&mut owner, "workspace.list", json!({}))["result"].clone();
    for (method, params) in [
        (
            "workspace.move",
            json!({"workspace_id":id,"insert_index":1}),
        ),
        ("workspace.move_block", json!({"workspace_ids":[id]})),
    ] {
        assert_ok(server.local(method, params));
        assert_eq!(
            device_call(&mut owner, "workspace.list", json!({}))["result"],
            before
        );
    }
    assert_ok(server.local("server.stop", json!({})));
    server.server.child.wait().unwrap();
    drop(server);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn noop_order_change_across_private_workspace_emits_no_public_event() {
    let home = std::env::temp_dir().join(format!("order-ev{}", std::process::id()));
    let mut f = Fixture::start(&home, unused_local_port());
    let mut owner = device(f.address, TOKEN, true);
    let mut legacy = device(f.address, TOKEN, false);
    let mut opted = device(f.address, TOKEN, true);
    let sub = json!({"subscriptions":[
        {"type":"workspace.moved"},
        {"type":"workspace.reordered"},
        {"type":"workspace.renamed"}
    ]});
    assert_ok(device_call(&mut legacy, "events.subscribe", sub.clone()));
    assert_ok(device_call(&mut opted, "events.subscribe", sub));

    let w1 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    let w2 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    let w_priv = device_call(
        &mut owner,
        "pane.spawn_private",
        json!({"key":"fixture","cwd":home}),
    )["result"]["workspace_id"]
        .clone();

    // Desk: [w_priv, w1, w2]; public: [w1, w2]
    assert_ok(device_call(
        &mut owner,
        "workspace.move",
        json!({"workspace_id":w_priv,"insert_index":0}),
    ));
    // Move w1 across w_priv: Desk [w1, w_priv, w2], public still [w1, w2]
    assert_ok(device_call(
        &mut owner,
        "workspace.move",
        json!({"workspace_id":w1,"insert_index":0}),
    ));
    // Move mixed block [w_priv, w1] before w2: Desk [w_priv, w1, w2], public still [w1, w2]
    assert_ok(device_call(
        &mut owner,
        "workspace.move_block",
        json!({"workspace_ids":[w_priv,w1],"before_workspace_id":w2}),
    ));
    // Real public order change: move w2 to front -> Desk [w2, w_priv, w1], public [w2, w1]
    assert_ok(device_call(
        &mut owner,
        "workspace.move",
        json!({"workspace_id":w2,"insert_index":0}),
    ));
    assert_ok(device_call(
        &mut owner,
        "workspace.rename",
        json!({"workspace_id":w1,"label":"done"}),
    ));

    let collect_until_rename = |ws: &mut WebSocket<TcpStream>| {
        let mut events = Vec::new();
        loop {
            if let Message::Text(text) = ws.read().unwrap() {
                let v: Value = serde_json::from_str(&text).unwrap();
                if v["event"] == "workspace_renamed" {
                    break events;
                }
                events.push(v);
            }
        }
    };

    let opted_events = collect_until_rename(&mut opted);
    let legacy_events = collect_until_rename(&mut legacy);
    assert_eq!(opted_events.len(), 4, "{opted_events:?}");
    assert_eq!(legacy_events.len(), 1, "{legacy_events:?}");
    assert_eq!(legacy_events[0]["event"], "workspace_moved");
    assert_eq!(legacy_events[0]["data"]["workspace_id"], w2);

    assert_ok(f.local("server.stop", json!({})));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn only_the_placed_sender_can_report_for_its_private_pane() {
    const NAME: &str = "private_visibility::only_the_placed_sender_can_report_for_its_private_pane";
    if let Some(dir) = std::env::var_os("HERDR_TEST_REPORT_DIRECTORY") {
        let dir = PathBuf::from(dir);
        let command = dir.join("calls");
        assert!(support::wait_until(
            Duration::from_secs(10),
            Duration::from_millis(10),
            || command.is_file()
        ));
        let calls: Vec<Value> = serde_json::from_slice(&fs::read(command).unwrap()).unwrap();
        let answers: Vec<_> = calls
            .into_iter()
            .map(|call| request(&dir.join("r/s"), call))
            .collect();
        fs::write(
            dir.join("pending-answers"),
            serde_json::to_vec(&answers).unwrap(),
        )
        .unwrap();
        fs::rename(dir.join("pending-answers"), dir.join("answers")).unwrap();
        assert!(support::wait_until(
            Duration::from_secs(10),
            Duration::from_millis(10),
            || dir.join("done").is_file()
        ));
        return;
    }
    let home = std::env::temp_dir().join(format!("report{}", std::process::id()));
    let mut f = Fixture::start(&home, unused_local_port());
    let mut owner = device(f.address, TOKEN, true);
    let sibling = device_call(
        &mut owner,
        "pane.spawn_private",
        json!({"key":"test","cwd":home}),
    )["result"]["pane_id"]
        .clone();
    let plan = json!({"argv":[std::env::current_exe().unwrap(),"--exact",NAME],"env":{"HERDR_TEST_REPORT_DIRECTORY":home},"stays":[]});
    fs::write(
        home.join("launcher"),
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n",
            plan.to_string().replace('\'', "'\"'\"'")
        ),
    )
    .unwrap();
    let own = device_call(
        &mut owner,
        "pane.spawn_private",
        json!({"key":"test","cwd":home}),
    )["result"]["pane_id"]
        .clone();
    assert!(own.is_string() && sibling.is_string());
    let mut calls = Vec::new();
    let reports = [
        (
            "pane.report_agent",
            json!({"source":"fixture","agent":"fixture","state":"working"}),
        ),
        (
            "pane.report_agent_session",
            json!({"source":"fixture","agent":"fixture","agent_session_id":"fixture-session"}),
        ),
        (
            "pane.report_metadata",
            json!({"source":"fixture","title":"running"}),
        ),
        ("pane.clear_agent_authority", json!({"source":"fixture"})),
        (
            "pane.release_agent",
            json!({"source":"fixture","agent":"fixture"}),
        ),
    ];
    for (method, params) in &reports {
        for target in [&own, &sibling] {
            let mut params = params.clone();
            params["pane_id"] = target.clone();
            assert_eq!(
                f.local(method, params.clone())["error"]["code"],
                "pane_not_found"
            );
            calls.push(json!({"id":"report","method":method,"params":params}));
        }
    }
    for (method, params) in [
        ("pane.get", json!({"pane_id":own})),
        ("pane.send_text", json!({"pane_id":own,"text":"x"})),
        ("pane.close", json!({"pane_id":own})),
    ] {
        calls.push(json!({"id":"other","method":method,"params":params}));
    }
    fs::write(home.join("pending"), serde_json::to_vec(&calls).unwrap()).unwrap();
    fs::rename(home.join("pending"), home.join("calls")).unwrap();
    assert!(support::wait_until(
        Duration::from_secs(10),
        Duration::from_millis(10),
        || home.join("answers").is_file()
    ));
    let replies: Vec<Value> =
        serde_json::from_slice(&fs::read(home.join("answers")).unwrap()).unwrap();
    assert_eq!(calls.len(), replies.len());
    for (i, reply) in replies.iter().enumerate() {
        if i < reports.len() * 2 && i % 2 == 0 {
            assert!(reply.get("result").is_some(), "{reply}");
        } else {
            assert!(reply.get("error").is_some(), "{reply}");
        }
    }
    assert_ok(device_call(&mut owner, "pane.get", json!({"pane_id":own})));
    fs::write(home.join("done"), "").unwrap();
    assert_ok(f.local("server.stop", json!({})));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn subscribers_keep_the_visibility_an_event_had_when_queued() {
    let home = std::env::temp_dir().join(format!("ev{}", std::process::id()));
    let mut f = Fixture::start(&home, unused_local_port());
    let mut actor = device(f.address, TOKEN, true);
    let mut streams = Vec::new();
    for kind in [
        "workspace.created",
        "tab.created",
        "pane.created",
        "pane.updated",
        "layout.updated",
        "pane.closed",
        "workspace.closed",
    ] {
        let subscribe = json!({"subscriptions":[{"type":kind}]});
        let mut local = UnixStream::connect(&f.socket).unwrap();
        local
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(
            local,
            "{}",
            json!({"id":"s","method":"events.subscribe","params":subscribe})
        )
        .unwrap();
        let mut local = BufReader::new(local).lines();
        assert_ok(serde_json::from_str(&local.next().unwrap().unwrap()).unwrap());
        let mut old = device(f.address, TOKEN, false);
        let mut opted = device(f.address, TOKEN, true);
        for ws in [&mut old, &mut opted] {
            assert_ok(device_call(ws, "events.subscribe", subscribe.clone()));
        }
        streams.push((kind, local, old, opted));
    }
    let spawned = device_call(
        &mut actor,
        "pane.spawn_private",
        json!({"key":"fixture","cwd":home,"focus":true}),
    );
    let pane = &spawned["result"]["pane_id"];
    let instance = &spawned["result"]["private_instance"];
    assert!(instance.is_string());
    assert_ok(device_call(
        &mut actor,
        "pane.report_metadata",
        json!({"pane_id":pane,"source":"fixture","tokens":{"key":"value"}}),
    ));
    assert_ok(device_call(
        &mut actor,
        "pane.report_agent",
        json!({"pane_id":pane,"source":"fixture","agent":"fixture","state":"working"}),
    ));
    let matched = device_call(
        &mut actor,
        "events.wait",
        json!({"match_event":{"event":"pane_agent_status_changed","pane_id":pane,"agent_status":"working"},"timeout_ms":2000}),
    );
    let status = &matched["result"]["event"]["data"];
    assert_eq!(status["private"], true, "{matched}");
    assert_eq!(&status["private_instance"], instance);
    let mut old_status = device(f.address, TOKEN, false);
    let status_stream = |id: &Value| json!({"subscriptions":[{"type":"pane.agent_status_changed","pane_id":id,"agent_status":"working"}]});
    let missing = device_call(
        &mut old_status,
        "events.subscribe",
        status_stream(&json!("absent")),
    );
    let hidden = device_call(&mut old_status, "events.subscribe", status_stream(pane));
    assert_eq!(hidden["error"]["code"], missing["error"]["code"]);
    assert!(hidden.get("result").is_none());
    assert_ok(device_call(
        &mut actor,
        "pane.rename",
        json!({"pane_id":pane,"label":"unpublished"}),
    ));
    assert_ok(device_call(
        &mut actor,
        "pane.close",
        json!({"pane_id":pane}),
    ));
    let late_params = json!({"subscriptions":[{"type":"pane.closed"}]});
    let mut late = device(f.address, TOKEN, false);
    assert_ok(device_call(
        &mut late,
        "events.subscribe",
        late_params.clone(),
    ));
    let mut late_local = UnixStream::connect(&f.socket).unwrap();
    late_local
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(
        late_local,
        "{}",
        json!({"id":"late","method":"events.subscribe","params":late_params})
    )
    .unwrap();
    let mut late_local = BufReader::new(late_local).lines();
    assert_ok(serde_json::from_str(&late_local.next().unwrap().unwrap()).unwrap());
    let barrier = device_call(
        &mut actor,
        "workspace.create",
        json!({"cwd":home,"label":"barrier"}),
    );
    let ordinary = &barrier["result"]["root_pane"];
    assert_ok(device_call(
        &mut actor,
        "pane.report_metadata",
        json!({"pane_id":ordinary["pane_id"],"source":"fixture","tokens":{"key":"value"}}),
    ));
    assert_ok(device_call(
        &mut actor,
        "pane.rename",
        json!({"pane_id":ordinary["pane_id"],"label":"visible"}),
    ));
    assert_ok(device_call(
        &mut actor,
        "pane.close",
        json!({"pane_id":ordinary["pane_id"]}),
    ));
    fn subject(row: &Value) -> &Value {
        let data = &row["data"];
        ["pane", "workspace", "tab", "layout"]
            .iter()
            .find_map(|k| data.get(*k))
            .unwrap_or(data)
    }
    let next = |ws: &mut WebSocket<TcpStream>| loop {
        if let Message::Text(text) = ws.read().unwrap() {
            break serde_json::from_str::<Value>(&text).unwrap();
        }
    };
    for first in [
        next(&mut late),
        serde_json::from_str(&late_local.next().unwrap().unwrap()).unwrap(),
    ] {
        assert_eq!(first["data"]["pane_id"], ordinary["pane_id"]);
        assert!(first["data"].get("private").is_none());
    }
    for (kind, mut local, mut old, mut opted) in streams {
        for row in [
            serde_json::from_str(
                &local
                    .next()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("local {kind}: {e}")),
            )
            .unwrap(),
            next(&mut old),
        ] {
            assert_eq!(
                subject(&row)["workspace_id"],
                ordinary["workspace_id"],
                "{kind}: {row}"
            );
            assert!(subject(&row).get("private").is_none(), "{row}");
        }
        let mut received = 0;
        loop {
            let row = next(&mut opted);
            let subject = subject(&row);
            if subject["workspace_id"] == ordinary["workspace_id"] {
                break;
            }
            assert_eq!(subject["private"], true, "{row}");
            assert_eq!(
                subject["workspace_id"], spawned["result"]["workspace_id"],
                "{row}"
            );
            if subject.get("pane_id").is_some() || kind == "layout.updated" {
                assert_eq!(&subject["private_instance"], instance, "{row}");
            }
            received += 1;
        }
        assert!(received > 0, "missing private {kind}");
    }
    assert_ok(f.local("server.stop", json!({})));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
}

struct Fixture {
    server: SpawnedHerdr,
    socket: PathBuf,
    address: SocketAddr,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // The caller removes the home immediately after drop. Keep the PTY
        // and PID registration until the server has finished its last writes.
        let child = &mut *self.server.child;
        support::stop_spawned_herdr(child);
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Ok(None) = child.try_wait() {
            if Instant::now() >= deadline {
                if let Some(pid) = child.process_id() {
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                    let _ = child.wait();
                }
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Fixture {
    fn start(home: &Path, port: u16) -> Self {
        Self::start_with_config(home, port, "", &[])
    }

    fn start_with_config(
        home: &Path,
        port: u16,
        extra_config: &str,
        extra_env: &[(&str, &str)],
    ) -> Self {
        fs::create_dir(home).unwrap();
        let launcher = home.join("launcher");
        fs::write(
            &launcher,
            "#!/bin/sh\ncat >/dev/null\necho '{\"argv\":[\"/bin/cat\"],\"env\":{},\"stays\":[]}'\n",
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = home.join("r");
        let socket = runtime.join("s");
        let config = format!(
            "{}\n[private_panes]\nlauncher={launcher:?}\n{extra_config}",
            websocket_config(port, TOKEN),
        );
        let h = home.to_str().unwrap();
        let server = spawn_server_with_config_and_env(
            home,
            &runtime,
            &socket,
            &config,
            &[
                ("HOME", h),
                ("TMPDIR", h),
                ("XDG_STATE_HOME", h),
                ("XDG_CACHE_HOME", h),
                ("XDG_DATA_HOME", h),
                ("PATH", "/usr/bin:/bin"),
                ("PS1", "$ "),
            ]
            .into_iter()
            .chain(extra_env.iter().copied())
            .collect::<Vec<_>>(),
        );
        wait_for_api(&socket, Duration::from_secs(10));
        let address = ([127, 0, 0, 1], port).into();
        wait_for_websocket_listener(address, Duration::from_secs(5));
        Self {
            server,
            socket,
            address,
        }
    }

    fn local(&self, method: &str, params: Value) -> Value {
        request(
            &self.socket,
            json!({"id":"request","method":method,"params":params}),
        )
    }
}

// Required wire parameters are drawn from the published request schema. Supply
// real resource targets, including optional targets, to exercise lookup.
fn sample(schema: &Value, defs: &Value, key: &str, ids: &Value) -> Value {
    if let Some(name) = schema["$ref"].as_str() {
        return sample(&defs[name.rsplit('/').next().unwrap()], defs, key, ids);
    }
    if let Some(v) = schema.get("const") {
        return v.clone();
    }
    if let Some(v) = schema["enum"].as_array() {
        return v[0].clone();
    }
    for alt in ["oneOf", "anyOf"] {
        if let Some(branches) = schema[alt].as_array() {
            return sample(&branches[0], defs, key, ids);
        }
    }
    let kind = schema["type"]
        .as_str()
        .or_else(|| schema["type"][0].as_str());
    match kind {
        Some("object") => {
            let mut params = serde_json::Map::new();
            for (name, prop) in schema["properties"].as_object().into_iter().flatten() {
                let target = matches!(
                    name.as_str(),
                    "pane_id"
                        | "workspace_id"
                        | "tab_id"
                        | "target_pane_id"
                        | "source_pane_id"
                        | "for_pane"
                );
                if target
                    || schema["required"]
                        .as_array()
                        .is_some_and(|r| r.iter().any(|v| v == name))
                {
                    params.insert(name.clone(), sample(prop, defs, name, ids));
                }
            }
            Value::Object(params)
        }
        Some("string") => match key {
            "target" | "pane_id" | "target_pane_id" | "source_pane_id" | "for_pane" => {
                ids["pane_id"].clone()
            }
            "workspace_id" | "tab_id" => ids[key].clone(),
            _ => json!("sample"),
        },
        Some("array") => json!([]),
        Some("integer" | "number") => json!(1),
        Some("boolean") => json!(false),
        _ => Value::Null,
    }
}

// Clocks and generated identifiers differ between independent server processes.
// Preserve presence, nulls, row order, focus, labels, counts and every error byte.
fn normalize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if matches!(
                    key.as_str(),
                    "input_or_command_at"
                        | "agent_status_changed_at"
                        | "created_at_unix"
                        | "last_seen_unix"
                        | "terminal_id"
                        | "credential_id"
                ) && !value.is_null()
                {
                    *value = json!("<generated>");
                } else {
                    normalize(value);
                }
            }
        }
        Value::Array(array) => array.iter_mut().for_each(normalize),
        _ => {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Observer {
    Local,
    Device,
    OrdinaryPane,
    PrivatePane,
}

fn shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

const TABLE_TEST: &str =
    "private_visibility::every_method_answers_as_on_a_server_without_the_private_pane";

fn serve_table_requests(home: &Path) {
    let mut stream = UnixStream::connect(home.join("driver")).unwrap();
    let input = BufReader::new(stream.try_clone().unwrap());
    for line in input.lines() {
        let input: Value = serde_json::from_str(&line.unwrap()).unwrap();
        writeln!(stream, "{}", request(&home.join("r/s"), input)).unwrap();
    }
}

fn answers(
    home: &Path,
    port: u16,
    with_private: bool,
    observer: Observer,
    ids: &mut Value,
) -> BTreeMap<String, Value> {
    let mut f = Fixture::start(home, port);
    let mut owner = device(f.address, TOKEN, true);
    let ordinary = device_call(
        &mut owner,
        "workspace.create",
        json!({"cwd":home,"focus":true}),
    );
    let public = ordinary["result"]["root_pane"].clone();
    assert!(public["pane_id"].is_string());
    let driver = UnixListener::bind(home.join("driver")).unwrap();
    let in_pane =
        observer == Observer::OrdinaryPane || observer == Observer::PrivatePane && with_private;
    let helper = std::env::current_exe().unwrap();
    if observer == Observer::OrdinaryPane {
        let command = format!(
            "HERDR_TEST_TABLE_HOME={} exec {} --exact {}",
            shell_arg(home.to_str().unwrap()),
            shell_arg(helper.to_str().unwrap()),
            TABLE_TEST
        );
        assert_ok(device_call(
            &mut owner,
            "pane.send_input",
            json!({"pane_id":public["pane_id"],"text":command,"keys":["Enter"]}),
        ));
    } else if observer == Observer::PrivatePane && with_private {
        let plan = json!({"argv":[helper,"--exact",TABLE_TEST],"env":{"HERDR_TEST_TABLE_HOME":home},"stays":[]});
        fs::write(
            home.join("launcher"),
            format!(
                "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' {}\n",
                shell_arg(&plan.to_string())
            ),
        )
        .unwrap();
    }
    if with_private {
        *ids = device_call(
            &mut owner,
            "pane.spawn_private",
            json!({"cwd":home,"key":"test","focus":true}),
        )["result"]
            .clone();
        assert!(ids["pane_id"].is_string());
        if observer == Observer::PrivatePane {
            fs::write(home.join("launcher"),"#!/bin/sh\ncat >/dev/null\necho '{\"argv\":[\"/bin/cat\"],\"env\":{},\"stays\":[]}'\n").unwrap();
            ids["other_private_pane"] = device_call(
                &mut owner,
                "pane.spawn_private",
                json!({"cwd":home,"key":"sibling"}),
            )["result"]["pane_id"]
                .clone();
        }
        assert_ok(device_call(
            &mut owner,
            "pane.report_agent",
            json!({"source":"fixture","agent":"fixture","state":"working","pane_id":ids["pane_id"]}),
        ));
        assert_ok(device_call(
            &mut owner,
            "workspace.move",
            json!({"workspace_id":ids["workspace_id"],"insert_index":0}),
        ));
    } else {
        assert!(
            device_call(&mut owner, "pane.get", json!({"pane_id":ids["pane_id"]}))
                .get("error")
                .is_some()
        );
    }
    let schema: Value =
        serde_json::from_str(include_str!("../../docs/next/api/herdr-api.schema.json")).unwrap();
    let schema = &schema["schemas"]["request"];
    let mut legacy = device(f.address, TOKEN, false);
    let mut peer = if in_pane {
        driver.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        Some(loop {
            match driver.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(8)))
                        .unwrap();
                    break BufReader::new(stream);
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("pane test sender: {error}"),
            }
        })
    } else {
        None
    };
    let mut observe = |method: &str, params: Value| {
        if let Some(stream) = peer.as_mut() {
            writeln!(
                stream.get_mut(),
                "{}",
                json!({"id":"request","method":method,"params":params})
            )
            .unwrap();
            let mut reply = String::new();
            stream
                .read_line(&mut reply)
                .unwrap_or_else(|e| panic!("{observer:?} {method}: {e}"));
            return serde_json::from_str(&reply).unwrap();
        }
        if observer != Observer::Device {
            f.local(method, params)
        } else if method == "events.subscribe" {
            device_call(&mut device(f.address, TOKEN, false), method, params)
        } else {
            device_call(&mut legacy, method, params)
        }
    };
    let mut rows = BTreeMap::new();
    assert_ok(device_call(
        &mut owner,
        "pane.report_agent",
        json!({"source":"fixture","agent":"fixture","state":"working","pane_id":public["pane_id"]}),
    ));
    for (method, params) in [
        ("pane.list", json!({})),
        ("tab.list", json!({})),
        ("pane.layout", json!({})),
        ("pane.get", json!({"pane_id":public["pane_id"]})),
        ("workspace.get", json!({"workspace_id":"1"})),
        ("agent.get", json!({"target":public["pane_id"]})),
        (
            "workspace.move",
            json!({"workspace_id":public["workspace_id"],"insert_index":2}),
        ),
    ] {
        let mut reply = observe(method, params);
        normalize(&mut reply);
        rows.insert(format!("{method} visible"), reply);
    }
    for branch in schema["oneOf"].as_array().unwrap() {
        let method = branch["properties"]["method"]["const"].as_str().unwrap();
        if method == "server.stop" {
            continue;
        } // Stop after observing every other method.
        let mut params = match method {
            "password_request.ask" if observer == Observer::OrdinaryPane => {
                json!({"prompt":"","secret":{"kind":"code","name":"FIXTURE","run":{"path":"/bin/true","argv":["/bin/true"],"cwd":home}}})
            }
            "events.wait" => {
                json!({"match_event":{"event":"pane_closed","pane_id":ids["pane_id"]},"timeout_ms":1})
            }
            "agent.wait" => json!({"target":ids["pane_id"],"until":["idle"],"timeout_ms":1}),
            "pane.wait_for_output" => {
                json!({"pane_id":ids["pane_id"],"source":"recent","match":{"type":"substring","value":"never"},"timeout_ms":1})
            }
            "workspace.create" => json!({"source_workspace_id":ids["workspace_id"]}),
            "workspace.move_block" => json!({"workspace_ids":[ids["workspace_id"]]}),
            "server.live_handoff" => json!({"expected_protocol":0}),
            "credential.mint" => json!({"label":"x".repeat(1024)}),
            "credential.revoke" => json!({"credential_id":"absent"}),
            "attachment.begin" | "attachment.create" => {
                json!({"for_pane":ids["pane_id"],"name":"fixture","size":0,"bytes_b64":""})
            }
            _ => sample(&branch["properties"]["params"], &schema["$defs"], "", ids),
        };
        if observer == Observer::PrivatePane
            && matches!(
                method,
                "pane.report_agent"
                    | "pane.report_agent_session"
                    | "pane.report_metadata"
                    | "pane.clear_agent_authority"
                    | "pane.release_agent"
            )
        {
            params["pane_id"] = ids["other_private_pane"].clone();
        }
        let mut reply = observe(method, params);
        normalize(&mut reply);
        rows.insert(method.to_owned(), reply);
    }
    rows.insert("server.stop".to_owned(), observe("server.stop", json!({})));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
    rows
}

#[test]
fn every_method_answers_as_on_a_server_without_the_private_pane() {
    if let Some(home) = std::env::var_os("HERDR_TEST_TABLE_HOME") {
        serve_table_requests(Path::new(&home));
        return;
    }
    let home = std::env::temp_dir().join(format!("tw{}", std::process::id()));
    let port = unused_local_port();
    for observer in [
        Observer::Device,
        Observer::Local,
        Observer::OrdinaryPane,
        Observer::PrivatePane,
    ] {
        let mut ids = Value::Null;
        let actual = answers(&home, port, true, observer, &mut ids);
        let expected = answers(&home, port, false, observer, &mut ids);
        if serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap() {
            continue;
        }
        assert_eq!(actual.len(), expected.len());
        let differences: Vec<_> = actual
            .iter()
            .filter(|(m, v)| expected.get(*m) != Some(*v))
            .map(|(m, _)| m)
            .collect();
        if let Some(first) = differences.first() {
            assert_eq!(
                actual[*first], expected[*first],
                "observer={observer:?}, different methods: {differences:?}"
            );
        }
        panic!("different encoded replies for {observer:?}");
    }
}

#[test]
fn workspace_close_events_keep_visible_numbers_and_focus() {
    let home = std::env::temp_dir().join(format!("wsclose{}", std::process::id()));
    let mut f = Fixture::start(&home, unused_local_port());
    let mut owner = device(f.address, TOKEN, true);
    let mut legacy = device(f.address, TOKEN, false);
    let mut opted = device(f.address, TOKEN, true);
    let sub = json!({"subscriptions":[{"type":"workspace.closed"},{"type":"worktree.removed"}]});
    assert_ok(device_call(&mut legacy, "events.subscribe", sub.clone()));
    assert_ok(device_call(&mut opted, "events.subscribe", sub));

    let next_ws_event = |ws: &mut WebSocket<TcpStream>, kind: &str, id: &Value| loop {
        if let Message::Text(text) = ws.read().unwrap() {
            let v: Value = serde_json::from_str(&text).unwrap();
            if v["event"] == kind && v["data"]["workspace_id"] == *id {
                return v;
            }
        }
    };

    // 1. Public caller closes ordinary workspace behind a focused private workspace.
    let w1 = device_call(
        &mut owner,
        "workspace.create",
        json!({"cwd":home,"focus":true}),
    )["result"]["workspace"]["workspace_id"]
        .clone();
    let w2 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    let w_priv = device_call(
        &mut owner,
        "pane.spawn_private",
        json!({"key":"fixture","cwd":home,"focus":true}),
    )["result"]["workspace_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "workspace.move",
        json!({"workspace_id":w_priv,"insert_index":0}),
    ));
    // Desk: [w_priv (#1, focused), w1 (#2, public #1, focused), w2 (#3, public #2)]
    assert_ok(f.local("workspace.close", json!({"workspace_id":w2})));
    let leg_w2 = next_ws_event(&mut legacy, "workspace_closed", &w2);
    let opt_w2 = next_ws_event(&mut opted, "workspace_closed", &w2);
    assert_eq!(leg_w2["data"]["workspace"]["number"], 2, "{leg_w2}");
    assert_eq!(leg_w2["data"]["workspace"]["focused"], false, "{leg_w2}");
    assert_eq!(opt_w2["data"]["workspace"]["number"], 3, "{opt_w2}");
    assert_eq!(opt_w2["data"]["workspace"]["focused"], false, "{opt_w2}");

    // Closing the public-focused workspace (unfocused on Desk) via last tab close.
    let t1 = device_call(&mut owner, "tab.list", json!({"workspace_id":w1}))["result"]["tabs"][0]
        ["tab_id"]
        .clone();
    assert_ok(f.local("tab.close", json!({"tab_id":t1})));
    let leg_w1 = next_ws_event(&mut legacy, "workspace_closed", &w1);
    let opt_w1 = next_ws_event(&mut opted, "workspace_closed", &w1);
    assert_eq!(leg_w1["data"]["workspace"]["number"], 1, "{leg_w1}");
    assert_eq!(leg_w1["data"]["workspace"]["focused"], true, "{leg_w1}");
    assert_eq!(opt_w1["data"]["workspace"]["number"], 2, "{opt_w1}");
    assert_eq!(opt_w1["data"]["workspace"]["focused"], false, "{opt_w1}");

    // 2. Last process exits naturally before w_priv, then Desk closes ordinary workspace after w_priv.
    let w3 = device_call(
        &mut owner,
        "workspace.create",
        json!({"cwd":home,"focus":true}),
    )["result"]["workspace"]["workspace_id"]
        .clone();
    let w4 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "workspace.move",
        json!({"workspace_id":w_priv,"insert_index":1}),
    ));
    // Desk: [w3 (#1), w_priv (#2), w4 (#3)]
    let p3 = device_call(&mut owner, "pane.list", json!({"workspace_id":w3}))["result"]["panes"][0]
        ["pane_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "pane.send_input",
        json!({"pane_id":p3,"text":"exit","keys":["Enter"]}),
    ));
    assert!(support::wait_until(
        Duration::from_secs(5),
        Duration::from_millis(20),
        || f.local("workspace.list", json!({}))["result"]["workspaces"]
            .as_array()
            .is_some_and(|list| list.len() == 1)
    ));
    // Desk: [w_priv (#1), w4 (#2)]; public: [w4 (#1)]
    assert_ok(device_call(
        &mut owner,
        "workspace.close",
        json!({"workspace_id":w4}),
    ));
    let leg_w4 = next_ws_event(&mut legacy, "workspace_closed", &w4);
    let opt_w4 = next_ws_event(&mut opted, "workspace_closed", &w4);
    assert_eq!(leg_w4["data"]["workspace"]["number"], 1, "{leg_w4}");
    assert_eq!(opt_w4["data"]["workspace"]["number"], 2, "{opt_w4}");

    // 3. Last pane moves out of w5 before w_priv, then Desk closes w6 via last pane.close.
    let w5 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    let w6 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "workspace.move",
        json!({"workspace_id":w_priv,"insert_index":1}),
    ));
    // Desk: [w5 (#1), w_priv (#2), w6 (#3)]
    let p5 = device_call(&mut owner, "pane.list", json!({"workspace_id":w5}))["result"]["panes"][0]
        ["pane_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "pane.move",
        json!({"pane_id":p5,"destination":{"type":"new_tab","workspace_id":w6}}),
    ));
    let _ = next_ws_event(&mut legacy, "workspace_closed", &w5);
    let _ = next_ws_event(&mut opted, "workspace_closed", &w5);
    // Desk: [w_priv (#1), w6 (#2)]; public: [w6 (#1)]
    assert_ok(device_call(
        &mut owner,
        "workspace.close",
        json!({"workspace_id":w6}),
    ));
    let leg_w6 = next_ws_event(&mut legacy, "workspace_closed", &w6);
    let opt_w6 = next_ws_event(&mut opted, "workspace_closed", &w6);
    assert_eq!(leg_w6["data"]["workspace"]["number"], 1, "{leg_w6}");
    assert_eq!(opt_w6["data"]["workspace"]["number"], 2, "{opt_w6}");

    // 4. Last pane closes via pane.close behind w_priv.
    let w7 = device_call(&mut owner, "workspace.create", json!({"cwd":home}))["result"]
        ["workspace"]["workspace_id"]
        .clone();
    let p7 = device_call(&mut owner, "pane.list", json!({"workspace_id":w7}))["result"]["panes"][0]
        ["pane_id"]
        .clone();
    assert_ok(f.local("pane.close", json!({"pane_id":p7})));
    let leg_w7 = next_ws_event(&mut legacy, "workspace_closed", &w7);
    let opt_w7 = next_ws_event(&mut opted, "workspace_closed", &w7);
    assert_eq!(leg_w7["data"]["workspace"]["number"], 1, "{leg_w7}");
    assert_eq!(opt_w7["data"]["workspace"]["number"], 2, "{opt_w7}");

    // 5. Worktree removal after w_priv emits public vs Desk numbers.
    let repo = home.join("repo");
    fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["commit", "--allow-empty", "-m", "init"],
    ] {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let parent_ws = device_call(
        &mut owner,
        "workspace.create",
        json!({"cwd":repo,"focus":true}),
    )["result"]["workspace"]["workspace_id"]
        .clone();
    let wt_path = home.join("repo-wt");
    let wt_ws = device_call(
        &mut owner,
        "worktree.create",
        json!({"workspace_id":parent_ws,"branch":"wt-branch","path":wt_path}),
    )["result"]["workspace"]["workspace_id"]
        .clone();
    assert_ok(device_call(
        &mut owner,
        "workspace.focus",
        json!({"workspace_id":w_priv}),
    ));
    // Desk: [w_priv (#1, focused), parent_ws (#2, public #1, focused), wt_ws (#3, public #2)]
    assert_ok(f.local(
        "worktree.remove",
        json!({"workspace_id":wt_ws,"force":true}),
    ));
    let leg_wt_closed = next_ws_event(&mut legacy, "workspace_closed", &wt_ws);
    let opt_wt_closed = next_ws_event(&mut opted, "workspace_closed", &wt_ws);
    assert_eq!(
        leg_wt_closed["data"]["workspace"]["number"], 2,
        "{leg_wt_closed}"
    );
    assert_eq!(
        opt_wt_closed["data"]["workspace"]["number"], 3,
        "{opt_wt_closed}"
    );
    let leg_wt_rem = next_ws_event(&mut legacy, "worktree_removed", &wt_ws);
    let opt_wt_rem = next_ws_event(&mut opted, "worktree_removed", &wt_ws);
    assert_eq!(leg_wt_rem["data"]["workspace"]["number"], 2, "{leg_wt_rem}");
    assert_eq!(opt_wt_rem["data"]["workspace"]["number"], 3, "{opt_wt_rem}");

    assert_ok(f.local("server.stop", json!({})));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn public_workspace_local_operations_keep_desk_on_private_pane() {
    let home = std::env::temp_dir().join(format!("focuskeep{}", std::process::id()));
    let mut f = Fixture::start(&home, unused_local_port());
    let mut owner = device(f.address, TOKEN, true);
    let mut opted = device(f.address, TOKEN, true);
    let sub = json!({"subscriptions":[
        {"type":"workspace.focused"},
        {"type":"tab.focused"},
        {"type":"pane.focused"},
        {"type":"workspace.renamed"}
    ]});
    assert_ok(device_call(&mut opted, "events.subscribe", sub));

    let w1 = device_call(
        &mut owner,
        "workspace.create",
        json!({"cwd":home,"focus":true}),
    )["result"]["workspace"]["workspace_id"]
        .clone();
    let p1 = device_call(&mut owner, "pane.list", json!({"workspace_id":w1}))["result"]["panes"][0]
        ["pane_id"]
        .clone();
    let priv_spawn = device_call(
        &mut owner,
        "pane.spawn_private",
        json!({"key":"fixture","cwd":home,"focus":true}),
    )["result"]
        .clone();
    let p_priv = priv_spawn["pane_id"].clone();

    // Drain initial focus events up to a rename barrier.
    assert_ok(device_call(
        &mut owner,
        "workspace.rename",
        json!({"workspace_id":w1,"label":"ready"}),
    ));
    let drain_until_rename = |ws: &mut WebSocket<TcpStream>| {
        let mut events = Vec::new();
        loop {
            if let Message::Text(text) = ws.read().unwrap() {
                let v: Value = serde_json::from_str(&text).unwrap();
                if v["event"] == "workspace_renamed" {
                    break events;
                }
                events.push(v);
            }
        }
    };
    let _ = drain_until_rename(&mut opted);

    // 1. Single-pane zoom from public caller reports unchanged and keeps Desk on p_priv.
    let zoom_single = f.local("pane.zoom", json!({"mode":"on"}));
    assert_eq!(
        zoom_single["result"]["zoom"]["changed"], false,
        "{zoom_single}"
    );
    assert_eq!(
        zoom_single["result"]["zoom"]["focus_changed"], false,
        "{zoom_single}"
    );
    assert_eq!(
        zoom_single["result"]["zoom"]["reason"], "single_pane",
        "{zoom_single}"
    );
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_priv
    );

    // Split w1 with focus=false so w1 has [p1, p2] while Desk stays on p_priv.
    let p2 = f.local(
        "pane.split",
        json!({"target_pane_id":p1,"direction":"right","focus":false}),
    )["result"]["pane"]["pane_id"]
        .clone();
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_priv
    );

    // 2. pane.zoom on p1 keeps Desk on p_priv and reports focus_changed=false.
    let zoom_on = f.local("pane.zoom", json!({"pane_id":p1,"mode":"on"}));
    assert_eq!(zoom_on["result"]["zoom"]["zoom_changed"], true, "{zoom_on}");
    assert_eq!(
        zoom_on["result"]["zoom"]["focus_changed"], false,
        "{zoom_on}"
    );
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_priv
    );
    assert_ok(f.local("pane.zoom", json!({"pane_id":p1,"mode":"off"})));

    // 3. pane.focus_direction inside w1 moves to p2 there, keeps Desk on p_priv.
    let dir = f.local("pane.focus_direction", json!({"direction":"right"}));
    assert_eq!(dir["result"]["focus"]["changed"], true, "{dir}");
    assert_eq!(dir["result"]["focus"]["focused_pane_id"], p2, "{dir}");
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_priv
    );

    // 4. pane.swap inside w1 keeps Desk on p_priv.
    let swap = f.local(
        "pane.swap",
        json!({"source_pane_id":p2,"target_pane_id":p1}),
    );
    assert_eq!(swap["result"]["swap"]["changed"], true, "{swap}");
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_priv
    );

    // 5. layout.apply replacing w1's active tab with focus=false keeps Desk on p_priv.
    let t1 = f.local("tab.list", json!({"workspace_id":w1}))["result"]["tabs"][0]["tab_id"].clone();
    let applied = f.local(
        "layout.apply",
        json!({"tab_id":t1,"root":{"type":"pane"},"focus":false}),
    );
    assert_ok(applied.clone());
    let p_new = applied["result"]["layout"]["root"]["pane_id"].clone();
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_priv
    );
    assert_eq!(
        f.local("pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_new
    );

    assert_ok(device_call(
        &mut owner,
        "workspace.rename",
        json!({"workspace_id":w1,"label":"before-explicit"}),
    ));
    let opt_events = drain_until_rename(&mut opted);
    assert!(
        opt_events.is_empty(),
        "opted-in caller should not see focus leave private pane: {opt_events:?}"
    );

    // 6. Explicit pane.focus still moves Desk off p_priv.
    assert_ok(f.local("pane.focus", json!({"pane_id":p_new})));
    assert_eq!(
        device_call(&mut owner, "pane.current", json!({}))["result"]["pane"]["pane_id"],
        p_new
    );

    assert_ok(f.local("server.stop", json!({})));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
}

#[path = "pane_refs.rs"]
mod pane_refs;
