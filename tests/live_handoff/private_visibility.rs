use super::*;
use private_pane::{device, device_call};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;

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

impl Fixture {
    fn start(home: &Path, port: u16) -> Self {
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
            "{}\n[private_panes]\nlauncher={launcher:?}\n",
            websocket_config(port, TOKEN)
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
            ],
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
