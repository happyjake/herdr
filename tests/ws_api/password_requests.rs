use super::*;
use base64::Engine as _;
use serde_json::{json, Value};

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "password_requests/prompts.rs"]
mod prompts;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod secret_cli;
#[path = "password_requests/sign_in.rs"]
mod sign_in;

const ASK_TIMEOUT: Duration = Duration::from_secs(5);
const FIXTURE_PROMPT: &str = "Fixture\n\u{202e}prompt";

struct Fixture {
    server: Option<WsTestServer>,
    data_dir: PathBuf,
}

impl Fixture {
    fn start(extra_env: &[(&str, &str)]) -> Self {
        Self::start_at(unique_test_dir(), extra_env)
    }

    fn start_at(base: PathBuf, extra_env: &[(&str, &str)]) -> Self {
        Self::start_with_config(base, "", extra_env)
    }

    fn start_with_config(base: PathBuf, config_tail: &str, extra_env: &[(&str, &str)]) -> Self {
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let bin = base.join("bin");
        fs::create_dir(&bin).unwrap();
        // Login shells can rewrite PATH in the system profile before
        // launching model-listing commands.
        fs::write(
            home.join(".profile"),
            format!("export PATH='{}'\n", bin.display()),
        )
        .unwrap();
        let home = home.to_str().unwrap();
        let mut env = vec![
            ("HOME", home),
            ("XDG_STATE_HOME", home),
            ("PATH", bin.to_str().unwrap()),
        ];
        env.extend_from_slice(extra_env);
        let server = start_ws_test_server_at_with_config(
            Path::new(env!("CARGO_BIN_EXE_herdr")),
            base,
            config_tail,
            &env,
        );
        let log_path = server_log_path(&server.config_home);
        let config_dir = log_path.parent().unwrap();
        let session = extra_env
            .iter()
            .rev()
            .find_map(|&(key, value)| (key == "HERDR_SESSION").then_some(value));
        let data_dir = match session {
            Some(name) => config_dir.join("sessions").join(name),
            None => config_dir.to_owned(),
        };
        Self {
            server: Some(server),
            data_dir,
        }
    }

    fn server(&self) -> &WsTestServer {
        self.server.as_ref().unwrap()
    }

    fn local(&self, method: &str, params: Value) -> Value {
        unix_request(&self.server().socket_path, &call("local", method, params))
    }

    fn pane(&self) -> String {
        self.local(
            "workspace.create",
            json!({"cwd": self.server().base, "focus": true}),
        )["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn get(&self, pane: &str) -> Value {
        self.local("pane.get", json!({"pane_id": pane}))["result"]["pane"].clone()
    }

    fn ws(&self) -> WsClient {
        WsClient::connect(self.server().ws_addr, TEST_TOKEN)
    }

    fn record_path(&self) -> PathBuf {
        server_log_path(&self.server().config_home).with_file_name("password-requests.log")
    }

    fn launch(&self, pane: &str, mode: &str, count: usize, tag: &str) -> PathBuf {
        self.launch_with_prompt(pane, mode, count, tag, FIXTURE_PROMPT)
    }

    fn launch_with_prompt(
        &self,
        pane: &str,
        mode: &str,
        count: usize,
        tag: &str,
        prompt: &str,
    ) -> PathBuf {
        let dir = self.server().base.join(tag);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("prompt"), prompt).unwrap();
        let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
        let exe = quote(&std::env::current_exe().unwrap());
        let invoke = if mode == "wide" {
            let argv0 = dir.join("argv0");
            fs::write(&argv0, format!("helper\n\u{202e}{}", "x".repeat(4096))).unwrap();
            format!(
                r#"/bin/bash -c 'exec -a "$(/bin/cat "$1")" "$2" --ignored --exact password_requests::ask_child' _ {} {exe}"#,
                quote(&argv0)
            )
        } else {
            format!("{exe} --ignored --exact password_requests::ask_child")
        };
        let invoke = if mode == "ssh-parent" {
            let proxy = format!("ProxyCommand={invoke}");
            format!(
                "/usr/bin/ssh -F /dev/null -o {} localhost",
                quote(Path::new(&proxy)),
            )
        } else {
            invoke
        };
        let private_bin = self.server().base.join("bin");
        let expected_path = if cfg!(target_os = "linux") {
            std::env::join_paths([self.data_dir.join("askpass-bin"), private_bin]).unwrap()
        } else {
            private_bin.into_os_string()
        };
        let mut command = format!(
            "set +m; PW_TEST_DIR={} PW_TEST_SOCKET={} PW_TEST_PATH={} PW_TEST_MODE={mode} PW_TEST_COUNT={count} {invoke} &",
            quote(&dir), quote(&self.server().socket_path), quote(Path::new(&expected_path)),
        );
        if mode == "daemon" {
            command.push_str(" wait");
            command = format!(
                "/bin/bash -c 'exec -a codex /bin/bash -c \"$1\" app-server' _ {} &",
                quote(Path::new(&command)),
            );
        }
        let sent = self.local("pane.send_text", json!({"pane_id": pane, "text": command}));
        assert_eq!(sent["result"]["type"], "ok");
        let enter = self.local(
            "pane.send_keys",
            json!({"pane_id": pane, "keys": ["Enter"]}),
        );
        assert_eq!(enter["result"]["type"], "ok");
        dir
    }

    fn install_stand_in_helper(&self) {
        let helper = self.data_dir.join("herdr-askpass");
        assert!(fs::symlink_metadata(&helper).unwrap().is_symlink());
        let replacement = helper.with_extension("replacement");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &replacement).unwrap();
        fs::rename(replacement, helper).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            cleanup_spawned_herdr(server.child, server.base);
        }
    }
}

fn call(id: &str, method: &str, params: Value) -> String {
    json!({"id": id, "method": method, "params": params}).to_string()
}

fn record_entries(ws: &mut WsClient) -> Vec<Value> {
    let reply = ws.request(&call("record", "password_request.record", json!({})));
    assert_eq!(
        reply["result"]["type"], "password_request_record",
        "{reply}"
    );
    reply["result"]["entries"].as_array().unwrap().clone()
}

fn wait_for<T>(timeout: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "password request fixture timed out"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn helper_reply(dir: &Path, name: &str, within: Duration) -> Value {
    let deadline = Instant::now() + within;
    loop {
        if let Some(value) = fs::read(dir.join(name))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for helper {name}, state: {:?}",
            fs::read_to_string(dir.join("state")).ok()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn open_one(fixture: &Fixture, pane: &str, mode: &str, tag: &str) -> (PathBuf, String) {
    let dir = fixture.launch(pane, mode, 1, tag);
    let opened = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
    assert_eq!(
        opened["result"]["type"], "password_request_opened",
        "{opened}"
    );
    assert_eq!(opened["id"], "ask");
    (dir, opened["result"]["request_id"].as_str().unwrap().into())
}

#[test]
#[ignore = "run as a child in a test pane"]
fn ask_child() {
    let dir = PathBuf::from(std::env::var_os("PW_TEST_DIR").unwrap());
    let socket = PathBuf::from(std::env::var_os("PW_TEST_SOCKET").unwrap());
    let mode = std::env::var("PW_TEST_MODE").unwrap();
    let count: usize = std::env::var("PW_TEST_COUNT").unwrap().parse().unwrap();
    let expected_path = std::env::var_os("PW_TEST_PATH").unwrap();
    if std::env::var_os("PATH").as_ref() != Some(&expected_path) {
        fs::write(dir.join("state"), "fixture shell PATH is not private").unwrap();
        panic!("fixture shell PATH is not private");
    }
    let prompt = fs::read_to_string(dir.join("prompt")).unwrap();
    if mode == "detached" {
        assert!(unsafe { libc::setsid() } >= 0);
    }
    let mut pending = Vec::new();
    for index in 0..count {
        let mut helper = JsonLineReader::connect(&socket);
        let params = if matches!(mode.as_str(), "raw" | "raw-disconnect") {
            serde_json::from_str(&prompt).unwrap()
        } else {
            json!({"prompt": prompt})
        };
        helper.send_line(&call("ask", "password_request.ask", params));
        let opened = helper.read_raw_line(ASK_TIMEOUT);
        fs::write(dir.join(format!("opened-{index}")), &opened).unwrap();
        if serde_json::from_str::<Value>(&opened)
            .unwrap()
            .get("result")
            .is_some()
        {
            pending.push((index, helper));
        }
    }
    if matches!(mode.as_str(), "disconnect" | "raw-disconnect") {
        wait_for(ASK_TIMEOUT, || dir.join("release").exists().then_some(()));
        drop(pending);
        wait_for(ASK_TIMEOUT, || dir.join("finished").exists().then_some(()));
        fs::write(dir.join("alive-after-disconnect"), b"").unwrap();
        return;
    }
    if mode == "exit" {
        use std::os::fd::OwnedFd;
        use std::process::{Command, Stdio};
        let (_, helper) = pending.pop().unwrap();
        assert!(helper.buf.is_empty());
        let stream = OwnedFd::from(helper.stream);
        // It must outlive the original peer to prove process liveness is
        // checked independently of the socket. The system reaps the reader.
        #[allow(clippy::zombie_processes)]
        let _reader = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "password_requests::read_after_caller_exit",
            ])
            .stdin(Stdio::from(stream))
            .spawn()
            .unwrap();
        wait_for(ASK_TIMEOUT, || dir.join("release").exists().then_some(()));
        return;
    }
    for (index, mut helper) in pending {
        let ended = helper.read_raw_line(Duration::from_secs(15));
        fs::write(dir.join("state"), "received end line").unwrap();
        if mode == "raw" {
            let mut reply: Value = serde_json::from_str(&ended).unwrap();
            let result = reply["result"].as_object_mut().unwrap();
            if result["outcome"] == "answered" {
                let marker = secret_marker(result["request_id"].as_str().unwrap());
                let delivered = result.remove("password").unwrap();
                assert!(
                    delivered.as_str() == Some(&marker),
                    "wrong answer delivered"
                );
            }
            fs::write(dir.join(format!("ended-{index}")), reply.to_string()).unwrap();
        } else {
            fs::write(dir.join(format!("ended-{index}")), ended).unwrap();
        }
        assert!(helper.buf.is_empty(), "helper received another reply");
        let mut extra = [0];
        helper.stream.set_nonblocking(true).unwrap();
        let eof = wait_for(Duration::from_secs(2), || {
            match helper.stream.read(&mut extra) {
                Err(err) if retryable_socket_read(&err) => None,
                result => Some(result),
            }
        });
        fs::write(dir.join("state"), format!("read after end: {eof:?}")).unwrap();
        assert_eq!(eof.unwrap(), 0);
        fs::write(dir.join(format!("closed-{index}")), b"").unwrap();
    }
}

#[test]
#[ignore = "run with the held connection after its original caller exits"]
fn read_after_caller_exit() {
    use std::io::BufRead as _;
    let dir = PathBuf::from(std::env::var_os("PW_TEST_DIR").unwrap());
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).unwrap();
    fs::write(dir.join("ended-0"), line).unwrap();
}

#[test]
fn password_request_without_a_pane_is_refused() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let reply = fixture.local("password_request.ask", json!({"prompt": "Test prompt"}));
    assert_eq!(reply["error"]["code"], "password_request_unplaced");
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
fn secret_request_refuses_a_foreign_peer_in_a_pane() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let mut subscriber = fixture.ws();
    let subscription = subscriber.request(&call(
        "sub",
        "events.subscribe",
        json!({"live_only": true, "subscriptions": [
            {"type": "pane.updated"},
            {"type": "pane.agent_status_changed", "pane_id": pane}
        ]}),
    ));
    assert_eq!(subscription["result"]["type"], "subscription_started");
    let params = json!({"prompt": "", "secret": {
        "kind": "key", "name": "APP_KEY",
        "run": {"path": "/usr/bin/true", "argv": ["true"], "cwd": "/"}
    }});
    let dir = fixture.launch_with_prompt(&pane, "raw", 1, "foreign", &params.to_string());
    let reply = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
    assert_eq!(reply["error"]["code"], "password_request_caller", "{reply}");
    assert!(fixture.get(&pane).get("password_requests").is_none());
    assert!(record_entries(&mut fixture.ws()).is_empty());
    assert!(!fixture.record_path().exists());
    assert!(subscriber
        .try_read_json(Duration::from_millis(350))
        .is_none());
}

#[test]
fn secret_request_refuses_invalid_shapes_before_placement() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let run = json!({"path": "/usr/bin/true", "argv": ["true"], "cwd": "/"});
    let save = json!({
        "file": "/project/.env", "project": "/project", "replaces": false, "creates": true
    });
    let valid = json!({"kind": "key", "name": "APP_KEY", "run": run});
    for (field, bad) in [
        ("run", Value::Null),
        ("save", save.clone()),
        ("kind", json!("passphrase")),
        ("name", json!("9KEY")),
        ("name", json!("M".repeat(65))),
        ("name", json!("CAFÉ")),
        ("purpose", json!("")),
        ("purpose", json!("é".repeat(201))),
        ("purpose", Value::Null),
        ("step", json!(1)),
        ("steps", json!(2)),
        ("run", json!({"path": "true", "argv": ["true"], "cwd": "/"})),
        ("run", json!({"path": "/bin/true", "argv": [], "cwd": "/"})),
    ] {
        let mut secret = valid.clone();
        secret[field] = bad;
        let reply = fixture.local(
            "password_request.ask",
            json!({"prompt": "", "secret": secret}),
        );
        assert_eq!(
            reply["error"]["code"], "invalid_params",
            "{secret}: {reply}"
        );
    }
    for secret in [
        Value::Null,
        json!({"kind": "key", "name": "APP_KEY"}),
        json!({"kind": "code", "name": "APP_KEY", "save": save}),
        json!({"kind": "password", "name": "APP_KEY", "step": 1, "steps": 2, "save": save}),
        json!({"kind": "key", "name": "APP_KEY", "step": 0, "steps": 2, "run": run}),
        json!({"kind": "key", "name": "APP_KEY", "step": 1, "steps": 1, "run": run}),
        json!({"kind": "key", "name": "APP_KEY", "step": 1, "steps": 6, "run": run}),
        json!({"kind": "key", "name": "APP_KEY", "step": 3, "steps": 2, "run": run}),
    ] {
        let reply = fixture.local(
            "password_request.ask",
            json!({"prompt": "", "secret": secret}),
        );
        assert_eq!(
            reply["error"]["code"], "invalid_params",
            "{secret}: {reply}"
        );
    }
    let reply = fixture.local(
        "password_request.ask",
        json!({"prompt": "text", "secret": valid}),
    );
    assert_eq!(reply["error"]["code"], "invalid_params");
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

fn secret_marker(request_id: &str) -> String {
    format!("fixture-answer-{request_id}-é-\"-\\")
}

#[test]
fn secret_request_rejects_parent_components_in_each_target() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    for (label, target) in [
        (
            "shared save prefix",
            json!({"save": {
                "file": "/project/../other/.env", "project": "/project/../other",
                "replaces": false, "creates": true
            }}),
        ),
        (
            "path",
            json!({"run": {"path": "/usr/../bin/true", "argv": ["true"], "cwd": "/"}}),
        ),
        (
            "cwd",
            json!({"run": {"path": "/usr/bin/true", "argv": ["true"], "cwd": "/project/../other"}}),
        ),
    ] {
        let mut claim = json!({"kind": "key", "name": "APP_KEY"});
        claim
            .as_object_mut()
            .unwrap()
            .extend(target.as_object().unwrap().clone());
        let reply = fixture.local(
            "password_request.ask",
            json!({"prompt": "", "secret": claim}),
        );
        assert_eq!(reply["error"]["code"], "invalid_params", "{label}: {reply}");
    }
}

#[test]
fn secret_request_enforces_path_limits_in_bytes() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    // The project is short enough for a settings filename within the limit.
    let base = format!("/{}", "é".repeat(2045));
    let at_limit = format!("{base}/.env");
    let over_limit = format!("{at_limit}x");
    assert_eq!(at_limit.len(), 4096);
    assert_eq!(over_limit.len(), 4097);
    for (path, expected) in [
        (&at_limit, "password_request_caller"),
        (&over_limit, "invalid_params"),
    ] {
        for (label, target) in [
            (
                "path",
                json!({"run": {"path": path, "argv": ["true"], "cwd": "/"}}),
            ),
            (
                "cwd",
                json!({"run": {"path": "/usr/bin/true", "argv": ["true"], "cwd": path}}),
            ),
            (
                "file",
                json!({"save": {
                    "file": path, "project": base, "replaces": false, "creates": true
                }}),
            ),
        ] {
            let mut claim = json!({"kind": "key", "name": "APP_KEY"});
            claim
                .as_object_mut()
                .unwrap()
                .extend(target.as_object().unwrap().clone());
            let reply = fixture.local(
                "password_request.ask",
                json!({"prompt": "", "secret": claim}),
            );
            assert_eq!(
                reply["error"]["code"],
                expected,
                "{label} ({} bytes): {reply}",
                path.len()
            );
        }
    }
}

#[test]
fn secret_request_projects_and_records_run_and_save() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    fixture.install_stand_in_helper();
    let home = fixture.server().base.join("home");
    let project = home.join("project\t\u{202e}");
    let path = project.join("program\n");
    let file = project.join(".env\u{2067}");
    let exe = std::env::current_exe().unwrap();
    let mut ws = fixture.ws();
    let mut subscriber = fixture.ws();
    let sub = subscriber.request(&call(
        "sub",
        "events.subscribe",
        json!({"live_only": true, "subscriptions": [
            {"type": "pane.updated"},
            {"type": "pane.agent_status_changed", "pane_id": pane}
        ]}),
    ));
    assert_eq!(sub["result"]["type"], "subscription_started");
    let pong = fixture.local("ping", json!({}));
    assert_eq!(pong["result"]["capabilities"]["secret_requests"], true);
    let mut markers = Vec::new();
    for (index, (kind, save)) in [
        ("key", None),
        ("password", None),
        ("code", None),
        ("key", Some((true, false, " (replaces the one there)"))),
        ("password", Some((false, true, " (a new file)"))),
        ("password", Some((false, false, ""))),
    ]
    .into_iter()
    .enumerate()
    {
        let mut secret = json!({"kind": kind, "name": "APP_KEY", "purpose": "for\napp\u{202e}"});
        let mut projected = json!({"name": "APP_KEY", "purpose": r"for\napp\u{202e}"});
        if let Some((replaces, creates, _)) = save {
            secret["save"] =
                json!({"file": file, "project": project, "replaces": replaces, "creates": creates});
            projected["save"] = json!({"file": r".env\u{2067}", "project": r"~/project\t\u{202e}", "replaces": replaces, "creates": creates});
        } else {
            let argv = ["program", "with\t\u{202e}", &"x".repeat(4096)];
            secret["run"] = json!({"path": path, "argv": argv, "cwd": project});
            secret["step"] = json!(2);
            secret["steps"] = json!(3);
            projected["run"] =
                json!({"path": r"~/project\t\u{202e}/program\n", "cwd": r"~/project\t\u{202e}"});
            projected["step"] = json!(2);
            projected["steps"] = json!(3);
        }
        let params = json!({"prompt": "", "secret": secret});
        let dir = fixture.launch_with_prompt(
            &pane,
            "raw",
            1,
            &format!("claim-{index}"),
            &params.to_string(),
        );
        let opened = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
        assert_eq!(
            opened["result"]["type"], "password_request_opened",
            "{opened}"
        );
        assert_eq!(opened["result"]["seconds"], 600);
        let id = opened["result"]["request_id"].as_str().unwrap();
        let pane_info = fixture.get(&pane);
        let requests = pane_info["password_requests"].as_array().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        let asked_at = request["asked_at"].as_u64().unwrap();
        let mut expected = json!({
            "id": id, "asks": kind, "checked": true,
            "requester": {"program": "herdr", "path": exe, "system": false},
            "prompt": "", "asked_at": asked_at, "ends_at": asked_at + 600, "secret": projected
        });
        if let Some((_, _, suffix)) = save {
            expected["command"] = json!(format!(
                r"save APP_KEY in ~/project\t\u{{202e}}/.env\u{{2067}}{suffix}"
            ));
        } else {
            let prefix = r"program with\t\u{202e} ";
            expected["command"] = json!(format!("{prefix}{}", "x".repeat(4096 - prefix.len())));
            expected["command_cut"] = json!(true);
        }
        assert_eq!(*request, expected);
        let observe = |subscriber: &mut WsClient, requests: &Value| {
            for (kind, pointer) in [
                ("pane_updated", "/data/pane"),
                ("pane.agent_status_changed", "/data"),
            ] {
                wait_for_event_matching(
                    &mut |timeout| {
                        let event = subscriber.read_json(timeout);
                        assert!(!event.to_string().contains("fixture-answer-"));
                        event
                    },
                    kind,
                    ASK_TIMEOUT,
                    |event| {
                        let projection = event.pointer(pointer).unwrap();
                        projection["pane_id"] == pane
                            && projection["password_requests"] == *requests
                    },
                );
            }
        };
        observe(&mut subscriber, &json!([expected]));
        let marker = secret_marker(id);
        let answer = ws.request(&call(
            "answer",
            "password_request.answer",
            json!({"request_id": id, "password": marker}),
        ));
        assert_eq!(answer, json!({"id": "answer", "result": {"type": "ok"}}));
        let ended = helper_reply(&dir, "ended-0", ASK_TIMEOUT);
        assert_eq!(
            ended,
            json!({"id": "ask", "result": {
                "type": "password_request_ended", "request_id": id, "outcome": "answered"
            }})
        );
        observe(&mut subscriber, &Value::Null);
        let entries = record_entries(&mut ws);
        let mut record = expected;
        record.as_object_mut().unwrap().remove("ends_at");
        assert!(entries[0]["ended_at"].as_u64().unwrap() >= asked_at);
        record["ended_at"] = entries[0]["ended_at"].clone();
        record["pane_id"] = json!(pane);
        record["outcome"] = json!("answered");
        record["with"] = json!("typed");
        record["by"] = json!({"tier": "managing"});
        assert_eq!(entries[0], record);
        let line = fs::read_to_string(fixture.record_path()).unwrap();
        let last: Value = serde_json::from_str(line.lines().last().unwrap()).unwrap();
        assert_eq!(last, record);
        // The prefix survives JSON escaping of the marker's final characters.
        markers.push(format!("fixture-answer-{id}"));
    }
    let stopped = fixture.local("server.stop", json!({}));
    assert_eq!(stopped["result"]["type"], "ok");
    wait_for(ASK_TIMEOUT, || {
        (!fixture.server().socket_path.exists()).then_some(())
    });
    let saved = fs::read_to_string(fixture.data_dir.join("session.json")).unwrap();
    assert!(!saved.contains("password_requests") && !saved.contains("APP_KEY"));
    for marker in &markers {
        assert!(!files_contain(&fixture.server().base, marker.as_bytes()));
    }
    let control = home.join("scan-control");
    fs::write(&control, &markers[0]).unwrap();
    assert!(files_contain(&fixture.server().base, markers[0].as_bytes()));
    fs::remove_file(control).unwrap();
}

#[test]
fn a_fresh_helper_for_the_same_caller_and_answered_prompt_is_again() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let mut ws = fixture.ws();
    let common_prefix = "q".repeat(400);
    let prompt = format!("{common_prefix} first");
    let other_prompt = format!("{common_prefix} second");
    let mut previous_id = None;

    for (tag, raw_prompt, again) in [
        ("first", &prompt, false),
        ("other", &other_prompt, false),
        ("repeated", &prompt, true),
    ] {
        let dir = fixture.launch_with_prompt(&pane, "wait", 1, tag, raw_prompt);
        let opened = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
        assert_eq!(
            opened["result"]["type"], "password_request_opened",
            "{opened}"
        );
        let id = opened["result"]["request_id"].as_str().unwrap().to_owned();
        assert_ne!(previous_id.as_ref(), Some(&id));
        let requests = fixture.get(&pane)["password_requests"].clone();
        let request = &requests[0];
        assert_eq!(request["id"], id);
        assert_eq!(request["prompt"], common_prefix);
        assert_eq!(request.get("again"), again.then_some(&Value::Bool(true)));
        let program = request["requester"]["program"].as_str().unwrap();
        assert!(["sh", "bash", "dash"].contains(&program), "{request}");
        assert_eq!(request["unknown"], json!(["program"]));

        let (method, params, outcome) = if tag == "first" {
            let word = format!("fixture-{}-{tag}", std::process::id());
            (
                "password_request.answer",
                json!({"request_id": id, "password": word}),
                "answered",
            )
        } else {
            (
                "password_request.decline",
                json!({"request_id": id}),
                "declined",
            )
        };
        assert_eq!(
            ws.request(&call(tag, method, params))["result"]["type"],
            "ok"
        );
        assert_eq!(
            helper_reply(&dir, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
            outcome
        );
        wait_for(ASK_TIMEOUT, || dir.join("closed-0").exists().then_some(()));
        previous_id = Some(id);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn an_installed_stand_in_helper_projects_its_system_ssh_parent() {
    let _lock = test_lock();
    assert_installed_stand_in_helper_projects_its_system_ssh_parent(None);
    assert_installed_stand_in_helper_projects_its_system_ssh_parent(Some("request-fixture"));
}

#[cfg(target_os = "macos")]
fn assert_installed_stand_in_helper_projects_its_system_ssh_parent(session: Option<&str>) {
    let env = session.map(|name| [("HERDR_SESSION", name)]);
    let fixture = Fixture::start(env.as_ref().map_or(&[], |pairs| pairs.as_slice()));
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let (dir, id) = open_one(&fixture, &pane, "ssh-parent", "ssh");

    let requests = fixture.get(&pane)["password_requests"].clone();
    let request = &requests[0];
    assert_eq!(request["requester"]["program"], "ssh");
    assert_eq!(request["requester"]["path"], "/usr/bin/ssh");
    assert_eq!(request["requester"]["system"], true);
    assert_eq!(request["checked"], false);
    assert_eq!(request["asks"], "other");
    assert_eq!(request["unknown"], json!(["options"]));
    assert_eq!(request["prompt"], r"Fixture\n\u{202e}prompt");
    assert_eq!(
        request["ends_at"].as_u64().unwrap() - request["asked_at"].as_u64().unwrap(),
        100
    );
    assert!(request.get("far").is_none());
    assert!(request["requester"].get("host").is_none());
    assert!(request["command"]
        .as_str()
        .unwrap()
        .contains("ProxyCommand="));

    let mut ws = fixture.ws();
    let reply = ws.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": id}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&dir, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
        "declined"
    );
    let entries = record_entries(&mut ws);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], id);
    for field in ["checked", "unknown", "requester", "prompt"] {
        assert_eq!(entries[0][field], request[field], "record changed {field}");
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_slow_requester_read_leaves_panes_and_other_requests_responsive() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let probe = base.join("judgment-probe");
    fs::create_dir_all(&probe).unwrap();
    let fixture = Fixture::start_at(
        base,
        &[("HERDR_TEST_PASSWORD_REQUEST_PROBE", probe.to_str().unwrap())],
    );
    let pane = fixture.pane();
    let mut ws = fixture.ws();
    fs::write(probe.join("hold"), b"").unwrap();
    let slow = fixture.launch(&pane, "wait", 1, "slow");
    wait_for(ASK_TIMEOUT, || probe.join("started").exists().then_some(()));

    ws.send(&call("read", "pane.get", json!({"pane_id": pane})));
    let pane_reply = ws
        .try_read_json(Duration::from_secs(2))
        .expect("the app still answers pane requests during a requester read");
    assert_eq!(pane_reply["result"]["pane"]["pane_id"], pane);
    assert!(pane_reply["result"]["pane"]
        .get("password_requests")
        .is_none());
    let (fast, request_id) = open_one(&fixture, &pane, "wait", "fast");
    let reply = ws.request(&call(
        "fast",
        "password_request.decline",
        json!({"request_id": request_id}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&fast, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
        "declined"
    );
    assert!(
        !slow.join("opened-0").exists(),
        "slow judgment completed while held"
    );

    fs::remove_file(probe.join("hold")).unwrap();
    let opened = helper_reply(&slow, "opened-0", ASK_TIMEOUT);
    assert_eq!(opened["result"]["type"], "password_request_opened");
    let reply = ws.request(&call(
        "slow",
        "password_request.decline",
        json!({"request_id": opened["result"]["request_id"]}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&slow, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
        "declined"
    );
}

#[test]
fn a_caller_under_a_shared_daemon_in_a_pane_is_refused() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let dir = fixture.launch(&pane, "daemon", 1, "daemon");
    let reply = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
    assert_eq!(reply["error"]["code"], "password_request_unplaced");
    assert!(fixture.get(&pane).get("password_requests").is_none());
}

#[test]
fn invalid_utf8_password_frames_log_a_fixed_message() {
    use tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame,
    };

    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_LOG", "trace")]);
    let log = server_log_path(&fixture.server().config_home);
    for (i, fragmented) in [false, true].into_iter().enumerate() {
        let mut ws = fixture.ws();
        let prefix = format!(
            r#"{{"id":"invalid","method":"password_request.answer","params":{{"request_id":"pr_fixture","password":"fixture-{}"#,
            std::process::id()
        );
        let mut payload = prefix.into_bytes();
        if fragmented {
            ws.websocket
                .send(Message::Frame(Frame::message(
                    std::mem::take(&mut payload),
                    OpCode::Data(Data::Text),
                    false,
                )))
                .unwrap();
        }
        payload.push(0xff);
        ws.websocket
            .send(Message::Frame(Frame::message(
                payload,
                OpCode::Data(if fragmented {
                    Data::Continue
                } else {
                    Data::Text
                }),
                true,
            )))
            .unwrap();
        let warning = wait_for(ASK_TIMEOUT, || {
            fs::read_to_string(&log)
                .ok()?
                .lines()
                .filter(|line| line.contains("websocket api connection failed"))
                .nth(i)
                .map(str::to_owned)
        });
        assert!(
            warning.ends_with("err=websocket message contains invalid UTF-8"),
            "{warning}"
        );
    }
}

#[test]
fn ordinary_bad_requests_keep_parser_details_on_both_transports() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let mut ws = fixture.ws();
    for (request, detail) in [
        (
            r#"{"id":"bad","method":"pane.get","params":{"pane_id":42}}"#,
            "invalid type: integer `42`, expected a string",
        ),
        (
            r#"{"id":"bad","method":"pane.get","params":{"pane_id":}}"#,
            "expected value at line",
        ),
        (
            r#"{"id":42,"method":"pane.get","params":{"pane_id":"pane"}}"#,
            "invalid type: integer `42`, expected a string",
        ),
    ] {
        for reply in [
            unix_request(&fixture.server().socket_path, request),
            ws.request(request),
        ] {
            assert_eq!(reply["error"]["code"], "invalid_request");
            assert!(
                reply["error"]["message"].as_str().unwrap().contains(detail),
                "{reply}"
            );
        }
    }
}

#[test]
fn password_envelope_errors_keep_fixed_diagnostics_on_both_transports() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let mut ws = fixture.ws();
    let marker = format!("test-{}", std::process::id());
    for request in [
        format!(
            r#"{{"id":"bad","method":"password_request.answer","params":{{"password":"{marker}"}}"#
        ),
        format!(
            r#"{{"id":"bad","method":"pane.get","method":"password_request.answer","params":{{"password":"{marker}"}}}}"#
        ),
        format!(r#"{{"id":"bad","method":false,"params":{{"password":"{marker}"}}}}"#),
    ] {
        for reply in [
            unix_request(&fixture.server().socket_path, &request),
            ws.request(&request),
        ] {
            assert_eq!(reply["error"]["code"], "invalid_request");
            assert_eq!(
                reply["error"]["message"],
                "invalid request: invalid envelope"
            );
        }
    }
}

#[test]
fn password_limit_counts_utf8_bytes() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (dir, request_id) = open_one(&fixture, &pane, "wait", "byte-limit");
    let mut ws = fixture.ws();
    let limit = format!("{}🍀", "x".repeat(996));
    let answer = |password: &str| {
        call(
            "answer",
            "password_request.answer",
            json!({
                "request_id": request_id, "password": password,
            }),
        )
    };
    let refused = ws.request(&answer(&format!("{limit}x")));
    assert_eq!(refused["error"]["code"], "invalid_params");
    assert_eq!(fixture.get(&pane)["password_requests"][0]["id"], request_id);
    assert_eq!(ws.request(&answer(&limit))["result"]["type"], "ok");
    let ended = helper_reply(&dir, "ended-0", Duration::from_secs(2));
    assert_eq!(ended["result"]["outcome"], "answered");
    assert!(ended["result"]["password"] == limit);
}

#[test]
fn open_read_and_end_publish_without_changing_pane_status() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let before = fixture.get(&pane);
    assert!(before.get("password_requests").is_none());
    let mut subscriber = fixture.ws();
    let sub = call(
        "sub",
        "events.subscribe",
        json!({
            "live_only": true,
            "subscriptions": [
                {"type": "pane.updated"},
                {"type": "pane.agent_status_changed", "pane_id": pane},
            ]
        }),
    );
    assert_eq!(
        subscriber.request(&sub)["result"]["type"],
        "subscription_started"
    );
    let (dir, request_id) = open_one(&fixture, &pane, "wide", "asker");
    assert_eq!(
        fs::read_to_string(dir.join("opened-0")).unwrap(),
        format!(
            r#"{{"id":"ask","result":{{"type":"password_request_opened","request_id":"{request_id}","seconds":600}}}}"#
        )
    );
    let mut ws = fixture.ws();
    let pong = ws.request(&call("ping", "ping", json!({})));
    assert_eq!(pong["result"]["capabilities"]["password_requests"], true);

    let current = fixture.get(&pane);
    let requests = &current["password_requests"];
    assert_eq!(requests[0]["id"], request_id);
    assert_eq!(requests[0]["checked"], false);
    assert_eq!(requests[0]["unknown"], json!(["caller"]));
    assert!(requests[0].get("secret").is_none());
    assert_eq!(requests[0]["prompt"], "Fixture\\n\\u{202e}prompt");
    assert_eq!(requests[0]["command_cut"], true);
    let command = requests[0]["command"].as_str().unwrap();
    assert!(command.starts_with(r"helper\n\u{202e}"));
    assert_eq!(command.len(), 4096);
    assert_eq!(
        requests[0]["ends_at"].as_u64().unwrap() - requests[0]["asked_at"].as_u64().unwrap(),
        600
    );
    assert_eq!(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(request_id.strip_prefix("pr_").unwrap())
            .unwrap()
            .len(),
        12
    );
    let snapshot = fixture.local("session.snapshot", json!({}));
    let snapshot_pane = snapshot["result"]["snapshot"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pane_id"] == pane)
        .unwrap();
    assert_eq!(snapshot_pane["password_requests"], *requests);

    let next_update = |subscriber: &mut WsClient, requests: &Value| {
        wait_for_event_matching(
            &mut |timeout| subscriber.read_json(timeout),
            "pane_updated",
            ASK_TIMEOUT,
            |event| {
                event["data"]["pane"]["pane_id"] == pane
                    && &event["data"]["pane"]["password_requests"] == requests
            },
        )["data"]["pane"]
            .clone()
    };
    let next_status = |subscriber: &mut WsClient, requests: &Value| {
        wait_for_event_matching(
            &mut |timeout| subscriber.read_json(timeout),
            "pane.agent_status_changed",
            ASK_TIMEOUT,
            |event| {
                event["data"]["pane_id"] == pane && &event["data"]["password_requests"] == requests
            },
        )["data"]
            .clone()
    };
    let unchanged = |projection: &Value| {
        for field in [
            "agent_status",
            "agent_status_changed_at",
            "completion_seq",
            "state_labels",
        ] {
            assert_eq!(projection[field], before[field], "changed {field}");
        }
    };
    unchanged(&current);
    unchanged(&next_update(&mut subscriber, requests));
    unchanged(&next_status(&mut subscriber, requests));

    let mark = call(
        "read",
        "password_request.mark_read",
        json!({"request_id": request_id}),
    );
    assert_eq!(ws.request(&mark)["result"]["type"], "ok");
    let read = fixture.get(&pane)["password_requests"].clone();
    assert_eq!(read[0]["read"], true);
    unchanged(&next_update(&mut subscriber, &read));
    unchanged(&next_status(&mut subscriber, &read));
    assert_eq!(ws.request(&mark)["result"]["type"], "ok");
    assert!(subscriber
        .try_read_json(Duration::from_millis(350))
        .is_none());

    let declined = ws.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": request_id}),
    ));
    assert_eq!(declined["result"]["type"], "ok");
    let ended = helper_reply(&dir, "ended-0", Duration::from_secs(2));
    assert_eq!(ended["result"]["outcome"], "declined");
    assert_eq!(ended["result"]["request_id"], request_id);
    assert!(ended["result"].get("password").is_none());
    assert_eq!(
        fs::read_to_string(dir.join("ended-0")).unwrap(),
        format!(
            r#"{{"id":"ask","result":{{"type":"password_request_ended","request_id":"{request_id}","outcome":"declined"}}}}"#
        )
    );
    let record = record_entries(&mut ws);
    let mut expected = read[0].clone();
    let fields = expected.as_object_mut().unwrap();
    fields.remove("read");
    fields.remove("ends_at");
    fields.insert("ended_at".into(), record[0]["ended_at"].clone());
    fields.insert("pane_id".into(), json!(pane));
    fields.insert("outcome".into(), json!("declined"));
    fields.insert("by".into(), json!({"tier": "managing"}));
    assert_eq!(record, [expected]);
    assert!(record[0]["ended_at"].as_u64().unwrap() >= read[0]["asked_at"].as_u64().unwrap());
    unchanged(&next_update(&mut subscriber, &Value::Null));
    unchanged(&next_status(&mut subscriber, &Value::Null));
    assert!(fixture.get(&pane).get("password_requests").is_none());
}

#[test]
fn a_limited_answer_races_a_managing_answer_and_only_one_password_is_delivered() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (dir, request_id) = open_one(&fixture, &pane, "wait", "race");
    let mut managing = fixture.ws();
    let (_, token) = minted_credential(&managing.request(&mint_request("mint", "linked browser")));
    let mut limited = WsClient::connect(fixture.server().ws_addr, &token);
    let first = format!("test-{}-first", std::process::id());
    let second = format!("test-{}-second", std::process::id());
    let first_call = call(
        "one",
        "password_request.answer",
        json!({"request_id": request_id, "password": first}),
    );
    let second_call = call(
        "two",
        "password_request.answer",
        json!({"request_id": request_id, "password": second}),
    );
    let barrier = std::sync::Barrier::new(2);
    let (one, two) = thread::scope(|scope| {
        let one = scope.spawn(|| {
            barrier.wait();
            managing.request(&first_call)
        });
        barrier.wait();
        let two = limited.request(&second_call);
        (one.join().unwrap(), two)
    });
    let (winner, winner_by) = if one["result"]["type"] == "ok" {
        assert_eq!(two["error"]["code"], "password_request_closed");
        (first, json!({"tier": "managing"}))
    } else {
        assert_eq!(one["error"]["code"], "password_request_closed");
        assert_eq!(two["result"]["type"], "ok");
        (
            second,
            json!({"tier": "limited", "label": "linked browser"}),
        )
    };
    let ended = helper_reply(&dir, "ended-0", Duration::from_secs(2));
    assert_eq!(ended["result"]["outcome"], "answered");
    assert!(ended["result"]["password"] == winner);
    wait_for(Duration::from_secs(2), || {
        dir.join("closed-0").exists().then_some(())
    });
    assert!(fixture.get(&pane).get("password_requests").is_none());
    let entries = record_entries(&mut limited);
    let raced = entries
        .iter()
        .find(|entry| entry["id"] == request_id)
        .unwrap();
    assert_eq!(raced["outcome"], "answered");
    assert_eq!(raced["by"], winner_by);

    let (dir, request_id) = open_one(&fixture, &pane, "wait", "limited");
    let reply = limited.request(&call(
        "limited-answer",
        "password_request.answer",
        json!({"request_id": request_id, "password": format!("fixture-{}", std::process::id())}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&dir, "ended-0", Duration::from_secs(2))["result"]["outcome"],
        "answered"
    );

    let (dir, request_id) = open_one(&fixture, &pane, "wait", "decline");
    let reply = limited.request(&call(
        "limited",
        "password_request.decline",
        json!({"request_id": request_id}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&dir, "ended-0", Duration::from_secs(2))["result"]["outcome"],
        "declined"
    );
    let entries = record_entries(&mut limited);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["outcome"], "declined");
    assert_eq!(entries[1]["outcome"], "answered");
    for entry in &entries[..2] {
        assert_eq!(
            entry["by"],
            json!({"tier": "limited", "label": "linked browser"})
        );
    }
    assert_eq!(entries[1]["with"], "typed");

    let (_, token) =
        minted_credential(&managing.request(&call("mint", "credential.mint", json!({}))));
    let mut unlabeled = WsClient::connect(fixture.server().ws_addr, &token);
    let (_, request_id) = open_one(&fixture, &pane, "wait", "unlabeled");
    let reply = unlabeled.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": request_id}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    let entries = record_entries(&mut unlabeled);
    assert_eq!(entries[0]["id"], request_id);
    assert_eq!(entries[0]["by"], json!({"tier": "limited"}));
}

#[test]
fn request_record_is_readable_with_both_credential_tiers() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let mut managing = fixture.ws();
    let (_, token) = minted_credential(&managing.request(&mint_request("mint", "linked browser")));
    let mut limited = WsClient::connect(fixture.server().ws_addr, &token);
    let list = call("list", "password_request.record", json!({}));
    for client in [&mut managing, &mut limited] {
        assert_eq!(
            client.request(&list),
            json!({"id": "list", "result": {"type": "password_request_record", "entries": []}})
        );
        for params in [
            json!({"limit": 0}),
            json!({"limit": 201}),
            json!({"limit": "1"}),
            json!({"before": "broken"}),
        ] {
            let invalid = client.request(&call("invalid", "password_request.record", params));
            assert_eq!(invalid["error"]["code"], "invalid_params");
        }
    }
}

#[test]
fn request_record_reports_a_generation_that_cannot_be_read() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    fs::create_dir(fixture.record_path()).unwrap();
    let response = fixture
        .ws()
        .request(&call("record", "password_request.record", json!({})));
    assert_eq!(response["error"]["code"], "internal_error");
}

#[test]
fn request_record_pages_through_rotation_and_skips_unreadable_lines() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let current = fixture.record_path();
    let older = current.with_extension("log.1");
    let line = |n, pane| {
        json!({
            "id": format!("pr_{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([n; 12])),
            "pane_id": pane, "asks": "other", "checked": false, "unknown": ["caller"],
            "requester": {"program": "fixture", "system": false}, "prompt": "fixture",
            "asked_at": 1, "ended_at": 2, "outcome": "expired",
        })
    };
    let lost = line(1, "w1:p1");
    let second = line(2, "w1:p1");
    let other = line(3, "w1:p2");
    let mut anchor = line(4, "w1:p1");
    anchor["outcome"] = json!("future_outcome");
    anchor["with"] = json!("future_source");
    anchor["asks"] = json!("future_prompt_kind");
    anchor["by"] = json!({"tier": "future_tier", "label": "future device"});
    let partial = line(5, "w1:p1");
    fs::write(&older, format!("{lost}\n")).unwrap();
    fs::write(
        &current,
        format!("{second}\n{{bad\n{other}\n{anchor}\n{partial}"),
    )
    .unwrap();

    let mut ws = fixture.ws();
    let mut list = |params| ws.request(&call("page", "password_request.record", params));
    let first = list(json!({"pane_id": "w1:p1", "limit": 1}));
    assert_eq!(first["result"]["entries"], json!([anchor]));
    let next = first["result"]["next"].as_str().unwrap();
    let across = list(json!({"pane_id": "w1:p1", "limit": 2, "before": next}));
    assert_eq!(across["result"]["entries"], json!([second, lost]));
    assert!(across["result"].get("next").is_none());

    fs::rename(&current, &older).unwrap();
    fs::write(&current, format!("{}\n", line(6, "w1:p1"))).unwrap();
    let after = list(json!({"pane_id": "w1:p1", "limit": 1, "before": next}));
    assert_eq!(after["result"]["entries"], json!([second]));
    assert!(after["result"].get("next").is_none());

    fs::rename(&current, &older).unwrap();
    fs::write(&current, format!("{}\n", line(7, "w1:p1"))).unwrap();
    let after = list(json!({"pane_id": "w1:p1", "before": next}));
    assert_eq!(after["result"]["entries"], json!([]));
    assert!(after["result"].get("next").is_none());
}

#[test]
fn request_record_omits_passwords_and_lengths_from_both_generations() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let dir = fixture.launch(&pane, "wait", 2, "record-passwords");
    let current = fixture.record_path();
    let older = current.with_extension("log.1");
    let mut ws = fixture.ws();
    let prefix = format!("record-marker-{}-", std::process::id());
    let opened = ["opened-0", "opened-1"].map(|name| helper_reply(&dir, name, ASK_TIMEOUT));

    for (index, suffix) in ["a", "longer-throwaway-word"].into_iter().enumerate() {
        let request_id = &opened[index]["result"]["request_id"];
        let password = format!("{prefix}{suffix}");
        let answer = ws.request(&call(
            "answer",
            "password_request.answer",
            json!({
                "request_id": request_id, "password": password,
            }),
        ));
        assert_eq!(answer["result"]["type"], "ok");
        let ended = helper_reply(&dir, &format!("ended-{index}"), Duration::from_secs(2));
        assert!(ended["result"]["password"] == password);
        let entries = record_entries(&mut ws);
        assert_eq!(entries.len(), index + 1);
        assert_eq!(&entries[0]["id"], request_id);
        assert_eq!(entries[0]["with"], "typed");
        assert_eq!(entries[0]["by"], json!({"tier": "managing"}));
        if index == 0 {
            fs::rename(&current, &older).unwrap();
        }
    }

    let read_line = |path: &Path| {
        let content = fs::read_to_string(path).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(!content.contains(&prefix));
        let mut entry: Value = serde_json::from_str(&content).unwrap();
        let fields = entry.as_object_mut().unwrap();
        for field in ["id", "asked_at", "ended_at"] {
            assert!(fields.remove(field).is_some());
        }
        entry
    };
    assert_eq!(read_line(&current), read_line(&older));
    // The same scan finds a marker if either record contains it.
    for path in [&older, &current] {
        let marker = format!("{prefix}control");
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{}", json!({"password": marker})).unwrap();
        assert!(files_contain(path.parent().unwrap(), prefix.as_bytes()));
        assert!(fs::read_to_string(path).unwrap().contains(&prefix));
    }
}

#[test]
fn request_record_write_failure_leaves_answers_working_and_warns_once() {
    use std::os::unix::fs::PermissionsExt as _;

    struct RestorePermissions<'a>(&'a Path, fs::Permissions);

    impl Drop for RestorePermissions<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, self.1.clone());
        }
    }

    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let dir = fixture.launch(&pane, "wait", 2, "read-only-record");
    let opened = ["opened-0", "opened-1"].map(|name| helper_reply(&dir, name, ASK_TIMEOUT));
    let command_marker = "password_requests::ask_child";
    assert!(fixture.get(&pane)["password_requests"][0]["command"]
        .as_str()
        .is_some_and(|command| command.contains(command_marker)));
    let current = fixture.record_path();
    let data = current.parent().unwrap();
    let permissions = RestorePermissions(data, fs::metadata(data).unwrap().permissions());
    let mut ws = fixture.ws();
    if unsafe { libc::geteuid() } == 0 {
        // Root can still create a file in a read-only mode directory.
        fs::create_dir(&current).unwrap();
    } else {
        fs::set_permissions(data, fs::Permissions::from_mode(0o500)).unwrap();
    }
    for (index, reply) in opened.iter().enumerate() {
        let request_id = &reply["result"]["request_id"];
        let password = format!("write-failure-{}-{index}", std::process::id());
        let answer = ws.request(&call(
            "answer",
            "password_request.answer",
            json!({
                "request_id": request_id, "password": password,
            }),
        ));
        assert_eq!(answer["result"]["type"], "ok");
        let ended = helper_reply(&dir, &format!("ended-{index}"), Duration::from_secs(2));
        assert!(ended["result"]["password"] == password);
    }
    let record = ws.request(&call("record", "password_request.record", json!({})));
    if current.is_dir() {
        assert_eq!(record["error"]["code"], "internal_error");
    } else {
        assert_eq!(record["result"]["entries"], json!([]));
    }
    drop(permissions);
    if current.is_dir() {
        fs::remove_dir(&current).unwrap();
    }
    let (_, request_id) = open_one(&fixture, &pane, "wait", "record-restored");
    let reply = ws.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": request_id}),
    ));
    assert_eq!(reply["result"]["type"], "ok");
    let restored = record_entries(&mut ws);
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0]["id"], request_id);
    let log = fs::read_to_string(server_log_path(&fixture.server().config_home)).unwrap();
    let warnings: Vec<_> = log
        .lines()
        .filter(|line| line.contains("could not write password request record"))
        .collect();
    assert_eq!(warnings.len(), 1);
    assert!(!warnings[0].contains(command_marker));
    assert!(!warnings[0].contains("write-failure-"));
}

#[test]
fn answer_metadata_checks_the_wire_and_records_the_client_source() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (dir, request_id) = open_one(&fixture, &pane, "wait", "answer-source");
    let mut ws = fixture.ws();
    let marker = format!("fixture-{}", std::process::id());
    let answer = |fields: Value| {
        let mut params = json!({"request_id": request_id, "password": marker});
        params
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        call("answer", "password_request.answer", params)
    };
    for fields in [
        json!({"with": "grace"}),
        json!({"with": null}),
        json!({"with": {"kept": null}}),
        json!({"with": {"typed": null}}),
        json!({"grace": "true"}),
        json!({"grace": null}),
        json!({"grace": true}),
    ] {
        assert_eq!(
            ws.request(&answer(fields))["error"]["code"],
            "invalid_params"
        );
        assert_eq!(fixture.get(&pane)["password_requests"][0]["id"], request_id);
    }
    let kept =
        answer(json!({"with": "kept", "grace": false})).replace(r#""kept""#, r#""k\u0065pt""#);
    assert_eq!(ws.request(&kept)["result"]["type"], "ok");
    let ended = helper_reply(&dir, "ended-0", ASK_TIMEOUT);
    assert!(ended["result"]["password"] == marker);
    let entry = &record_entries(&mut ws)[0];
    assert_eq!(entry["with"], "kept");
    assert_eq!(entry["by"]["tier"], "managing");
    for field in ["keep", "opened_grace", "grace_of"] {
        assert!(entry.get(field).is_none());
    }
}

#[test]
fn password_request_transport_and_invalid_password_refusals_are_safe() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_LOG", "trace")]);
    let pane = fixture.pane();
    let (dir, request_id) = open_one(&fixture, &pane, "wait", "answer");
    let mut ws = fixture.ws();
    let marker = format!("test-marker-{}-🍀\"\\", std::process::id());
    let mut subscriber = fixture.ws();
    let sub = call(
        "sub",
        "events.subscribe",
        json!({"live_only": true, "subscriptions": [
            {"type": "pane.updated"},
            {"type": "pane.agent_status_changed", "pane_id": pane},
        ]}),
    );
    assert_eq!(
        subscriber.request(&sub)["result"]["type"],
        "subscription_started"
    );
    assert_eq!(
        ws.request(&call(
            "ws-ask",
            "password_request.ask",
            json!({"prompt": "fixture"})
        ))["error"]["code"],
        "unsupported_transport"
    );
    assert_eq!(
        fixture.local(
            "password_request.decline",
            json!({"request_id": request_id})
        )["error"]["code"],
        "unsupported_transport"
    );
    let assert_no_marker = |value: &Value| {
        assert!(!value
            .to_string()
            .contains(marker.split('🍀').next().unwrap()));
    };
    let refused = fixture.local(
        "password_request.answer",
        json!({"request_id": request_id, "password": marker}),
    );
    assert_eq!(refused["error"]["code"], "unsupported_transport");
    assert_no_marker(&refused);
    for invalid in [
        json!(""),
        json!(format!("{marker}{}", "x".repeat(1000))),
        json!(format!("{marker}\0")),
        json!(format!("{marker}\r")),
        json!(format!("{marker}\n")),
        json!({"wrong_type": marker}),
    ] {
        let refused = ws.request(&call(
            "invalid",
            "password_request.answer",
            json!({"request_id": request_id, "password": invalid}),
        ));
        assert_eq!(refused["error"]["code"], "invalid_params");
        assert_no_marker(&refused);
        assert_eq!(fixture.get(&pane)["password_requests"][0]["id"], request_id);
    }
    let mut malformed = call(
        "malformed",
        "password_request.answer",
        json!({"request_id": request_id, "password": marker}),
    );
    malformed.pop();
    let refused = ws.request(&malformed);
    assert_eq!(refused["error"]["code"], "invalid_request");
    assert_no_marker(&refused);

    // The response is the only helper message containing the password. Use
    // an explicit Unicode escape here to exercise the password decoder.
    let escaped = call(
        "answer",
        "password_request.answer",
        json!({"request_id": request_id, "password": marker}),
    )
    .replace('🍀', "\\ud83c\\udf40");
    assert_eq!(ws.request(&escaped)["result"]["type"], "ok");
    assert!(helper_reply(&dir, "ended-0", Duration::from_secs(2))["result"]["password"] == marker);
    for kind in ["pane_updated", "pane.agent_status_changed"] {
        let event = wait_for_event_matching(
            &mut |timeout| subscriber.read_json(timeout),
            kind,
            ASK_TIMEOUT,
            |event| {
                assert_no_marker(event);
                true
            },
        );
        assert_no_marker(&event);
    }
    let refused = ws.request(&escaped);
    assert_eq!(refused["error"]["code"], "password_request_closed");
    assert_no_marker(&refused);

    let log = server_log_path(&fixture.server().config_home);
    let data = log.parent().unwrap();
    let saved = data.join("session.json");
    wait_for(ASK_TIMEOUT, || saved.exists().then_some(()));
    let prefix = marker.split('🍀').next().unwrap();
    assert!(!files_contain(
        &fixture.server().config_home,
        prefix.as_bytes()
    ));
    assert!(!files_contain(
        &fixture.server().base.join("runtime"),
        prefix.as_bytes()
    ));
    assert!(!files_contain(
        &fixture.server().base.join("home"),
        prefix.as_bytes()
    ));
    // A positive control for exactly the same scan through the server log.
    assert_eq!(
        ws.request(&call(prefix, "ping", json!({})))["result"]["type"],
        "pong"
    );
    assert!(wait_for_log_contains(&log, prefix, ASK_TIMEOUT));
    assert!(files_contain(
        &fixture.server().config_home,
        prefix.as_bytes()
    ));
}

fn files_contain(dir: &Path, bytes: &[u8]) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files_contain(&entry.path(), bytes)
        } else if kind.is_file() {
            fs::read(entry.path())
                .is_ok_and(|data| data.windows(bytes.len()).any(|part| part == bytes))
        } else {
            false
        }
    })
}

#[test]
fn requests_end_when_the_connection_or_caller_closes() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (dir, disconnected) = open_one(&fixture, &pane, "disconnect", "disconnect");
    fs::write(dir.join("release"), b"").unwrap();
    wait_for(Duration::from_secs(2), || {
        fixture
            .get(&pane)
            .get("password_requests")
            .is_none()
            .then_some(())
    });
    fs::write(dir.join("finished"), b"").unwrap();
    wait_for(Duration::from_secs(2), || {
        dir.join("alive-after-disconnect").exists().then_some(())
    });

    let (dir, request_id) = open_one(&fixture, &pane, "exit", "exit");
    fs::write(dir.join("release"), b"").unwrap();
    let ended = helper_reply(&dir, "ended-0", Duration::from_secs(2));
    assert_eq!(ended["result"]["outcome"], "command_ended");
    let answer = fixture.ws().request(&call(
        "late",
        "password_request.answer",
        json!({
            "request_id": request_id, "password": format!("test-{}", std::process::id()),
        }),
    ));
    assert_eq!(answer["error"]["code"], "password_request_closed");
    assert!(ended["result"].get("password").is_none());
    let entries = record_entries(&mut fixture.ws());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["id"], request_id);
    assert_eq!(entries[1]["id"], disconnected);
    for entry in entries {
        assert_eq!(entry["outcome"], "command_ended");
        assert!(entry.get("by").is_none());
        assert!(entry.get("with").is_none());
    }
}

#[test]
fn requests_expire_and_the_seventeenth_open_is_refused() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_TEST_PASSWORD_REQUEST_SECS", "2")]);
    let pane = fixture.pane();
    let dir = fixture.launch(&pane, "wait", 17, "capacity");
    let busy = helper_reply(&dir, "opened-16", ASK_TIMEOUT);
    assert_eq!(busy["error"]["code"], "password_request_busy");
    let requests = fixture.get(&pane)["password_requests"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(requests.len(), 16);
    for (index, request) in requests.iter().enumerate() {
        let opened = helper_reply(&dir, &format!("opened-{index}"), ASK_TIMEOUT);
        assert_eq!(request["id"], opened["result"]["request_id"]);
        assert_eq!(opened["result"]["seconds"], 2);
    }
    for index in 0..16 {
        let ended = helper_reply(&dir, &format!("ended-{index}"), Duration::from_secs(4));
        assert_eq!(ended["result"]["outcome"], "expired");
    }
    assert!(fixture.get(&pane).get("password_requests").is_none());
    let entries = record_entries(&mut fixture.ws());
    assert_eq!(entries.len(), 16);
    for entry in entries {
        assert_eq!(entry["outcome"], "expired");
        assert!(entry.get("by").is_none());
        assert!(requests.iter().any(|request| request["id"] == entry["id"]));
    }
}

#[test]
fn requests_follow_the_terminal_through_a_move_and_end_when_it_closes() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (dir, request_id) = open_one(&fixture, &pane, "detached", "move");
    let moved = fixture.local(
        "pane.move",
        json!({
            "pane_id": pane,
            "destination": {"type": "new_workspace"},
        }),
    );
    let after = &moved["result"]["move_result"]["pane"];
    assert_ne!(after["pane_id"], pane);
    assert_eq!(after["password_requests"][0]["id"], request_id, "{moved}");
    let label = "renamed after moving";
    let renamed = fixture.local(
        "pane.rename",
        json!({"pane_id": after["pane_id"], "label": label}),
    );
    assert_eq!(renamed["result"]["pane"]["label"], label);
    let reported = fixture.local("pane.report_agent", json!({
        "pane_id": after["pane_id"], "source": "record-fixture", "agent": "codex", "state": "working",
    }));
    assert_eq!(reported["result"]["type"], "ok", "{reported}");
    assert_eq!(
        fixture.get(after["pane_id"].as_str().unwrap())["agent"],
        "codex"
    );
    let closed = fixture.local("pane.close", json!({"pane_id": after["pane_id"]}));
    assert_eq!(closed["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&dir, "ended-0", Duration::from_secs(2))["result"]["outcome"],
        "command_ended"
    );
    let mut ws = fixture.ws();
    let entries = wait_for(ASK_TIMEOUT, || {
        let entries = record_entries(&mut ws);
        (!entries.is_empty()).then_some(entries)
    });
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], request_id);
    assert_eq!(entries[0]["pane_id"], after["pane_id"]);
    assert_eq!(entries[0]["pane_label"], label);
    assert_eq!(entries[0]["agent"], "codex");
    assert_eq!(entries[0]["outcome"], "command_ended");
}

#[test]
fn server_stop_ends_the_held_request_and_the_saved_session_has_no_request() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let plugin = fixture.server().base.join("plugin");
    fs::create_dir(&plugin).unwrap();
    let hooks = plugin.join("hooks.jsonl");
    let command = format!(
        r#"printf '%s\n' "$HERDR_PLUGIN_EVENT_JSON" >> '{}'"#,
        hooks.display()
    );
    fs::write(
        plugin.join("herdr-plugin.toml"),
        format!(
            r#"id = "test.request-events"
name = "Status hook fixture"
version = "0.1.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos"]

[[events]]
on = "pane.agent_status_changed"
command = ["/bin/sh", "-c", {}]
"#,
            json!(command)
        ),
    )
    .unwrap();
    let linked = fixture.local("plugin.link", json!({"path": plugin, "enabled": true}));
    assert_eq!(linked["result"]["type"], "plugin_linked", "{linked}");
    let (dir, id) = open_one(&fixture, &pane, "detached", "shutdown");
    assert!(!hooks.exists());
    let data = server_log_path(&fixture.server().config_home);
    let session = data.parent().unwrap().join("session.json");
    let label = "save with a request open";
    let renamed = fixture.local("pane.rename", json!({"pane_id": pane, "label": label}));
    assert_eq!(renamed["result"]["pane"]["label"], label);
    let first_save = wait_for(Duration::from_secs(12), || {
        let bytes = fs::read(&session).ok()?;
        bytes
            .windows(label.len())
            .any(|part| part == label.as_bytes())
            .then_some(bytes)
    });
    let hook = wait_for(ASK_TIMEOUT, || {
        fs::read_to_string(&hooks)
            .ok()
            .filter(|source| !source.is_empty())
    });
    assert_eq!(hook.lines().count(), 1);
    assert!(hook.contains(label));
    assert!(!hook.contains(&id));
    assert!(!hook.contains("password_requests"));
    assert!(!first_save
        .windows(id.len())
        .any(|part| part == id.as_bytes()));
    assert!(!first_save
        .windows(b"password_requests".len())
        .any(|part| part == b"password_requests"));
    let stopped = fixture.local("server.stop", json!({}));
    assert_eq!(stopped["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&dir, "ended-0", Duration::from_secs(2))["result"]["outcome"],
        "server_ended"
    );
    assert_eq!(fs::read_to_string(hooks).unwrap().lines().count(), 1);
    wait_for(ASK_TIMEOUT, || {
        (!fixture.server().socket_path.exists()).then_some(())
    });
    let record = fs::read_to_string(fixture.record_path()).unwrap();
    let entries: Vec<Value> = record
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], id);
    assert_eq!(entries[0]["outcome"], "server_ended");
    assert_eq!(entries[0]["pane_label"], label);
}

#[test]
fn handoff_ends_the_held_request_and_the_replacement_has_no_request() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (dir, id) = open_one(&fixture, &pane, "detached", "handoff");
    let mut handoff = JsonLineReader::connect(&fixture.server().socket_path);
    handoff.send_line(&call("handoff", "server.live_handoff", json!({})));
    assert_eq!(
        helper_reply(&dir, "ended-0", Duration::from_secs(2))["result"]["outcome"],
        "server_ended"
    );
    let reply = handoff.read_json_line(Duration::from_secs(15));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    wait_for_socket(&fixture.server().socket_path, ASK_TIMEOUT);
    let imported = fixture.get(&pane);
    assert_eq!(imported["pane_id"], pane);
    assert!(imported.get("password_requests").is_none());
    let record = fixture.local("password_request.record", json!({}));
    let entries = record["result"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], id);
    assert_eq!(entries[0]["outcome"], "server_ended");
    assert_eq!(
        fixture.local("server.stop", json!({}))["result"]["type"],
        "ok"
    );
}
