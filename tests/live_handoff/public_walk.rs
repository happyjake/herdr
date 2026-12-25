use super::*;

const COMMAND_CONFIG: &str = r#"
[terminal]
default_shell = "/bin/sh"
shell_mode = "non_login"

[[keys.command]]
key = "prefix+y"
command = 'printf "%s\n" "$HERDR_ACTIVE_PANE_ID" "$HERDR_ACTIVE_PANE_CWD" > command-pending && mv command-pending command-result'
"#;
const PLUGIN: &str = "fixture.pane";
const OUTPUT: &str = "walk-ready";

#[derive(Clone, Copy, Debug)]
enum Caller {
    Local,
    Device,
}

struct TestHome(PathBuf);

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn start_command_id(runtime: &Path) -> Value {
    let mut stream = UnixStream::connect(runtime.join("s-client.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let (generation, error) = client_shell_handshake(&mut stream, 1, 80, 24).unwrap();
    assert_eq!((generation, error), (1, None));
    loop {
        let (variant, payload) = support::read_server_message(&mut stream).unwrap();
        if variant == SERVER_MESSAGE_ENDPOINT_CONTROL {
            let ((kind, data), _) = bincode::decode_from_slice::<(String, String), _>(
                &payload,
                bincode::config::standard(),
            )
            .unwrap();
            if kind == "shell.snapshot.v1" {
                let snapshot: Value = serde_json::from_str(&data).unwrap();
                let command = snapshot["commands"][0]["command_id"].clone();
                assert!(command.is_string(), "{snapshot}");
                return command;
            }
        }
    }
}

enum Events {
    Local(BufReader<UnixStream>),
    Device(Box<WebSocket<TcpStream>>),
}

impl Events {
    fn subscribe(f: &Fixture, caller: Caller, params: Value) -> (Self, Value) {
        match caller {
            Caller::Local => {
                let mut stream = UnixStream::connect(&f.socket).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(12)))
                    .unwrap();
                writeln!(
                    stream,
                    "{}",
                    json!({"id":"request","method":"events.subscribe","params":params})
                )
                .unwrap();
                let mut events = Self::Local(BufReader::new(stream));
                let reply = events.next();
                (events, reply)
            }
            Caller::Device => {
                let mut ws = device(f.address, TOKEN, false);
                ws.get_mut()
                    .set_read_timeout(Some(Duration::from_secs(12)))
                    .unwrap();
                let reply = device_call(&mut ws, "events.subscribe", params);
                (Self::Device(Box::new(ws)), reply)
            }
        }
    }

    fn next(&mut self) -> Value {
        let text = match self {
            Self::Local(stream) => {
                let mut text = String::new();
                stream.read_line(&mut text).unwrap();
                text
            }
            Self::Device(ws) => loop {
                if let Message::Text(text) = ws.read().unwrap() {
                    break text.to_string();
                }
            },
        };
        serde_json::from_str(&text).unwrap()
    }
}

fn subscription_params(schema: &Value, pane: &Value) -> Value {
    let mut subscriptions: Vec<_> = schema["$defs"]["Subscription"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|kind| kind["required"].as_array().unwrap().len() == 1)
        .map(|kind| json!({"type":kind["properties"]["type"]["const"]}))
        .filter(|kind| kind["type"] != "workspace.renamed")
        .collect();
    assert!(subscriptions.len() > 20, "{subscriptions:?}");
    subscriptions.extend([
        json!({"type":"pane.agent_status_changed","pane_id":pane}),
        // This cursor is polled last. Two successive markers allow a complete
        // polling pass after every operation, even if one cursor is mid-poll.
        json!({"type":"workspace.renamed"}),
    ]);
    json!({"subscriptions":subscriptions,"live_only":true})
}

fn target_field(key: &str) -> bool {
    matches!(
        key,
        "pane_id"
            | "workspace_id"
            | "tab_id"
            | "for_pane"
            | "caller_pane_id"
            | "source_workspace_id"
            | "focused_pane_id"
            | "target_pane_id"
            | "source_pane_id"
            | "before_workspace_id"
            | "workspace_ids"
            | "target"
    )
}

fn omit_targets(params: &mut Value) {
    if let Some(fields) = params.as_object_mut() {
        fields.retain(|key, _| !target_field(key));
        for value in fields.values_mut() {
            omit_targets(value);
        }
    }
}

fn params_for(method: &str, spec: &Value, defs: &Value, pane: &Value, command: &Value) -> Value {
    let mut params = sample(spec, defs, "", pane);
    let pid = &pane["pane_id"];
    let wid = &pane["workspace_id"];
    let tid = &pane["tab_id"];
    match method {
        "command.invoke" => {
            json!({"command_id":command,"pane_id":pid,"workspace_id":wid,"tab_id":tid})
        }
        "workspace.create" => json!({"source_workspace_id":wid,"focus":false,"label":"created"}),
        "workspace.move_block" => json!({"workspace_ids":[wid]}),
        "workspace.report_metadata" => {
            json!({"workspace_id":wid,"source":"walk","tokens":{"walk":"value"}})
        }
        "tab.create" => json!({"workspace_id":wid,"label":"created-tab","focus":false}),
        "layout.export" => json!({"tab_id":tid}),
        "layout.set_split_ratio" => json!({"tab_id":tid,"path":[],"ratio":0.55}),
        "layout.apply" => json!({"workspace_id":wid,"root":{"type":"pane"},"focus":false}),
        "pane.split" => json!({"target_pane_id":pid,"direction":"right","focus":false}),
        "pane.zoom" => json!({"pane_id":pid,"mode":"toggle"}),
        "pane.swap" | "pane.neighbor" | "pane.focus_direction" => {
            json!({"direction":"right","pane_id":pid})
        }
        "pane.resize" => json!({"direction":"right","pane_id":pid,"amount":1}),
        "pane.move" => {
            json!({"pane_id":pid,"destination":{"type":"new_tab","workspace_id":wid},"focus":false})
        }
        "pane.current" => json!({"caller_pane_id":pid}),
        "pane.rename" => json!({"pane_id":pid,"label":"renamed"}),
        "pane.set_pinned" => json!({"pane_id":pid,"pinned":true}),
        "pane.set_flag" => json!({"pane_id":pid,"note":"walk"}),
        "pane.report_agent" => {
            json!({"pane_id":pid,"source":"fixture","agent":"fixture","state":"working"})
        }
        "pane.report_agent_session" => {
            json!({"pane_id":pid,"source":"fixture","agent":"fixture","agent_session_id":"walk-session"})
        }
        "pane.report_metadata" => {
            json!({"pane_id":pid,"source":"fixture","tokens":{"walk":"value"}})
        }
        "pane.release_agent" | "pane.clear_agent_authority" => {
            json!({"pane_id":pid,"source":"fixture","agent":"fixture"})
        }
        "agent.wait" => json!({"target":pid,"until":["working"],"timeout_ms":300}),
        "agent.send_keys" | "pane.send_keys" => {
            params["keys"] = json!(["Enter"]);
            params
        }
        "pane.send_text" => json!({"pane_id":pid,"text":":"}),
        "pane.send_input" => json!({"pane_id":pid,"text":":","keys":["Enter"]}),
        "pane.wait_for_output" => {
            json!({"pane_id":pid,"source":"recent","match":{"type":"substring","value":OUTPUT},"timeout_ms":500})
        }
        "pane.read" | "agent.read" => {
            params["source"] = json!("recent");
            params
        }
        "plugin.pane.open" => {
            json!({"plugin_id":PLUGIN,"entrypoint":"walk","workspace_id":wid,"placement":"tab","focus":false})
        }
        "plugin.link"
        | "plugin.unlink"
        | "plugin.list"
        | "plugin.enable"
        | "plugin.disable"
        | "plugin.action.list"
        | "plugin.action.invoke"
        | "plugin.log.list" => {
            params["plugin_id"] = json!(PLUGIN);
            params
        }
        "plugin.pane.close" | "plugin.pane.focus" => json!({"pane_id":pid}),
        "attachment.begin" | "attachment.create" => {
            json!({"for_pane":pid,"name":"fixture","size":0,"bytes_b64":""})
        }
        "credential.mint" => json!({"label":"x".repeat(1024)}),
        "integration.install" | "integration.uninstall" => json!({"target":"unknown-integration"}),
        "server.live_handoff" => json!({"expected_protocol":0}),
        "server.lookup_place" => json!({"query":"walk-place"}),
        _ => params,
    }
}

// Methods without a safe success fixture on this transport. Keep this list
// explicit so a new method cannot pass the walk by returning two errors.
fn without_success_fixture(method: &str) -> Option<&'static str> {
    Some(match method {
        "server.live_handoff" => "would replace the server under test",
        "server.ssh_agent.register" => "no SSH agent socket",
        "client.window_title.set" | "client.window_title.clear" | "client_shell.surface.set" => {
            "client endpoint methods"
        }
        "product_announcement.dismiss" | "release_notes.dismiss" => {
            "no matching announcement or release"
        }
        "pane.spawn_private" | "server.private_rigs" => {
            "requires a caller that asked to see private panes"
        }
        "password_request.ask"
        | "password_request.answer"
        | "password_request.decline"
        | "password_request.mark_read"
        | "password_grace.end"
        | "password_entry.type" => {
            "no placed password helper, grace, or foreground password prompt"
        }
        "agent.start" => "no harness executable",
        "agent.explain" => "the reported fixture has no detection evidence",
        "agent.prompt" | "agent.send_keys" => "reported agent has no managed process",
        "integration.install" | "integration.uninstall" => "would change agent installations",
        "credential.mint" | "credential.revoke" => "no issued credentials",
        "pane.change.open" | "pane.change.hunks" => "no selected worktree diff",
        "pane.commit.change" | "pane.line.change" => "no selected commit diff or source line",
        "pane.file.links" | "pane.file.chunk" | "pane.file.info" | "pane.name.find" => {
            "the audio ticket fixture has no text preview or format reader"
        }
        "pane.file.entries" => "no named directory",
        "pane.picture" => "no terminal image",
        _ => return None,
    })
}

#[derive(Default)]
struct Walk {
    replies: BTreeMap<String, (Value, bool)>,
    events: BTreeMap<String, Vec<Value>>,
    focus: Vec<Value>,
    private: Value,
}

fn collect_events(
    mut events: Events,
    drained: std::sync::mpsc::Sender<()>,
) -> (BTreeMap<String, Vec<Value>>, Vec<Value>) {
    let mut ordinary = BTreeMap::<String, Vec<Value>>::new();
    let mut focus = Vec::new();
    loop {
        let event = events.next();
        let kind = event["event"].as_str().unwrap_or_else(|| panic!("{event}"));
        if kind == "workspace_renamed" {
            match event["data"]["label"].as_str() {
                Some("walk-end") => return (ordinary, focus),
                Some("walk-drain") => {
                    drained.send(()).unwrap();
                    continue;
                }
                _ => {}
            }
        }
        if matches!(kind, "pane_focused" | "tab_focused" | "workspace_focused") {
            focus.push(event);
        } else {
            ordinary.entry(kind.to_owned()).or_default().push(event);
        }
    }
}

fn redact_generated(value: &mut Value, ids: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if let Some(raw) = value.as_str().filter(|_| {
                    matches!(
                        key.as_str(),
                        "terminal_id" | "upload_id" | "ticket" | "credential_id" | "log_id"
                    ) || key == "id"
                        && value
                            .as_str()
                            .is_some_and(|id| id.starts_with("f_") || id.starts_with("g_"))
                        || key == "version"
                            && value
                                .as_str()
                                .is_some_and(|version| version.starts_with("v_"))
                }) {
                    let next = ids.len();
                    *value = json!(ids
                        .entry(format!("{key}:{raw}"))
                        .or_insert_with(|| format!("<id:{next}>")));
                } else if key == "path"
                    && value.as_str().is_some_and(|path| {
                        Path::new(path)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with("attachment-") && name.ends_with("-fixture")
                            })
                    })
                {
                    let path = Path::new(value.as_str().unwrap());
                    *value = json!(path.with_file_name("attachment-<generated>-fixture"));
                } else if matches!(
                    key.as_str(),
                    "input_or_command_at"
                        | "agent_status_changed_at"
                        | "shell_pid"
                        | "foreground_process_group_id"
                        | "pid"
                        | "label_at"
                        | "created_at_unix"
                        | "last_seen_unix"
                        | "expires_at"
                        | "expires_ms"
                        | "started_unix_ms"
                        | "finished_unix_ms"
                        | "set_at"
                        | "content_revision"
                        | "modified_ms"
                        | "at"
                        | "age_ms"
                        | "took_ms"
                ) && value.is_number()
                {
                    *value = json!("<generated>");
                } else {
                    redact_generated(value, ids);
                }
            }
        }
        Value::Array(rows) => rows.iter_mut().for_each(|row| redact_generated(row, ids)),
        _ => {}
    }
}

fn assert_public(value: &Value, private: &Value, context: &str) {
    let encoded = value.to_string();
    for field in [
        "workspace_id",
        "pane_id",
        "tab_id",
        "private_instance",
        "cwd",
        "terminal_id",
    ] {
        if let Some(secret) = private[field].as_str() {
            assert!(
                !encoded.contains(secret),
                "{context} exposed private {field}: {value}"
            );
        }
    }
}

fn completed_reply(
    call: &mut impl FnMut(&str, Value) -> Value,
    method: &str,
    params: &Value,
    private: &Value,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let reply = call(method, params.clone());
        if reply["result"]["partial"] != true {
            return reply;
        }
        // Repository views may answer before their local Git scan finishes.
        // Check those replies for private data too, then compare the complete views.
        assert_public(&reply, private, method);
        assert!(
            Instant::now() < deadline,
            "{method} stayed partial: {reply}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn init_repository(cwd: &Path) {
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-b", "main", "--template="]);
    git(&["add", "track.mp3"]);
    git(&["commit", "-m", "initial"]);
}

fn walk(home: &Path, caller: Caller, with_private: bool) -> Walk {
    let editor = home.join("editor");
    let mut f = Fixture::start_with_config(
        home,
        unused_local_port(),
        COMMAND_CONFIG,
        &[
            ("EDITOR", editor.to_str().unwrap()),
            ("VISUAL", editor.to_str().unwrap()),
            ("TMUX", ""),
            ("TMUX_TMPDIR", home.to_str().unwrap()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ],
    );
    support::drain_unused_pty_output(&*f.server._master);
    let cwd = home.join("ordinary-walk-place");
    let private_cwd = home.join("private-walk-place");
    let plugin = home.join("plugin");
    for path in [&cwd, &private_cwd, &plugin] {
        fs::create_dir(path).unwrap();
    }
    fs::write(&editor, "#!/bin/sh\nexec /bin/cat\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        plugin.join("herdr-plugin.toml"),
        format!(
            r#"
id = "{PLUGIN}"
name = "Walk plugin"
version = "0.1.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos"]
[[panes]]
id = "walk"
title = "Walk"
command = ["/bin/cat"]
[[actions]]
id = "walk"
title = "Walk"
command = ["/bin/sh", "-c", 'printf "%s" "$HERDR_PLUGIN_CONTEXT_JSON"']
"#
        ),
    )
    .unwrap();
    fs::write(
        cwd.join("track.mp3"),
        include_bytes!("../ws_api/named_files/fixtures/id3.mp3"),
    )
    .unwrap();
    init_repository(&cwd);
    let mut desk = device(f.address, TOKEN, true);
    let ready = device_call(
        &mut desk,
        "workspace.create",
        json!({"cwd":cwd,"focus":true,"label":"walk"}),
    );
    assert_ok(ready.clone());
    let mut setup = |method, params| {
        let reply = device_call(&mut desk, method, params);
        assert_ok(reply.clone());
        reply["result"].clone()
    };
    // A command pane stays running while it reports a synthetic agent. A
    // shell at its prompt can release that report on the next process poll.
    setup(
        "layout.apply",
        json!({"tab_id":ready["result"]["root_pane"]["tab_id"],"focus":true,
            "root":{"type":"pane","command":["/bin/sh","-c",
                "printf 'walk-ready\\n./track.mp3\\n'; while IFS= read -r line; do :; done"]}
        }),
    );
    let current = setup("pane.current", json!({}));
    let pane = &current["pane"];
    let pid = &pane["pane_id"];
    let split = setup(
        "pane.split",
        json!({"target_pane_id":pid,"direction":"right","focus":false}),
    );
    setup(
        "pane.wait_for_output",
        json!({"pane_id":pid,"source":"recent","match":{"type":"substring","value":OUTPUT},"timeout_ms":3000}),
    );
    let command = start_command_id(&home.join("r"));
    let mut file = Value::Null;
    assert!(support::wait_until(
        Duration::from_secs(3),
        Duration::from_millis(20),
        || {
            setup(
                "pane.read",
                json!({"pane_id":pid,"source":"recent","named_files":true}),
            );
            let files = setup("pane.files", json!({"pane_id":pid}));
            if let Some(track) = files["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == "track.mp3")
            {
                file = track["id"].clone();
            }
            file.is_string()
        }
    ));
    let version = setup("pane.file.stat", json!({"pane_id":pid,"file_id":file}))["version"].clone();
    assert!(version.is_string());
    let mut history = Value::Null;
    assert!(
        support::wait_until(Duration::from_secs(3), Duration::from_millis(20), || {
            history = setup("pane.file.history", json!({"pane_id":pid,"file_id":file}));
            history["partial"] != true && history["commits"][0]["id"].is_string()
        }),
        "fixture commit missing: {history}"
    );
    let commit = &history["commits"][0]["id"];
    let catalog: Value =
        serde_json::from_str(include_str!("../../docs/next/api/herdr-api.schema.json")).unwrap();
    let schema = &catalog["schemas"]["request"];
    let subscriptions = subscription_params(schema, pid);
    let (events, subscribed) = Events::subscribe(&f, caller, subscriptions);
    assert_ok(subscribed.clone());
    let (drained, drain_ack) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || collect_events(events, drained));

    let mut walk = Walk::default();
    walk.replies
        .insert("events.subscribe".into(), (subscribed, true));
    if with_private {
        walk.private = setup(
            "pane.spawn_private",
            json!({"cwd":private_cwd,"key":"fixture","focus":true}),
        );
        let info = setup("pane.current", json!({}));
        assert_eq!(info["pane"]["pane_id"], walk.private["pane_id"]);
        walk.private["terminal_id"] = info["pane"]["terminal_id"].clone();
        walk.private["cwd"] = json!(private_cwd);
        setup(
            "workspace.move",
            json!({"workspace_id":walk.private["workspace_id"],"insert_index":0}),
        );
    }
    setup(
        "pane.report_agent",
        json!({"pane_id":pid,"source":"fixture","agent":"fixture","state":"working"}),
    );
    let mut device = device(f.address, TOKEN, false);
    let mut call = |method: &str, params| match caller {
        Caller::Local => f.local(method, params),
        Caller::Device => device_call(&mut device, method, params),
    };
    let mut branches: Vec<_> = schema["oneOf"].as_array().unwrap().iter().collect();
    let mut upload = Value::Null;
    let mut ticket = Value::Null;
    let mut plugin_pane = Value::Null;
    let mut checkout = Value::Null;
    let mut content_revision = Value::Null;
    // Close the original pane, tab and workspace only after using their fixtures.
    branches.sort_by_key(|branch| {
        match branch["properties"]["method"]["const"].as_str().unwrap() {
            "plugin.link" => 0,
            "layout.set_split_ratio" | "pane.set_pinned" | "auto_close.plan" => 1,
            "agent.wait" | "events.wait" | "pane.wait_for_output" | "pane.read" | "agent.read" => 2,
            "agent.list" | "agent.get" | "agent.explain" | "agent.focus" | "agent.rename" => 2,
            "pane.clear_agent_authority" => 3,
            "pane.file.ticket" | "attachment.begin" | "plugin.pane.open" => 3,
            "pane.edit_scrollback" => 4,
            "plugin.disable" => 5,
            "plugin.enable" => 6,
            "plugin.unlink" => 7,
            "worktree.create" => 8,
            "worktree.list" | "worktree.open" => 9,
            "worktree.remove" => 10,
            "pane.close" => 11,
            "tab.close" => 12,
            "workspace.close" => 13,
            "server.reload_config" => 14,
            "server.stop" => 15,
            _ => 4,
        }
    });
    for branch in branches {
        let method = branch["properties"]["method"]["const"].as_str().unwrap();
        if matches!(method, "server.stop" | "events.subscribe") {
            continue;
        }
        let spec = &branch["properties"]["params"];
        let mut explicit = params_for(method, spec, &schema["$defs"], pane, &command);
        match method {
            "plugin.link" => explicit = json!({"path":plugin,"enabled":true}),
            "plugin.action.invoke" => {
                explicit = json!({
                    "plugin_id":PLUGIN,"action_id":"walk",
                    "context":{"workspace_id":pane["workspace_id"],"tab_id":pane["tab_id"],"focused_pane_id":pid}
                })
            }
            "plugin.pane.focus" | "plugin.pane.close" => explicit["pane_id"] = plugin_pane.clone(),
            "popup.close" => {
                assert_ok(call(
                    "plugin.pane.open",
                    json!({"plugin_id":PLUGIN,"entrypoint":"walk","placement":"popup"}),
                ));
            }
            "plugin.log.list" => {
                assert!(
                    support::wait_until(Duration::from_secs(2), Duration::from_millis(10), || {
                        setup("plugin.log.list", json!({"plugin_id":PLUGIN}))["logs"]
                            .as_array()
                            .is_some_and(|logs| {
                                logs.len() == 2
                                    && logs.iter().all(|log| log["status"] == "succeeded")
                            })
                    }),
                    "plugin action did not complete"
                );
            }
            "events.wait" => {
                explicit = json!({"match_event":{"event":"pane_agent_status_changed","pane_id":pid,"agent_status":"working"},"timeout_ms":300})
            }
            "tab.close" => explicit["tab_id"] = pane["tab_id"].clone(),
            "workspace.close" => explicit["close_group"] = json!(true),
            "agent.send_keys" => explicit["target"] = split["pane"]["pane_id"].clone(),
            "worktree.create" => {
                explicit = json!({"workspace_id":pane["workspace_id"],"branch":"walk-explicit",
                    "path":home.join("checkout-explicit"),"focus":false,"trust_repository":true});
            }
            "worktree.open" => {
                explicit = json!({"workspace_id":pane["workspace_id"],
                "branch":"walk-explicit","focus":false,"trust_repository":true})
            }
            "worktree.remove" => {
                explicit = json!({"workspace_id":checkout,"force":true,"trust_repository":true})
            }
            "worktree.list" => explicit["trust_repository"] = json!(true),
            "pane.commit.card" | "pane.commit.files" => explicit["id"] = json!(commit),
            "pane.copy_search" => {
                explicit["content_revision"] = content_revision.clone();
                explicit["query"] = json!(OUTPUT);
            }
            "pane.file.ticket.drop" => explicit["ticket"] = ticket.clone(),
            "attachment.begin" => explicit["size"] = json!(1),
            "attachment.append" => {
                explicit = json!({"upload_id":upload,"bytes_b64":"YQ==","offset":0})
            }
            "attachment.commit" => explicit = json!({"upload_id":upload,"size":1}),
            _ => {}
        }
        if explicit.get("file_id").is_some() {
            explicit["file_id"] = file.clone();
            if explicit.get("version").is_some() || method == "pane.file.ticket" {
                explicit["version"] = version.clone();
            }
        }
        let mut implicit = explicit.clone();
        omit_targets(&mut implicit);
        if method == "plugin.action.invoke" {
            implicit.as_object_mut().unwrap().remove("context");
        }
        if method == "worktree.create" {
            implicit["branch"] = json!("walk-implicit");
            implicit["path"] = json!(home.join("checkout-implicit"));
        }
        if method == "layout.set_split_ratio" {
            implicit["ratio"] = json!(0.6);
        }
        let cases = if implicit == explicit {
            vec![("implicit", implicit)]
        } else {
            vec![("explicit", explicit), ("implicit", implicit)]
        };
        for (index, (form, params)) in cases.into_iter().enumerate() {
            // Keep the last public workspace and its local focus on the same
            // pane in both runs. Reapply the desk focus before every request.
            if !matches!(
                method,
                "pane.close" | "tab.close" | "workspace.close" | "server.reload_config"
            ) && f.local("pane.current", json!({}))["result"]["pane"]["pane_id"] != *pid
            {
                setup("pane.focus", json!({"pane_id":pid}));
            }
            if with_private
                && setup("pane.current", json!({}))["pane"]["pane_id"] != walk.private["pane_id"]
            {
                setup(
                    "workspace.focus",
                    json!({"workspace_id":walk.private["workspace_id"]}),
                );
            }
            let mut reply = completed_reply(&mut call, method, &params, &walk.private);
            if method == "server.lookup_place" {
                let ordinary = json!(cwd.canonicalize().unwrap());
                assert!(
                    reply["result"]["places"].as_array().is_some_and(|places| {
                        places.iter().any(|place| {
                            place["source"] == "workspace" && place["path"] == ordinary
                        })
                    }),
                    "ordinary place missing: {reply}"
                );
            }
            if index == 0 {
                match method {
                    "pane.copy_motion" => {
                        content_revision = reply["result"]["content_revision"].clone();
                    }
                    "attachment.begin" => upload = reply["result"]["upload_id"].clone(),
                    "pane.file.ticket" => ticket = reply["result"]["ticket"].clone(),
                    "plugin.pane.open" => {
                        plugin_pane = reply["result"]["plugin_pane"]["pane"]["pane_id"].clone()
                    }
                    "worktree.create" => {
                        checkout = reply["result"]["workspace"]["workspace_id"].clone()
                    }
                    _ => {}
                }
            }
            if method == "pane.file.ticket"
                && ticket.is_string()
                && reply["result"]["path"] == format!("/file/{}", ticket.as_str().unwrap())
            {
                reply["result"]["path"] = json!("/file/<ticket>");
            }
            if method == "command.invoke" && reply.get("result").is_some() {
                let result = [&cwd, &private_cwd, home].map(|dir| dir.join("command-result"));
                assert!(
                    support::wait_until(Duration::from_secs(2), Duration::from_millis(5), || {
                        result.iter().any(|path| path.is_file())
                    }),
                    "custom command did not run"
                );
                let output = result.iter().find(|path| path.is_file()).unwrap();
                reply["command_output"] = json!(fs::read_to_string(output).unwrap());
                fs::remove_file(output).unwrap();
            }
            let params_schema = spec["$ref"].as_str().map_or(spec, |name| {
                &schema["$defs"][name.rsplit('/').next().unwrap()]
            });
            let required_missing = params_schema["required"]
                .as_array()
                .is_some_and(|required| {
                    required.iter().any(|key| {
                        key.as_str()
                            .is_some_and(|key| target_field(key) && params.get(key).is_none())
                    })
                });
            // An agent-status wait requires the pane inside its match object.
            let requires_nested_target = method == "events.wait" && form == "implicit";
            // Search and record reads also have to succeed on empty data.
            // The fixture supplies no indexed transcript or password record.
            let must_succeed = !required_missing
                && !requires_nested_target
                && without_success_fixture(method).is_none();
            walk.replies
                .insert(format!("{method} {form}"), (reply, must_succeed));
        }
    }
    let barrier = setup("workspace.create", json!({"cwd":cwd,"label":"barrier"}));
    let barrier = &barrier["workspace"]["workspace_id"];
    for label in ["walk-drain", "walk-end"] {
        setup(
            "workspace.rename",
            json!({"workspace_id":barrier,"label":label}),
        );
        if label == "walk-drain" {
            drain_ack.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
    (walk.events, walk.focus) = reader.join().unwrap();
    walk.replies
        .insert("server.stop".into(), (call("server.stop", json!({})), true));
    f.server.child.wait().unwrap();
    drop(f);
    fs::remove_dir_all(home).unwrap();
    walk
}

#[test]
fn public_methods_and_events_agree_while_private_pane_has_focus() {
    let home = TestHome(unique_test_dir());
    let mut failures = Vec::new();
    for caller in [Caller::Local, Caller::Device] {
        let mut expected = walk(&home.0, caller, false);
        let mut actual = walk(&home.0, caller, true);
        let mut expected_ids = BTreeMap::new();
        let mut actual_ids = BTreeMap::new();
        // Establish the ordinary terminal correspondence before a failed
        // request can change the order in which either run mentions one.
        for (snapshot, ids) in [
            (&expected.replies, &mut expected_ids),
            (&actual.replies, &mut actual_ids),
        ] {
            let mut initial = snapshot["session.snapshot implicit"].0.clone();
            redact_generated(&mut initial, ids);
        }
        for (case, (reply, must_succeed)) in &mut actual.replies {
            let (control, _) = expected.replies.get_mut(case).unwrap();
            assert_public(reply, &actual.private, case);
            if *must_succeed && control.get("result").is_none() {
                failures.push(format!("{caller:?} {case} control failed: {control}"));
            }
            redact_generated(control, &mut expected_ids);
            redact_generated(reply, &mut actual_ids);
            if reply != control {
                failures.push(format!(
                    "{caller:?} {case}\n  control: {control}\n  private: {reply}"
                ));
            }
        }
        for event in &actual.focus {
            assert_public(event, &actual.private, "focus event");
        }
        for (kind, rows) in &actual.events {
            for event in rows {
                assert_public(event, &actual.private, kind);
            }
        }
        for (events, ids) in [
            (&mut expected.events, &mut expected_ids),
            (&mut actual.events, &mut actual_ids),
        ] {
            for rows in events.values_mut() {
                for event in rows {
                    redact_generated(event, ids);
                }
            }
        }
        let kinds: std::collections::BTreeSet<_> =
            expected.events.keys().chain(actual.events.keys()).collect();
        for kind in kinds {
            let control = expected
                .events
                .get(kind)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let rows = actual
                .events
                .get(kind)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if control != rows {
                let first = control
                    .iter()
                    .zip(rows)
                    .position(|(a, b)| a != b)
                    .unwrap_or(control.len().min(rows.len()));
                failures.push(format!("{caller:?} {kind}: {} versus {} events, first difference at {first}\n  control: {:?}\n  private: {:?}", control.len(), rows.len(), control.get(first), rows.get(first)));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
