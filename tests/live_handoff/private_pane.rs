use super::*;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

pub(super) fn device(address: SocketAddr, token: &str, private: bool) -> WebSocket<TcpStream> {
    let mut request = websocket_request(address, token);
    if private {
        *request.uri_mut() = format!("ws://{address}/?private=1").parse().unwrap();
    }
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    tungstenite::client(request, stream).unwrap().0
}

pub(super) fn device_call(ws: &mut WebSocket<TcpStream>, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"id":"request","method":method,"params":params}).to_string(),
    ))
    .unwrap();
    loop {
        if let Message::Text(reply) = ws.read().unwrap() {
            let reply: Value = serde_json::from_str(reply.as_str()).unwrap();
            if reply["id"] == "request" {
                return reply;
            }
        }
    }
}

/// Reads as a device that sees private panes. The local socket does not.
pub(super) fn wait_for_text(address: SocketAddr, token: &str, pane: &str, needle: &str) {
    let mut ws = device(address, token, true);
    let mut last = Value::Null;
    let shown = support::wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        let params = json!({"pane_id":pane,"source":"visible"});
        last = device_call(&mut ws, "pane.read", params);
        last["result"]["read"]["text"]
            .as_str()
            .is_some_and(|text| text.contains(needle))
    });
    assert!(shown, "{needle:?} did not appear: {last}");
}

#[test]
fn direct_terminal_socket_treats_private_targets_as_missing() {
    const ATTACH: u32 = 5;
    const OBSERVE: u32 = 7;
    const CONTROL: u32 = 8;
    const TERMINAL_FRAME: u32 = 1;
    const MARKER: &str = "terminal-ready-marker";

    let base = unique_test_dir();
    fs::create_dir(&base).unwrap();
    let launcher = base.join("launcher");
    let command = ["/bin/sh", "-c", "echo terminal-ready-marker; exec /bin/cat"];
    let plan = json!({"argv":command,"env":{},"stays":[]});
    fs::write(
        &launcher,
        format!("#!/bin/sh\n[ \"$1\" = plan ] || exit 1\ncat >/dev/null\necho '{plan}'\n"),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = base.join("r");
    let socket = runtime.join("s");
    let client_socket = runtime.join("s-client.sock");
    let port = unused_local_port();
    let address = ([127, 0, 0, 1], port).into();
    let config = format!(
        "{}reach = \"alpha\"\n[private_panes]\nlauncher = {launcher:?}\n",
        websocket_config(port, TOKEN)
    );
    let home = base.to_str().unwrap();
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
    wait_for_websocket_listener(address, Duration::from_secs(5));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    let version = ok(address, "ping", json!({}))["protocol"].as_u64().unwrap() as u32;
    let ordinary = ok(address, "workspace.create", json!({"cwd":base}));
    let layout = ok(
        address,
        "layout.apply",
        json!({
            "tab_id": ordinary["tab"]["tab_id"],
            "root": {"type":"pane", "command": command, "cwd":base}
        }),
    );
    let ordinary_pane = layout["layout"]["root"]["pane_id"].as_str().unwrap();
    let ordinary_info = ok(address, "pane.get", json!({"pane_id":ordinary_pane}));
    let private = ok(
        address,
        "pane.spawn_private",
        json!({"key":"rig","cwd":base}),
    );
    let private_pane = private["pane_id"].as_str().unwrap();
    let private_info = ok(address, "pane.get", json!({"pane_id":private_pane}));

    assert_eq!(
        ordinary_info["pane"]["pane_ref"],
        format!("alpha/{ordinary_pane}")
    );
    assert!(private_info["pane"].get("pane_ref").is_none());

    let terminal_reply = |tag, target: &str| {
        let mut client = UnixStream::connect(&client_socket).unwrap();
        assert_eq!(
            support::client_handshake(&mut client, version, 80, 24).unwrap(),
            (version, None)
        );
        let codec = bincode::config::standard();
        let payload = if tag == OBSERVE {
            bincode::serde::encode_to_vec((tag, target), codec).unwrap()
        } else {
            bincode::serde::encode_to_vec((tag, target, false), codec).unwrap()
        };
        client
            .write_all(&(payload.len() as u32).to_le_bytes())
            .unwrap();
        client.write_all(&payload).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (kind, payload) = support::read_server_message(&mut client).unwrap();
            if kind == SERVER_MESSAGE_SERVER_SHUTDOWN
                || (kind == TERMINAL_FRAME
                    && payload
                        .windows(MARKER.len())
                        .any(|bytes| bytes == MARKER.as_bytes()))
            {
                return (kind, payload);
            }
            assert!(
                Instant::now() < deadline,
                "no direct terminal reply for {target}"
            );
        }
    };
    wait_for_text(address, TOKEN, ordinary_pane, MARKER);
    wait_for_text(address, TOKEN, private_pane, MARKER);
    let ordinary_terminal = ordinary_info["pane"]["terminal_id"].as_str().unwrap();
    let private_terminal = private_info["pane"]["terminal_id"].as_str().unwrap();
    let reference = format!("alpha/{ordinary_pane}");
    let public_targets = [
        (OBSERVE, &*reference),
        (CONTROL, &*reference),
        (ATTACH, ordinary_terminal),
        (OBSERVE, ordinary_pane),
        (CONTROL, ordinary_pane),
    ];
    for (tag, target) in public_targets {
        assert_eq!(
            terminal_reply(tag, target).0,
            TERMINAL_FRAME,
            "public target for {tag}"
        );
    }

    for tag in [CONTROL, OBSERVE] {
        let (kind, data) = terminal_reply(tag, &format!("beta/{ordinary_pane}"));
        assert_eq!(kind, SERVER_MESSAGE_SERVER_SHUTDOWN);
        assert!(String::from_utf8_lossy(&data).contains("pane_on_other_server"));
    }
    let private_targets = [
        (ATTACH, private_terminal),
        (OBSERVE, private_terminal),
        (CONTROL, private_terminal),
        (ATTACH, private_pane),
        (OBSERVE, private_pane),
        (CONTROL, private_pane),
    ];
    let refused = private_targets.map(|(tag, target)| terminal_reply(tag, target));
    ok(address, "pane.close", json!({"pane_id":private_pane}));
    for ((tag, target), response) in private_targets.into_iter().zip(refused) {
        assert_eq!(
            response.0, SERVER_MESSAGE_SERVER_SHUTDOWN,
            "private target accepted for {tag}"
        );
        assert_eq!(
            response,
            terminal_reply(tag, target),
            "missing target for {tag}"
        );
    }
    assert_ok(request(
        &socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
    drop(server);
    cleanup_test_base(&base);
}

#[test]
fn private_launcher_access_belongs_to_the_connection() {
    let home = std::env::temp_dir().join(format!("device-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let launcher = home.join("launcher");
    fs::write(
        &launcher,
        r#"#!/bin/sh
echo "$1" >> "$HOME/launcher-calls"
case "$1" in
    rigs) echo '{"version":1,"rigs":[]}' ;;
    plan) cat >/dev/null; echo '{"reason":"no_pass"}'; exit 3 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let port = unused_local_port();
    let runtime = home.join("r");
    let socket = runtime.join("s");
    let config = format!(
        "{}\n[private_panes]\nlauncher={launcher:?}\n",
        websocket_config(port, "test-device")
    );
    let h = home.to_str().unwrap();
    let mut server = spawn_server_with_config_and_env(
        &home,
        &runtime,
        &socket,
        &config,
        &[
            ("HOME", h),
            ("TMPDIR", h),
            ("PATH", "/usr/bin:/bin"),
            ("XDG_STATE_HOME", h),
            ("XDG_DATA_HOME", h),
            ("XDG_CACHE_HOME", h),
        ],
    );
    wait_for_api(&socket, Duration::from_secs(10));
    let address = ([127, 0, 0, 1], port).into();
    wait_for_websocket_listener(address, Duration::from_secs(5));
    let mut old = device(address, "test-device", false);
    let mut opted_in = device(address, "test-device", true);
    let inventory = "server.private_rigs";
    let spawn = "pane.spawn_private";
    let params = json!({"key":"test","cwd":home});
    for subscribed in [false, true] {
        if subscribed {
            for ws in [&mut old, &mut opted_in] {
                assert_ok(device_call(
                    ws,
                    "events.subscribe",
                    json!({"subscriptions":[]}),
                ));
            }
        }
        for (method, body) in [
            (inventory, json!({"private":true})),
            (spawn, params.clone()),
        ] {
            assert_eq!(
                device_call(&mut old, method, body.clone())["error"]["code"],
                "private_unavailable"
            );
            assert_eq!(
                request(
                    &socket,
                    json!({"id":"request","method":method,"params":body})
                )["error"]["code"],
                "private_unavailable"
            );
        }
        assert_eq!(
            device_call(&mut opted_in, inventory, json!({}))["result"]["rigs"],
            json!([])
        );
        assert_eq!(
            device_call(&mut opted_in, spawn, params.clone())["error"]["code"],
            "private_rig_not_ready"
        );
    }
    assert_eq!(
        fs::read_to_string(home.join("launcher-calls")).unwrap(),
        "rigs\nplan\nrigs\nplan\n"
    );
    for mut ws in [old, opted_in] {
        assert_eq!(
            device_call(&mut ws, "ping", json!({}))["result"]["capabilities"]["private_panes"],
            true
        );
        ws.close(None).unwrap();
    }
    assert_ok(request(
        &socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
    server.child.wait().unwrap();
    drop(server);
    fs::remove_dir_all(home).unwrap();
}

const TOKEN: &str = "local-test-token";

fn call(address: SocketAddr, method: &str, params: Value) -> Value {
    let mut ws = device(address, TOKEN, true);
    let response = device_call(&mut ws, method, params);
    let _ = ws.close(None);
    response
}

fn ok(address: SocketAddr, method: &str, params: Value) -> Value {
    let response = call(address, method, params);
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
    let address = ([127, 0, 0, 1], port).into();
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
    wait_for_websocket_listener(address, Duration::from_secs(5));
    let response = call(
        address,
        "pane.spawn_private",
        json!({"key":"test","cwd":home}),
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
    let inventory = call(address, "server.private_rigs", json!({}));
    let ping = request(
        &socket,
        serde_json::json!({"id":"ping","method":"ping","params":{}}),
    );
    wait_for_websocket_listener(address, Duration::from_secs(5));
    let mut ws = device(address, TOKEN, true);
    assert_eq!(
        device_call(&mut ws, "server.private_rigs", json!({}))["result"],
        inventory["result"]
    );
    let rig = json!({"key":"test","agent":"fixture","model":null,"permissions":["plan"],"efforts":["low","high"],"ready":false,"reason":"no_pass","stays":[{"who":"provider","keeps":"counts","level":"warn"}]});
    // A launcher that does not name efforts offers none.
    let plain = json!({"key":"plain","agent":"fixture","model":"plain","permissions":[],"ready":true,"reason":null,"stays":[]});
    let current = json!({"version":1,"rigs":[rig, plain],"extension":true});
    let mut plain = plain;
    plain["efforts"] = json!([]);
    fs::write(
        &launcher,
        format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", current),
    )
    .unwrap();
    assert_eq!(
        ok(address, "server.private_rigs", json!({}))["rigs"],
        json!([rig, plain])
    );
    let plan = json!({"argv":["/bin/cat"],"env":{},"stays":[]});
    fs::write(
        &launcher,
        format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n", plan),
    )
    .unwrap();
    let spawned = device_call(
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
    let current = request(
        &socket,
        json!({"id":"current","method":"pane.current","params":{}}),
    );
    assert_eq!(current["error"]["code"], "pane_not_found");
    assert_eq!(
        ok(address, "pane.get", json!({"pane_id":id}))["pane"]["private_instance"],
        instance
    );
    assert_eq!(
        ok(address, "session.snapshot", json!({}))["snapshot"]["focused_pane_id"],
        id
    );
    ok(address, "pane.close", json!({"pane_id":id}));
    ws.close(None).unwrap();
    check_rejected_launches(address, &launcher, &base);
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

fn check_rejected_launches(address: SocketAddr, launcher: &Path, base: &Path) {
    let before = ok(address, "session.snapshot", json!({}))["snapshot"].clone();
    let mut events = device(address, TOKEN, true);
    assert!(device_call(&mut events, "events.subscribe", json!({"live_only":true,"subscriptions":[{"type":"workspace.created"},{"type":"tab.created"},{"type":"pane.created"}]})).get("result").is_some());
    let mut next_event = || loop {
        if let Message::Text(text) = events.read().unwrap() {
            break serde_json::from_str::<Value>(&text).unwrap();
        }
    };
    let place = base.join("rejected-place-mark");
    fs::create_dir(&place).unwrap();
    let request = json!({"cwd":place,"permissions":"plan","effort":"high","key":"test"});
    let malformed = call(
        address,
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
    let refusal = call(address, "pane.spawn_private", request.clone());
    assert_eq!(refusal["error"]["code"], "private_rig_not_ready");
    assert_eq!(refusal["error"]["message"], "stale_verdict");
    let input = serde_json::from_slice::<Value>(&fs::read(stdin).unwrap()).unwrap();
    assert_eq!(input["permissions"], "plan");
    assert_eq!(input["effort"], "high");
    assert_eq!(
        call(address, "server.private_rigs", json!({}))["error"]["code"],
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
        let failure = call(address, "pane.spawn_private", request.clone());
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
        call(address, "pane.spawn_private", request)["error"]["code"],
        "cwd_not_found"
    );
    let after = ok(address, "session.snapshot", json!({}))["snapshot"].clone();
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
        address,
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
    ok(address, "pane.close", json!({"pane_id":spawned["pane_id"]}));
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

fn media_ticket(address: SocketAddr, pane: &Value, directory: &Path, name: &str) -> (Value, Value) {
    let mut track = fs::File::create(directory.join(name)).unwrap();
    track
        .write_all(include_bytes!("../ws_api/named_files/fixtures/id3.mp3"))
        .unwrap();
    track.set_len(64 * 1024 * 1024).unwrap();
    drop(track);
    ok(
        address,
        "pane.send_input",
        json!({"pane_id":pane,"text":format!("printf '%s\\n' ./{name}"),"keys":["Enter"]}),
    );
    let until = Instant::now() + Duration::from_secs(5);
    let file = loop {
        ok(
            address,
            "pane.read",
            json!({"pane_id":pane,"source":"recent","named_files":true}),
        );
        let files = ok(address, "pane.files", json!({"pane_id":pane}));
        if let Some(file) = files["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
        {
            break file["id"].clone();
        }
        assert!(Instant::now() < until, "{files}");
        thread::sleep(Duration::from_millis(25));
    };
    let version = ok(
        address,
        "pane.file.stat",
        json!({"pane_id":pane,"file_id":file}),
    )["version"]
        .clone();
    let params = json!({"pane_id":pane,"file_id":file,"version":version});
    (ok(address, "pane.file.ticket", params.clone()), params)
}

fn fetch_ticket(address: SocketAddr, ticket: &Value, verb: &str) -> (String, BufReader<TcpStream>) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{verb} {} HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ticket["path"].as_str().unwrap()
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut headers).unwrap() > 0);
    }
    (headers, reader)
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
    let port = unused_local_port();
    let address = ([127, 0, 0, 1], port).into();
    let ws_config = websocket_config(port, TOKEN);
    let config = format!("{ws_config}\n[private_panes]\nlauncher={launcher:?}\n");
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
        address,
        "pane.spawn_private",
        json!({"key":"test","cwd":base}),
    )["pane_id"]
        .clone();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let read = ok(
            address,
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
        address,
        "attachment.create",
        json!({"for_pane":pane,"name":"file","bytes_b64":"eA=="}),
    );
    let file = PathBuf::from(upload["path"].as_str().unwrap());
    let partial = ok(
        address,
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
    assert!(ok(address, "pane.list", json!({}))["panes"]
        .as_array()
        .unwrap()
        .is_empty());
    ok(address, "workspace.create", json!({"cwd":base}));
    assert_eq!(
        call(
            address,
            "attachment.create",
            json!({"for_pane":pane,"name":"old-target","bytes_b64":"eA=="})
        )["error"]["code"],
        "pane_not_found"
    );
    assert_eq!(
        call(
            address,
            "attachment.commit",
            json!({"upload_id":partial["upload_id"],"size":0})
        )["error"]["code"],
        "attachment_unknown_upload"
    );
    assert_ok(request(
        &socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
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
    assert_ok(request(
        &socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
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
    let port = unused_local_port();
    let address = ([127, 0, 0, 1], port).into();
    let ws_config = websocket_config(port, TOKEN);
    let config=format!("{ws_config}\n[private_panes]\nlauncher={launcher:?}\n[experimental]\npane_history=true\n[named_files]\nextra_roots=[{base:?}]\n");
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
        address,
        "workspace.create",
        json!({"cwd":base,"focus":true}),
    );
    let pane = if private {
        ok(
            address,
            "pane.spawn_private",
            json!({"key":"test","cwd":work}),
        )["pane_id"]
            .clone()
    } else {
        ok(address,"layout.apply",json!({"workspace_id":ordinary["workspace"]["workspace_id"],"root":{"type":"pane","cwd":work,"command":argv}}))["layout"]["focused_pane_id"].clone()
    };
    let target = pane.as_str().unwrap();
    reporter.wait_until_started(Duration::from_secs(10));
    let until = Instant::now() + Duration::from_secs(10);
    while ok(address, "pane.get", json!({"pane_id":pane}))["pane"]["agent"] != "claude" {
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
            address,
            "pane.read",
            json!({"pane_id":pane,"source":"recent","format":"text","named_files":true}),
        );
        let files = ok(address, "pane.files", json!({"pane_id":pane}));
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
        address,
        "pane.file.open",
        json!({"pane_id":pane,"file_id":file_id}),
    );
    assert_eq!(
        ok(address, "pane.get", json!({"pane_id":pane}))["pane"]["agent_session"]["value"],
        "session-mark-491"
    );
    ok(
        address,
        "pane.rename",
        json!({"pane_id":pane,"label":"label-mark-403"}),
    );
    ok(
        address,
        "pane.set_pinned",
        json!({"pane_id":pane,"pinned":true}),
    );
    ok(
        address,
        "pane.set_flag",
        json!({"pane_id":pane,"note":"note-mark-973"}),
    );
    let file = ok(
        address,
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
    ok(address, "pane.close", json!({"pane_id":pane}));
    assert_ok(request(
        &socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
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
    let port = unused_local_port();
    let address = ([127, 0, 0, 1], port).into();
    let ws_config = websocket_config(port, TOKEN);
    let home = base.to_str().unwrap();
    let mut server = spawn_server_with_config_and_env(
        &base,
        &runtime,
        &socket,
        &format!("{ws_config}\n[private_panes]\nlauncher = {launcher:?}\n"),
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
        address,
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
        json!({"key":"rig","permissions":null,"effort":null,"cwd":cwd.canonicalize().unwrap()})
    );
    let pane = &spawned["pane_id"];
    let info = ok(address, "pane.get", json!({"pane_id":pane}));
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
            ok(address, method, json!({(key):spawned[key]}))[kind]["private"],
            true
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let folder = loop {
        let read = ok(
            address,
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
        address,
        "attachment.create",
        json!({"for_pane":pane,"name":"attached","bytes_b64":"d29ya3M="}),
    );
    let file = PathBuf::from(upload["path"].as_str().unwrap());
    let begin = ok(
        address,
        "attachment.begin",
        json!({"for_pane":pane,"name":"partial","size":6}),
    );
    let handle = &begin["upload_id"];
    assert_ok(request(
        &socket,
        json!({"id":"append","method":"attachment.append","params":{"upload_id":handle,"offset":0,"bytes_b64":"YWJj"}}),
    ));
    assert_eq!(fs::read(&file).unwrap(), b"works");
    let ordinary = ok(address, "workspace.create", json!({"cwd":base}));
    assert!(ordinary["root_pane"].get("private_instance").is_none());
    let other = &ordinary["root_pane"]["pane_id"];
    let (ordinary_ticket, _) = media_ticket(address, other, &base, "ordinary-sample.mp3");
    let (private_ticket, params) = media_ticket(address, pane, &cwd, "private-sample.mp3");
    let mut legacy = device(address, TOKEN, false);
    let mut absent = params.clone();
    absent["pane_id"] = json!("absent");
    let missing = device_call(&mut legacy, "pane.file.ticket", absent);
    assert!(missing.get("error").is_some());
    assert_eq!(
        device_call(&mut legacy, "pane.file.ticket", params.clone()),
        missing
    );
    let renew =
        json!({"pane_id":pane,"file_id":params["file_id"],"ticket":private_ticket["ticket"]});
    let mut absent_renew = renew.clone();
    absent_renew["pane_id"] = json!("absent");
    let missing = device_call(&mut legacy, "pane.file.ticket", absent_renew);
    assert!(missing.get("error").is_some());
    assert_eq!(device_call(&mut legacy, "pane.file.ticket", renew), missing);
    legacy.close(None).unwrap();
    for ticket in [&ordinary_ticket, &private_ticket] {
        let (headers, _) = fetch_ticket(address, ticket, "HEAD");
        assert!(headers.starts_with("HTTP/1.1 200"));
        assert!(headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("Cache-Control: no-store")));
    }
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
    ok(address, "plugin.link", json!({"path":plugin}));
    ok(address, "pane.focus", json!({"pane_id":pane}));
    for placement in ["tab", "split", "zoomed", "overlay", "popup"] {
        assert_eq!(
            call(
                address,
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
            call(address, method, params)["error"]["code"],
            "private_pane",
            "{method}"
        );
    }
    ok(
        address,
        "pane.set_flag",
        json!({"pane_id":pane,"note":"handoff-note-82"}),
    );
    ok(
        address,
        "pane.rename",
        json!({"pane_id":pane,"label":"handoff-label-23"}),
    );
    let sibling = ok(
        address,
        "pane.spawn_private",
        json!({"key":"rig","cwd":cwd}),
    );
    let sibling_instance = sibling["private_instance"].as_str().unwrap();
    assert_ne!(sibling_instance, instance);
    let sibling = &sibling["pane_id"];
    let sibling_file = ok(
        address,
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
    assert!(request(
        &socket,
        json!({"id":"handoff","method":"server.live_handoff","params":{"import_exe":importer}})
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
    assert_ok(request(
        &socket,
        json!({"id":"handoff","method":"server.live_handoff","params":{"import_exe":importer}}),
    ));
    server.child.wait().unwrap();
    wait_for_api(&socket, Duration::from_secs(10));
    for ticket in [&ordinary_ticket, &private_ticket] {
        assert!(fetch_ticket(address, ticket, "HEAD")
            .0
            .starts_with("HTTP/1.1 404"));
    }
    let restored = ok(address, "pane.get", json!({"pane_id":pane}));
    assert_eq!(restored["pane"]["private_rig"], info["pane"]["private_rig"]);
    assert_eq!(restored["pane"]["private_instance"], instance);
    ok(
        address,
        "pane.send_keys",
        json!({"pane_id":pane,"keys":["Enter"]}),
    );
    wait_for_text(address, TOKEN, pane.as_str().unwrap(), "restored-ready");
    let snapshot = ok(address, "session.snapshot", json!({}));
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
        address,
        "attachment.append",
        json!({"upload_id":handle,"offset":3,"bytes_b64":"ZGVm"}),
    );
    let committed = request(
        &socket,
        json!({"id":"commit","method":"attachment.commit","params":{"upload_id":handle,"size":6}}),
    )["result"]
        .clone();
    let committed = PathBuf::from(committed["path"].as_str().unwrap());
    fs::remove_file(&launcher).unwrap();
    assert!(ok(address, "ping", json!({}))["capabilities"]
        .get("private_panes")
        .is_none());
    assert_eq!(
        ok(address, "pane.get", json!({"pane_id":pane}))["pane"]["private"],
        true
    );
    assert_eq!(fs::read(&committed).unwrap(), b"abcdef");
    let begin = ok(
        address,
        "attachment.begin",
        json!({"for_pane":pane,"name":"unfinished","size":6}),
    );
    let handle = &begin["upload_id"];
    let (new_ticket, _) = media_ticket(address, pane, &cwd, "private-sample.mp3");
    let (control_ticket, _) = media_ticket(address, other, &base, "ordinary-sample.mp3");
    let (headers, mut stream) = fetch_ticket(address, &new_ticket, "GET");
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers
        .lines()
        .any(|line| line.eq_ignore_ascii_case("Cache-Control: no-store")));
    let mut first = [0u8; 16];
    stream.read_exact(&mut first).unwrap();
    let mut stalled = Vec::new();
    while fetch_ticket(address, &control_ticket, "HEAD")
        .0
        .starts_with("HTTP/1.1 200")
    {
        let (headers, blocked) = fetch_ticket(address, &new_ticket, "GET");
        assert!(headers.starts_with("HTTP/1.1 200"));
        stalled.push(blocked);
        assert!(stalled.len() < 32, "test did not fill the HTTP read slots");
    }
    assert!(fetch_ticket(address, &control_ticket, "HEAD")
        .0
        .starts_with("HTTP/1.1 503"));
    // Let the receivers' windows fill while the readers still own every slot.
    thread::sleep(Duration::from_millis(500));
    assert!(fetch_ticket(address, &control_ticket, "HEAD")
        .0
        .starts_with("HTTP/1.1 503"));
    ok(address, "pane.close", json!({"pane_id":pane}));
    let until = Instant::now() + Duration::from_secs(2);
    let mut controls = Vec::new();
    while controls.len() < stalled.len() + 1 {
        let (headers, control) = fetch_ticket(address, &control_ticket, "GET");
        if headers.starts_with("HTTP/1.1 200") {
            controls.push(control);
            continue;
        }
        assert!(headers.starts_with("HTTP/1.1 503"));
        assert!(
            Instant::now() < until,
            "closing the pane did not release the stalled HTTP reads"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(controls);
    assert!(fetch_ticket(address, &new_ticket, "HEAD")
        .0
        .starts_with("HTTP/1.1 404"));
    let mut received = first.len();
    let mut bytes = [0; 8192];
    loop {
        match stream.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => received += n,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
            Err(e) => panic!("draining the closed private response: {e}"),
        }
    }
    assert!(received < 64 * 1024 * 1024);
    assert!(!file.exists());
    assert!(!committed.exists());
    assert_eq!(fs::read(&sibling_file).unwrap(), b"x");
    ok(
        address,
        "pane.send_keys",
        json!({"pane_id":sibling,"keys":["ctrl+d"]}),
    );
    let until = Instant::now() + Duration::from_secs(5);
    while call(address, "pane.get", json!({"pane_id":sibling}))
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
            address,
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
            "private-sample.mp3",
            private_ticket["ticket"].as_str().unwrap(),
            new_ticket["ticket"].as_str().unwrap(),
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
            call(address, method, params)["error"]["code"],
            "attachment_unknown_upload"
        );
    }
    assert!(!folder.exists());
    assert_ok(request(
        &socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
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
