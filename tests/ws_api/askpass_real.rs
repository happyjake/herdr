use std::os::unix::process::CommandExt as _;

use super::*;

struct RealPane {
    stop: StopServer,
    server: Option<Process>,
    fixture: Fixture,
    pane: String,
    ws_addr: SocketAddr,
}

impl RealPane {
    fn new() -> Self {
        let fixture = Fixture::new();
        let port = pick_free_port();
        let (server, socket) = server_with_config(
            &fixture,
            Path::new(env!("CARGO_BIN_EXE_herdr")),
            "ask",
            &websocket_section(port),
            &[("HERDR_LOG", Path::new("trace"))],
        );
        let stop = StopServer(socket);
        let ws_addr = SocketAddr::from(([127, 0, 0, 1], port));
        wait_for_ws_listener(ws_addr, Duration::from_secs(5));
        let pane = create_pane(&stop.0, &fixture.dir, json!({"PATH": "/usr/bin:/bin"}));
        Self {
            stop,
            server: Some(server),
            fixture,
            pane,
            ws_addr,
        }
    }

    fn local(&self, method: &str, params: Value) -> Value {
        api_call(&self.stop.0, method, params)
    }

    fn ws(&self) -> WsClient {
        WsClient::connect(self.ws_addr, TEST_TOKEN)
    }

    fn current(&self) -> Value {
        self.local("pane.get", json!({"pane_id": self.pane}))["pane"]["password_requests"].clone()
    }

    fn open(&self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let requests = self.current();
            if let Some(open) = requests.get(0) {
                assert_eq!(requests.as_array().unwrap().len(), 1);
                return open.clone();
            }
            assert!(
                Instant::now() < deadline,
                "the pane never asked: {}",
                self.command_stderr()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn answer(&self, request: &Value, password: &str) {
        let reply = self.ws().request(
            &json!({
                "id": "resolve", "method": "password_request.answer",
                "params": {"request_id": request["id"], "password": password},
            })
            .to_string(),
        );
        assert_eq!(reply["result"]["type"], "ok", "{reply}");
    }

    fn decline(&self, request: &Value) {
        let reply = self.ws().request(
            &json!({
                "id": "resolve", "method": "password_request.decline",
                "params": {"request_id": request["id"]},
            })
            .to_string(),
        );
        assert_eq!(reply["result"]["type"], "ok", "{reply}");
    }

    fn launch(&self, program: &str, args: &[String]) -> PaneCommand {
        let base = self.fixture.dir.join("command");
        fs::create_dir(&base).unwrap();
        fs::write(
            base.join("argv"),
            serde_json::to_vec(&(program, args)).unwrap(),
        )
        .unwrap();
        let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
        let command = format!(
            "set +m; FIXTURE_COMMAND={} {} --ignored --exact askpass::real::exec_pane_command; printf '%s\\n' \"$?\" > {base}/status; : > {base}/finished",
            quote(&base), quote(&std::env::current_exe().unwrap()), base = quote(&base),
        );
        pane_command(&self.stop.0, &self.pane, &command);
        let pid = base.join("pid");
        support::wait_for_file(&pid, Duration::from_secs(5));
        PaneCommand {
            pid: fs::read_to_string(pid).unwrap().trim().parse().unwrap(),
            base,
        }
    }

    fn launch_password(&self, tcp: &TcpListener) -> PaneCommand {
        self.launch_ssh_password("ssh", tcp)
    }

    fn launch_ssh_password(&self, program: &str, tcp: &TcpListener) -> PaneCommand {
        let mut args = ssh::ssh_options(tcp);
        args.extend(ssh::password_options().map(str::to_owned));
        args.extend(["fixture@127.0.0.1".into(), "true".into()]);
        self.launch(program, &args)
    }

    fn command_stderr(&self) -> String {
        fs::read_to_string(self.fixture.dir.join("command/stderr")).unwrap_or_default()
    }

    fn shutdown(&mut self) {
        assert_eq!(self.local("server.stop", json!({}))["type"], "ok");
        let output = self.server.take().unwrap().output();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

struct PaneCommand {
    pid: u32,
    base: PathBuf,
}

impl PaneCommand {
    fn status(&self) -> i32 {
        support::wait_for_file(&self.base.join("finished"), Duration::from_secs(5));
        fs::read_to_string(self.base.join("status"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn signal(&self, signal: libc::c_int) {
        assert!(self.pid > 1);
        // SAFETY: the pane launcher records its own PID before exec.
        assert_eq!(unsafe { libc::kill(self.pid as libc::pid_t, signal) }, 0);
    }

    fn helper_pid(&self) -> u32 {
        let output = Command::new("/bin/ps")
            .args(["-axo", "pid=,ppid="])
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let children: Vec<_> = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace().flat_map(str::parse::<u32>);
                let child = fields.next()?;
                (fields.next() == Some(self.pid)).then_some(child)
            })
            .collect();
        assert_eq!(children.len(), 1, "SSH was waiting for a single helper");
        children[0]
    }
}

fn live(pid: u32) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    output.status.success()
        && !String::from_utf8_lossy(&output.stdout)
            .trim_start()
            .starts_with('Z')
}

#[test]
#[ignore = "run as a child in a test pane"]
fn exec_pane_command() {
    let base = PathBuf::from(std::env::var_os("FIXTURE_COMMAND").unwrap());
    let (program, args): (String, Vec<String>) =
        serde_json::from_slice(&fs::read(base.join("argv")).unwrap()).unwrap();
    // SAFETY: the child starts a new session with no controlling terminal.
    assert!(unsafe { libc::setsid() } > 0);
    // Capture just the exec'd program and its helper. The pane shell can
    // report a signal exit on its own stderr.
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(fs::File::create(base.join("stdout")).unwrap())
        .stderr(fs::File::create(base.join("stderr")).unwrap());
    fs::write(base.join("pid.tmp"), std::process::id().to_string()).unwrap();
    fs::rename(base.join("pid.tmp"), base.join("pid")).unwrap();
    let error = command.exec();
    panic!("could not exec pane command: {error}");
}

fn assert_system_ssh(request: &Value) {
    assert_eq!(request["requester"]["program"], "ssh", "{request}");
    assert_eq!(request["requester"]["path"], "/usr/bin/ssh");
    assert_eq!(request["requester"]["system"], true);
}

fn assert_unchecked_system_ssh(request: &Value) {
    assert_system_ssh(request);
    assert_eq!(request["checked"], false, "{request}");
    assert_eq!(request["asks"], "other");
    let reasons = request["unknown"].as_array().unwrap();
    assert!(
        reasons.iter().any(|reason| reason == "options"),
        "{request}"
    );
    for field in ["account", "host", "key"] {
        assert!(request["requester"].get(field).is_none(), "{request}");
    }
    // Older system SSH executables can also lack the remote prompt marker.
    assert!(
        reasons
            .iter()
            .all(|reason| matches!(reason.as_str(), Some("options" | "mark"))),
        "{request}"
    );
}

fn wait_until_closed(pane: &RealPane, timeout: Duration) {
    let start = Instant::now();
    assert!(support::wait_until(
        timeout,
        Duration::from_millis(10),
        || pane.current().is_null()
    ));
    assert!(start.elapsed() < timeout);
}

fn contains(bytes: &[u8], marker: &str) -> bool {
    bytes
        .windows(marker.len())
        .any(|window| window == marker.as_bytes())
}

fn files_containing(dir: &Path, marker: &str) -> Vec<PathBuf> {
    let mut matches = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            matches.extend(files_containing(&entry.path(), marker));
        } else if kind.is_file() && contains(&fs::read(entry.path()).unwrap(), marker) {
            matches.push(entry.path());
        }
    }
    matches
}

#[test]
fn real_pane_ssh_authenticates_and_the_answer_stays_out_of_records() {
    let mut pane = RealPane::new();
    let tcp = ssh::loopback();
    let password = ssh::password();
    let mut subscriber = pane.ws();
    assert_eq!(subscriber.request(&json!({
        "id":"subscribe", "method":"events.subscribe", "params": {
            "live_only": true, "subscriptions": [
                {"type":"pane.updated"}, {"type":"pane.agent_status_changed", "pane_id":pane.pane}
            ]
        }
    }).to_string())["result"]["type"], "subscription_started");
    let command = pane.launch_password(&tcp);
    let remote = ssh::password_server(&pane.fixture, &tcp, &password);
    let request = pane.open();
    assert_unchecked_system_ssh(&request);
    assert_eq!(request["prompt"], "fixture@127.0.0.1's password: ");
    pane.answer(&request, &password);
    assert_eq!(command.status(), 0, "{}", pane.command_stderr());
    let remote = remote.output();
    assert!(remote.status.success());
    assert_eq!(remote.stdout, b"accepted\n");
    assert!(fs::read_to_string(command.base.join("stdout"))
        .unwrap()
        .lines()
        .any(|line| line == "logged in"));
    assert_eq!(pane.command_stderr(), format!("{WAITING}\n"));
    wait_until_closed(&pane, Duration::from_secs(2));

    let mut transitions = [false; 4];
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some(event) = subscriber.try_read_json(
        deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(300)),
    ) {
        assert!(
            !event.to_string().contains(&password),
            "a password appeared in a pane event"
        );
        let (kind, requests) = match event["event"].as_str() {
            Some("pane_updated") if event["data"]["pane"]["pane_id"] == pane.pane => {
                (0, &event["data"]["pane"]["password_requests"])
            }
            Some("pane.agent_status_changed") if event["data"]["pane_id"] == pane.pane => {
                (2, &event["data"]["password_requests"])
            }
            _ => continue,
        };
        if requests[0]["id"] == request["id"] {
            transitions[kind] = true;
        } else if transitions[kind] && requests.is_null() {
            transitions[kind + 1] = true;
        }
    }
    assert_eq!(transitions, [true; 4]);
    let rename = pane.local(
        "pane.rename",
        json!({"pane_id": pane.pane, "label":"save after authentication"}),
    );
    assert_eq!(rename["pane"]["label"], "save after authentication");
    pane.shutdown();
    let log = pane.stop.0.with_file_name("herdr-server.log");
    let saved = pane.stop.0.with_file_name("session.json");
    let record = pane.stop.0.with_file_name("password-requests.log");
    assert!(fs::read_to_string(&log).unwrap().contains("DEBUG"));
    assert!(fs::read_to_string(saved)
        .unwrap()
        .contains("save after authentication"));

    let recorded = fs::read_to_string(&record).unwrap();
    let mut lines = recorded.lines();
    let entry: Value = serde_json::from_str(lines.next().expect("one request record")).unwrap();
    assert!(lines.next().is_none(), "one line per request");
    assert_eq!(entry["id"], request["id"]);
    assert_eq!(entry["pane_id"], pane.pane);
    assert_eq!(entry["outcome"], "answered");

    // The fixture-wide search covers the request record and any rotated generation.
    let request_id = request["id"].as_str().unwrap();
    assert!(files_containing(&pane.fixture.dir, request_id).contains(&record));
    let leaks = || files_containing(&pane.fixture.dir, &password);
    assert!(leaks().is_empty(), "a password reached disk");
    writeln!(
        fs::OpenOptions::new().append(true).open(&log).unwrap(),
        "{password}"
    )
    .unwrap();
    assert_eq!(
        leaks(),
        [log],
        "the leak check missed a deliberate write to the server log"
    );
}

#[test]
fn real_pane_decline_ends_ssh_without_a_remote_password_attempt() {
    let pane = RealPane::new();
    assert_decline_ends_ssh(&pane, "ssh");
}

#[test]
fn real_pane_decline_ends_ssh_started_through_an_alias() {
    let pane = RealPane::new();
    let alias = pane.fixture.dir.join("fixture-client");
    symlink("/usr/bin/ssh", &alias).unwrap();
    pane_command(&pane.stop.0, &pane.pane, "export DISPLAY=herdr");
    assert_decline_ends_ssh(&pane, alias.to_str().unwrap());
}

fn assert_decline_ends_ssh(pane: &RealPane, program: &str) {
    let tcp = ssh::loopback();
    let command = pane.launch_ssh_password(program, &tcp);
    let remote = ssh::password_server(&pane.fixture, &tcp, &ssh::password());
    let request = pane.open();
    assert_system_ssh(&request);
    let began = Instant::now();
    pane.decline(&request);
    assert_ne!(command.status(), 0);
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(pane.command_stderr(), format!("{WAITING}\n{DECLINED}\n"));
    let result = remote.output();
    assert!(result.status.success());
    assert!(
        result.stdout.is_empty(),
        "the far server received a password attempt"
    );
    assert!(pane.current().is_null());
}

#[test]
fn real_pane_ssh_unlocks_a_key_and_authenticates_against_sshd() {
    let pane = RealPane::new();
    let tcp = ssh::loopback();
    let key = pane.fixture.dir.join("identity");
    let host = pane.fixture.dir.join("host");
    let passphrase = ssh::password();
    ssh::keygen(&pane.fixture, &key, &passphrase);
    ssh::keygen(&pane.fixture, &host, "");
    let account = Command::new("/usr/bin/id").arg("-un").output().unwrap();
    assert!(account.status.success());
    let user = String::from_utf8(account.stdout).unwrap();
    let mut args = ssh::ssh_options(&tcp);
    args.extend([
        "-o".into(),
        "PreferredAuthentications=publickey".into(),
        "-o".into(),
        "StrictHostKeyChecking=no".into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-i".into(),
        key.to_str().unwrap().to_owned(),
        "-N".into(),
        format!("{}@127.0.0.1", user.trim()),
    ]);
    let command = pane.launch("ssh", &args);
    let remote = ssh::passphrase_server(&pane.fixture, &tcp, &host, &key.with_extension("pub"));
    let request = pane.open();
    assert_unchecked_system_ssh(&request);
    assert_eq!(
        request["prompt"],
        format!("Enter passphrase for key '{}': ", key.display())
    );
    pane.answer(&request, &passphrase);
    assert!(wait_for_log_contains(
        &pane.fixture.dir.join("sshd.log"),
        "Accepted publickey for ",
        Duration::from_secs(5)
    ));
    command.signal(libc::SIGTERM);
    let _ = command.status();
    let _ = remote.output();
    assert_eq!(pane.command_stderr(), format!("{WAITING}\n"));
}

#[test]
fn stopping_the_pane_ssh_caller_closes_the_request_and_its_helper() {
    let pane = RealPane::new();
    let tcp = ssh::loopback();
    let command = pane.launch_password(&tcp);
    let remote = ssh::password_server(&pane.fixture, &tcp, &ssh::password());
    assert_system_ssh(&pane.open());
    let helper = command.helper_pid();
    assert!(live(helper));
    let began = Instant::now();
    command.signal(libc::SIGKILL);
    wait_until_closed(&pane, Duration::from_secs(2));
    let remaining = Duration::from_secs(2).saturating_sub(began.elapsed());
    assert!(support::wait_until(
        remaining,
        Duration::from_millis(10),
        || !live(helper)
    ));
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_ne!(command.status(), 0);
    assert!(remote.output().stdout.is_empty());
}

#[test]
fn stopping_the_real_server_ends_the_wait_and_prints_the_notice() {
    let mut pane = RealPane::new();
    let tcp = ssh::loopback();
    let command = pane.launch_password(&tcp);
    let remote = ssh::password_server(&pane.fixture, &tcp, &ssh::password());
    assert_system_ssh(&pane.open());
    let helper = command.helper_pid();
    pane.shutdown();
    assert!(support::wait_until(
        Duration::from_secs(2),
        Duration::from_millis(10),
        || !live(helper) && !live(command.pid)
    ));
    assert_eq!(pane.command_stderr(), format!("{WAITING}\n{UNAVAILABLE}\n"));
    assert!(remote.output().stdout.is_empty());
}

#[test]
fn real_helper_called_by_a_non_system_program_is_unchecked() {
    let pane = RealPane::new();
    let command = pane.launch(
        "/bin/bash",
        &[
            "-c".into(),
            "set -o pipefail; \"$SSH_ASKPASS\" 'Fixture password:' | /bin/cat".into(),
        ],
    );
    let request = pane.open();
    assert_eq!(request["checked"], false);
    assert_eq!(request["unknown"], json!(["program"]), "{request}");
    assert_eq!(request["requester"]["program"], "bash");
    assert_eq!(request["requester"]["system"], false);
    assert!(request["requester"].get("account").is_none());
    pane.decline(&request);
    assert_eq!(command.status(), 1);
    assert_eq!(
        pane.command_stderr(),
        format!(
            "herdr: waiting for a person to enter the password (up to 10 minutes)\n{DECLINED}\n"
        )
    );
    wait_until_closed(&pane, Duration::from_secs(2));
}
