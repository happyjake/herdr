use super::*;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

#[derive(Clone, Copy, Debug)]
enum Lane {
    Local,
    WebSocket,
    Desk,
}

enum Connection {
    Local(UnixStream),
    WebSocket(WebSocket<TcpStream>),
    Desk {
        stream: UnixStream,
        boot: String,
        commands: Value,
        screen: Screen,
    },
}

#[derive(Default)]
struct Screen {
    width: usize,
    cells: Vec<String>,
}

impl Screen {
    fn apply(&mut self, tag: u32, bytes: &[u8]) {
        // Decode the cell portion of the negotiated generation-one surface.
        type Cell = (String, u32, u32, u16, bool, Option<u32>);
        if tag == support::SERVER_MESSAGE_PANE_SURFACE {
            let ((_, _, _, cells, width), _): ((String, u64, u64, Vec<Cell>, u16), _) =
                bincode::decode_from_slice(bytes, bincode::config::standard()).unwrap();
            self.width = usize::from(width);
            self.cells = cells.into_iter().map(|cell| cell.0).collect();
        } else if tag == support::SERVER_MESSAGE_PANE_SURFACE_PATCH {
            type Row = (u16, u16, Vec<Cell>);
            let ((_, _, _, _, rows), _): ((String, u64, u64, u64, Vec<Row>), _) =
                bincode::decode_from_slice(bytes, bincode::config::standard()).unwrap();
            for (x, y, cells) in rows {
                let offset = usize::from(y) * self.width + usize::from(x);
                for (i, cell) in cells.into_iter().enumerate() {
                    self.cells[offset + i] = cell.0;
                }
            }
        }
    }
}

struct Fixture {
    server: SpawnedHerdr,
    home: PathBuf,
    socket: PathBuf,
    ws: SocketAddr,
    pane: Value,
}

impl Fixture {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!(
            "slow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        Self::new_at(home)
    }

    fn new_at(home: PathBuf) -> Self {
        fs::create_dir(&home).unwrap();
        let launcher = home.join("launcher");
        fs::write(
            &launcher,
            r#"#!/bin/sh
if [ "$1" = plan ]; then cat >/dev/null; fi
touch "$HOME/run-$$"
sleep 3
touch "$HOME/done-$$"
case "$1" in
plan) echo '{"argv":["/bin/cat"],"env":{},"stays":[]}' ;;
rigs) echo '{"version":1,"rigs":[]}' ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = home.join("r");
        let socket = runtime.join("s");
        let port = unused_local_port();
        let config = format!(
            "{}\n[private_panes]\nlauncher={launcher:?}\n",
            websocket_config(port, "test-launch")
        );
        let h = home.to_str().unwrap();
        let server = spawn_server_with_config_and_env(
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
        let pane = request(
            &socket,
            json!({"id":"create","method":"workspace.create","params":{"cwd":home,"focus":true}}),
        )["result"]["root_pane"]["pane_id"]
            .clone();
        assert!(pane.is_string());
        Self {
            server,
            home,
            socket,
            ws: ([127, 0, 0, 1], port).into(),
            pane,
        }
    }

    fn connect(&self, lane: Lane) -> Connection {
        match lane {
            Lane::Local => Connection::Local(UnixStream::connect(&self.socket).unwrap()),
            Lane::WebSocket => {
                Connection::WebSocket(private_pane::device(self.ws, "test-launch", true))
            }
            Lane::Desk => {
                let (stream, snapshot) = self.desk_snapshot();
                Connection::Desk {
                    stream,
                    boot: snapshot["boot_id"].as_str().unwrap().to_owned(),
                    commands: snapshot["commands"].clone(),
                    screen: Screen::default(),
                }
            }
        }
    }

    fn desk_snapshot(&self) -> (UnixStream, Value) {
        let socket = self.socket.with_file_name("s-client.sock");
        wait_for_socket(&socket, Duration::from_secs(5));
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            client_shell_handshake(&mut stream, 1, 80, 24).unwrap().1,
            None
        );
        loop {
            let (tag, bytes) = support::read_server_message(&mut stream).unwrap();
            if tag == support::SERVER_MESSAGE_ENDPOINT_CONTROL {
                let ((kind, text), _): ((String, String), _) =
                    bincode::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
                if kind == "shell.snapshot.v1" {
                    return (stream, serde_json::from_str(&text).unwrap());
                }
            }
        }
    }

    fn start(&self, lane: Lane, method: &str) -> Connection {
        let params = if method == "pane.spawn_private" {
            json!({"cwd":self.home,"key":"test"})
        } else {
            json!({})
        };
        let mut conn = self.connect(lane);
        conn.send(method, params);
        conn
    }

    fn markers(&self, prefix: &str) -> usize {
        self.home
            .read_dir()
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
            .count()
    }

    fn wait_for_runs(&self, count: usize) {
        assert!(support::wait_until(
            Duration::from_secs(5),
            Duration::from_millis(5),
            || self.markers("run-") >= count
        ));
    }

    fn input_to_output(&self, mut probe: Connection, lane: Lane, n: usize) -> Duration {
        let command = format!("printf '%s%s\\n' responsive -{n}");
        let marker = format!("responsive-{n}");
        let start = Instant::now();
        if matches!(lane, Lane::Desk) {
            probe.send("pane.focus", json!({"pane_id":self.pane}));
            assert!(probe.reply().get("result").is_some());
            let Connection::Desk { stream, screen, .. } = &mut probe else {
                unreachable!()
            };
            // Native TextCommit input and the rendered full surface on this desk connection.
            frame(
                stream,
                (
                    13u32,
                    &self.pane.as_str().unwrap(),
                    vec![(1u32, format!("{command}\r"))],
                ),
            );
            loop {
                let (tag, bytes) = support::read_server_message(stream).unwrap();
                screen.apply(tag, &bytes);
                if screen.cells.concat().contains(&marker) {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "desk did not render {marker}"
                );
            }
        } else {
            probe.send(
                "pane.send_input",
                json!({"pane_id":self.pane,"text":command,"keys":["Enter"]}),
            );
            let sent = probe.reply();
            assert!(sent.get("result").is_some(), "{sent}");
            assert!(support::wait_until(
                Duration::from_secs(5),
                Duration::from_millis(2),
                || {
                    if matches!(lane, Lane::Local) {
                        probe = self.connect(lane)
                    }
                    probe.send("pane.read", json!({"pane_id":self.pane,"source":"recent"}));
                    probe.reply()["result"]["read"]["text"]
                        .as_str()
                        .is_some_and(|s| s.contains(&marker))
                }
            ));
        }
        start.elapsed()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !try_request(
            &self.socket,
            json!({"id":"stop","method":"server.stop","params":{}}),
        )
        .is_ok_and(|reply| reply.get("result").is_some())
        {
            support::stop_spawned_herdr(&mut *self.server.child);
        }
        let _ = self.server.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn frame(stream: &mut UnixStream, message: impl bincode::Encode) {
    let bytes = bincode::encode_to_vec(message, bincode::config::standard()).unwrap();
    stream
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
}

impl Connection {
    fn send(&mut self, method: &str, params: Value) {
        let request = json!({"id":"request","method":method,"params":params}).to_string();
        match self {
            Self::Local(s) => writeln!(s, "{request}").unwrap(),
            Self::WebSocket(s) => s.send(Message::text(request)).unwrap(),
            Self::Desk { stream, boot, .. } => frame(stream, (15u32, boot.as_str(), request)),
        }
    }
    fn reply(&mut self) -> Value {
        match self {
            Self::Local(s) => {
                serde_json::from_str(&BufReader::new(s).lines().next().unwrap().unwrap()).unwrap()
            }
            Self::WebSocket(ws) => {
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
            }
            Self::Desk { stream, screen, .. } => loop {
                let (tag, bytes) = support::read_server_message(stream).unwrap();
                screen.apply(tag, &bytes);
                if tag == 18 {
                    let ((_, id, end, data), _): ((String, String, bool, Vec<u8>), _) =
                        bincode::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
                    assert!(end && id == "request");
                    break serde_json::from_slice(&data).unwrap();
                }
            },
        }
    }
}

#[test]
fn desk_renders_input_in_a_private_pane() {
    let f = Fixture::new();
    let started = f.start(Lane::WebSocket, "pane.spawn_private").reply();
    let pane = started["result"]["pane_id"].as_str().unwrap();
    let config=format!("{}\n[private_panes]\nlauncher={:?}\n[[keys.command]]\nkey='prefix+alt+g'\ntype='popup'\ncommand='exec /bin/cat'\n",websocket_config(f.ws.port(),"test-launch"),f.home.join("launcher"));
    write_config_everywhere(&f.home, &config);
    assert_ok(request(
        &f.socket,
        json!({"id":"reload","method":"server.reload_config","params":{}}),
    ));
    let mut desk = f.connect(Lane::Desk);
    desk.send("pane.focus", json!({"pane_id":pane}));
    assert!(desk.reply().get("result").is_some());
    let Connection::Desk { commands, .. } = &desk else {
        unreachable!()
    };
    let popup = json!({"command_id":commands[0]["command_id"].as_str().unwrap()});
    desk.send("command.invoke", popup.clone());
    assert_eq!(desk.reply()["error"]["code"], "private_pane");
    assert_ok(request(
        &f.socket,
        json!({"id":"popup","method":"command.invoke","params":popup}),
    ));
    assert_ok(request(
        &f.socket,
        json!({"id":"close","method":"popup.close","params":{}}),
    ));
    let Connection::Desk {
        mut stream,
        mut screen,
        ..
    } = desk
    else {
        unreachable!()
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let marker = "private-surface-input";
    frame(
        &mut stream,
        (13u32, pane, vec![(1u32, format!("{marker}\r"))]),
    );
    let until = Instant::now() + Duration::from_secs(5);
    while !screen.cells.concat().contains(marker) {
        assert!(Instant::now() < until, "desk did not draw the private pane");
        let (tag, bytes) = support::read_server_message(&mut stream).unwrap();
        screen.apply(tag, &bytes);
    }
}

#[test]
fn private_groups_end_before_their_launch_or_pane_finishes() {
    let fixture = Fixture::new();
    let survived = fixture.home.join("survived");
    let helper = "(trap '' HUP; : > ready; sleep 0.6; : > survived) </dev/null >/dev/null 2>&1 &\nwhile [ ! -f ready ]; do sleep 0.01; done";
    for (method, response, status) in [
        ("server.private_rigs", json!({"version":1,"rigs":[]}), 0),
        ("pane.spawn_private", json!({"reason":"failed"}), 3),
        (
            "pane.spawn_private",
            json!({"argv":["/bin/cat"],"stays":[],"env":{}}),
            0,
        ),
    ] {
        fs::write(
            fixture.home.join("launcher"),
            format!(
                "#!/bin/sh\ncd \"$HOME\" || exit 1\n{helper}\necho '{response}'\nexit {status}\n"
            ),
        )
        .unwrap();
        let reply = fixture.start(Lane::WebSocket, method).reply();
        if let Some(id) = reply["result"]["pane_id"].as_str() {
            assert_ok(ask(
                &fixture,
                json!({"id":"close","method":"pane.close","params":{"pane_id":id}}),
            ));
        } else if status == 3 {
            assert_eq!(reply["error"]["code"], "private_rig_not_ready");
        } else {
            assert_eq!(reply["result"]["type"], "private_rigs");
        }
        thread::sleep(Duration::from_millis(800));
        assert!(
            !survived.exists(),
            "{method} left a helper after exit {status}"
        );
        fs::remove_file(fixture.home.join("ready")).unwrap();
    }
}

#[test]
fn private_close_does_not_run_the_ordinary_session_shutdown() {
    let fixture = Fixture::new();
    let reply = fixture.start(Lane::WebSocket, "pane.spawn_private").reply();
    let pane = &reply["result"]["pane_id"];
    assert!(pane.is_string());
    assert_ok(ask(
        &fixture,
        json!({"id":"close","method":"pane.close","params":{"pane_id":pane}}),
    ));
    let log = fixture.home.join("herdr-dev/herdr-server.log");
    assert!(!fs::read_to_string(&log)
        .unwrap()
        .contains("pane session terminated"));
    assert_ok(ask(
        &fixture,
        json!({"id":"close","method":"pane.close","params":{"pane_id":fixture.pane}}),
    ));
    assert!(fs::read_to_string(log)
        .unwrap()
        .contains("pane session terminated"));
}

#[test]
fn private_session_ends_jobs_in_other_process_groups() {
    let f = Fixture::new();
    for close in [false, true] {
        let body = "set -m; (trap '' HUP; sleep 1.2; : > survived) </dev/null >/dev/null 2>&1 & child=$!; echo \"$$ $child\" > jobs; echo ready; read line";
        let pane = spawn_fixture_private(&f, &f.home, json!(["/bin/sh", "-c", body]));
        private_pane::wait_for_text(f.ws, "test-launch", pane.as_str().unwrap(), "ready");
        let jobs = fs::read_to_string(f.home.join("jobs")).unwrap();
        let ids: Vec<_> = jobs
            .split_whitespace()
            .map(|id| id.parse::<i32>().unwrap())
            .collect();
        assert_eq!(unsafe { libc::getsid(ids[1]) }, ids[0]);
        assert_ne!(unsafe { libc::getpgid(ids[1]) }, ids[0]);
        if close {
            assert_ok(ask(
                &f,
                json!({"id":"close","method":"pane.close","params":{"pane_id":pane}}),
            ));
        } else {
            assert_ok(ask(
                &f,
                json!({"id":"exit","method":"pane.send_keys","params":{"pane_id":pane,"keys":["Enter"]}}),
            ));
        }
        thread::sleep(Duration::from_millis(1400));
        assert!(
            !f.home.join("survived").exists(),
            "separate job group survived"
        );
    }
}

/// Asks as a device that sees private panes. The local socket does not.
fn ask(f: &Fixture, request: Value) -> Value {
    let mut ws = private_pane::device(f.ws, "test-launch", true);
    let method = request["method"].as_str().unwrap();
    private_pane::device_call(&mut ws, method, request["params"].clone())
}

fn spawn_fixture_private(f: &Fixture, cwd: &Path, argv: Value) -> Value {
    let plan = json!({"argv":argv,"env":{},"stays":[]});
    fs::write(
        f.home.join("launcher"),
        format!("#!/bin/sh\ncat >/dev/null\ncat <<'PLAN'\n{plan}\nPLAN\n"),
    )
    .unwrap();
    let response = ask(
        &f,
        json!({"id":"spawn","method":"pane.spawn_private","params":{"key":"rig","cwd":cwd}}),
    );
    let pane = &response["result"]["pane_id"];
    assert!(pane.is_string(), "{response}");
    pane.clone()
}

#[test]
fn private_pane_refuses_agent_start() {
    let f = Fixture::new();
    let reply = f.start(Lane::WebSocket, "pane.spawn_private").reply();
    let pane = reply["result"]["pane_id"].as_str().unwrap();
    let reply = ask(
        &f,
        json!({"id":"start","method":"agent.start","params":{"name":"fixture","kind":"pi","pane_id":pane}}),
    );
    assert_eq!(reply["error"]["code"], "private_pane", "{reply}");
}

#[test]
fn private_exit_during_handoff_retires_only_the_finished_instance() {
    check_private_leader_exit(ExitDuring::FirstHandoff);
}

#[test]
fn reaped_imported_leader_retires_uploads_and_waits_for_its_session_to_empty() {
    check_private_leader_exit(ExitDuring::LaterHandoff);
}

#[test]
fn imported_leader_exit_with_an_open_pty_retires_its_pane() {
    check_private_leader_exit(ExitDuring::ImportedSession);
}

#[test]
fn handoff_retires_uploads_when_the_exiting_leader_removed_its_directory() {
    check_private_leader_exit(ExitDuring::DirectoryRemoved);
}

#[test]
fn stopped_observer_leaves_the_folder_for_cold_start_without_restoring_the_pane() {
    check_private_leader_exit(ExitDuring::ColdRestart);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitDuring {
    FirstHandoff,
    LaterHandoff,
    ImportedSession,
    DirectoryRemoved,
    ColdRestart,
}

fn check_private_leader_exit(phase: ExitDuring) {
    let mut f = Fixture::new_at(std::env::temp_dir().join(format!(
        "q{:x}{}",
        std::process::id(),
        phase as u8
    )));
    let already_imported = matches!(
        phase,
        ExitDuring::LaterHandoff | ExitDuring::ImportedSession | ExitDuring::ColdRestart
    );
    let job = if already_imported {
        "set -m; (trap '' HUP; : > job-ready; for i in $(seq 1 800); do [ -f release-job ] && break; [ -d \"$HOME\" ] || exit; sleep 0.05; done; : > job-finished) </dev/null & while [ ! -f job-ready ]; do sleep 0.02; done;"
    } else {
        ""
    };
    let cleanup = if phase == ExitDuring::DirectoryRemoved {
        "rm \"$TMPDIR/leader\" && rmdir \"$TMPDIR\""
    } else {
        ":"
    };
    let body = format!("{job} echo \"$TMPDIR\" > folder; echo $$ > leader-pid; while [ ! -f finish ]; do sleep 0.02; done; {cleanup}");
    let pane = spawn_fixture_private(&f, &f.home, json!(["/bin/sh", "-c", body]));
    assert!(support::wait_until(
        Duration::from_secs(5),
        Duration::from_millis(10),
        || f.home.join("leader-pid").is_file()
    ));
    let upload = ask(
        &f,
        json!({"id":"upload","method":"attachment.create","params":{"for_pane":pane,"name":"fixture","bytes_b64":"eA=="}}),
    );
    let path = PathBuf::from(upload["result"]["path"].as_str().unwrap());
    let folder = PathBuf::from(fs::read_to_string(f.home.join("folder")).unwrap().trim());
    let survivor = spawn_fixture_private(&f, &f.home, json!(["/bin/cat"]));
    if already_imported {
        assert_ok(request(
            &f.socket,
            json!({"id":"first","method":"server.live_handoff","params":{}}),
        ));
        wait_for_api(&f.socket, Duration::from_secs(10));
    }
    let mut api = test_websocket(f.ws, true);
    api.send("pane.get", json!({"pane_id":pane}));
    let pane_info = api.reply()["result"]["pane"].clone();
    assert_eq!(pane_info["pane_id"], pane);
    api.send(
        "attachment.begin",
        json!({"for_pane":pane,"name":"partial","size":1}),
    );
    let partial = api.reply()["result"]["upload_id"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(api);
    if phase == ExitDuring::ImportedSession {
        let mut exits = subscribe_to_lifecycle(&f, &["pane.exited"]);
        fs::write(f.home.join("finish"), b"").unwrap();
        assert!(
            support::wait_until(Duration::from_secs(3), Duration::from_millis(20), || ask(
                &f,
                json!({"id":"get","method":"pane.get","params":{"pane_id":pane}})
            )["error"]["code"]
                == "pane_not_found"),
            "the imported pane waited on the job's PTY"
        );
        let event = exits.reply();
        assert_eq!(event["event"], "pane_exited");
        assert_eq!(event["data"]["pane_id"], pane);
    } else {
        let importer = f.home.join("import");
        fs::write(&importer, format!("#!/bin/sh\necho $$ > \"$HOME/import-pid\"\ntouch \"$HOME/finish\"\npid=$(cat \"$HOME/leader-pid\")\nfor i in $(seq 1 120); do kill -0 \"$pid\" 2>/dev/null || break; sleep 0.02; done\nexec '{}' \"$@\"\n", env!("CARGO_BIN_EXE_herdr").replace('\'', "'\\''"))).unwrap();
        fs::set_permissions(&importer, fs::Permissions::from_mode(0o700)).unwrap();
        let response = request(
            &f.socket,
            json!({"id":"upgrade","method":"server.live_handoff","params":{"import_exe":importer}}),
        );
        assert_ok(response);
        wait_for_api(&f.socket, Duration::from_secs(10));
    }
    for id in [&f.pane, &survivor] {
        assert!(ask(
            &f,
            json!({"id":"get","method":"pane.get","params":{"pane_id":id}})
        )["result"]["pane"]
            .is_object());
    }
    assert_eq!(
        ask(
            &f,
            json!({"id":"gone","method":"pane.get","params":{"pane_id":pane}})
        )["error"]["code"],
        "pane_not_found"
    );
    let mut cleanup_events = None;
    if already_imported {
        assert!(
            !path.exists(),
            "retired upload was still visible after handoff"
        );
        assert!(
            folder.is_dir(),
            "the surviving job still owns the directory"
        );
        if phase == ExitDuring::ColdRestart {
            assert_retired_views(&f, &pane_info, &partial);
            let mut closes = subscribe_to_lifecycle(&f, &["pane.closed"]);
            let mut api = test_websocket(f.ws, true);
            api.send("pane.close", json!({"pane_id":survivor}));
            assert_ok(api.reply());
            let closed = closes.reply();
            assert_eq!(closed["event"], "pane_closed");
            assert_eq!(closed["data"]["pane_id"], survivor);
            drop((closes, api));
            let owner: i32 = fs::read_to_string(f.home.join("import-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_ok(request(
                &f.socket,
                json!({"id":"stop","method":"server.stop","params":{}}),
            ));
            assert!(support::wait_until(
                Duration::from_secs(4),
                Duration::from_millis(20),
                || unsafe { libc::kill(owner, 0) } != 0
            ));
            assert!(folder.is_dir());
            assert!(!f.home.join("job-finished").exists());
            let h = f.home.to_str().unwrap();
            f.server = spawn_server_process(
                &f.home,
                &f.home.join("r"),
                &f.socket,
                &[
                    ("HOME", h),
                    ("TMPDIR", h),
                    ("PATH", "/usr/bin:/bin"),
                    ("XDG_STATE_HOME", h),
                    ("XDG_DATA_HOME", h),
                    ("XDG_CACHE_HOME", h),
                ],
            );
            wait_for_api(&f.socket, Duration::from_secs(10));
            assert_retired_views(&f, &pane_info, &partial);
            assert!(folder.is_dir());
            cleanup_events = Some(subscribe_to_lifecycle(
                &f,
                &[
                    "pane.exited",
                    "pane.closed",
                    "pane.created",
                    "pane.updated",
                    "tab.closed",
                    "workspace.closed",
                    "workspace.updated",
                    "workspace.created",
                ],
            ));
        }
        if phase == ExitDuring::LaterHandoff {
            assert_ok(ask(
                &f,
                json!({"id":"close-survivor","method":"pane.close","params":{"pane_id":survivor}}),
            ));
            let exporter: i32 = fs::read_to_string(f.home.join("import-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_ok(request(
                &f.socket,
                json!({"id":"transfer-cleanup","method":"server.live_handoff","params":{}}),
            ));
            wait_for_api(&f.socket, Duration::from_secs(10));
            assert!(support::wait_until(
                Duration::from_secs(5),
                Duration::from_millis(20),
                || unsafe { libc::kill(exporter, 0) } != 0
            ));
            assert!(folder.is_dir());
        }
        fs::write(f.home.join("release-job"), b"").unwrap();
        assert!(support::wait_until(
            Duration::from_secs(3),
            Duration::from_millis(10),
            || f.home.join("job-finished").exists()
        ));
    }
    assert!(support::wait_until(
        Duration::from_secs(if already_imported { 12 } else { 3 }),
        Duration::from_millis(10),
        || !folder.exists() && !path.exists()
    ));
    if let Some(mut events) = cleanup_events {
        let marker = request(
            &f.socket,
            json!({"id":"marker","method":"workspace.create","params":{"cwd":f.home}}),
        );
        let ordinary = marker["result"]["workspace"]["workspace_id"]
            .as_str()
            .unwrap();
        loop {
            let event = events.reply();
            assert_no_retired_ids(&event, &pane_info);
            if event["event"] == "workspace_created"
                && event["data"]["workspace"]["workspace_id"] == ordinary
            {
                break;
            }
        }
    }
    assert_ok(request(
        &f.socket,
        json!({"id":"stop","method":"server.stop","params":{}}),
    ));
    assert!(support::wait_until(
        Duration::from_secs(5),
        Duration::from_millis(10),
        || !f.socket.exists()
    ));
}

fn subscribe_to_lifecycle(f: &Fixture, kinds: &[&str]) -> Connection {
    let mut ws = test_websocket(f.ws, true);
    let subscriptions: Vec<_> = kinds.iter().map(|kind| json!({"type":kind})).collect();
    ws.send(
        "events.subscribe",
        json!({"live_only":true,"subscriptions":subscriptions}),
    );
    assert_eq!(ws.reply()["result"]["type"], "subscription_started");
    ws
}

fn assert_no_retired_ids(value: &Value, pane: &Value) {
    let text = value.to_string();
    for key in [
        "workspace_id",
        "tab_id",
        "pane_id",
        "terminal_id",
        "private_instance",
    ] {
        assert!(
            !text.contains(pane[key].as_str().unwrap()),
            "retired {key} in {value}"
        );
    }
}

fn assert_retired_views(f: &Fixture, pane: &Value, upload: &str) {
    let (_, desk) = f.desk_snapshot();
    assert!(desk["workspaces"].is_array());
    assert_no_retired_ids(&desk, pane);
    let check = |call: &mut dyn FnMut(&str, Value) -> Value| {
        let ids = [
            "workspace_id",
            "tab_id",
            "pane_id",
            "terminal_id",
            "private_instance",
        ]
        .map(|key| pane[key].as_str().unwrap());
        for method in [
            "workspace.list",
            "tab.list",
            "pane.list",
            "session.snapshot",
        ] {
            let reply = call(method, json!({}));
            assert!(reply["result"].is_object(), "{method}: {reply}");
            assert_no_retired_ids(&reply["result"], pane);
        }
        for (method, params, code) in [
            (
                "workspace.get",
                json!({"workspace_id":ids[0]}),
                "workspace_not_found",
            ),
            ("tab.get", json!({"tab_id":ids[1]}), "tab_not_found"),
            ("pane.get", json!({"pane_id":ids[2]}), "pane_not_found"),
            (
                "pane.read",
                json!({"pane_id":ids[3],"source":"recent"}),
                "pane_not_found",
            ),
            (
                "attachment.create",
                json!({"for_pane":ids[2],"name":"late","bytes_b64":"eA=="}),
                "pane_not_found",
            ),
            (
                "attachment.begin",
                json!({"for_pane":ids[2],"name":"late","size":1}),
                "pane_not_found",
            ),
            (
                "attachment.append",
                json!({"upload_id":upload,"offset":0,"bytes_b64":"eA=="}),
                "attachment_unknown_upload",
            ),
            (
                "attachment.commit",
                json!({"upload_id":upload,"size":1}),
                "attachment_unknown_upload",
            ),
        ] {
            let reply = call(method, params);
            assert_eq!(reply["error"]["code"], code, "{method}: {reply}");
        }
    };
    check(&mut |method, params| {
        request(
            &f.socket,
            json!({"id":"local","method":method,"params":params}),
        )
    });
    for opted_in in [false, true] {
        let mut ws = test_websocket(f.ws, opted_in);
        check(&mut |method, params| {
            ws.send(method, params);
            ws.reply()
        });
    }
}

fn test_websocket(addr: SocketAddr, opted_in: bool) -> Connection {
    Connection::WebSocket(private_pane::device(addr, "test-launch", opted_in))
}

#[test]
fn private_leader_exit_ends_the_remaining_group() {
    let fixture = Fixture::new();
    let body =
        "trap '' HUP; (sleep 0.8; : > survived) </dev/null >/dev/null 2>&1 & echo ready; read line";
    let plan = json!({"argv":["/bin/sh","-c",body],"env":{},"stays":[]});
    fs::write(
        fixture.home.join("launcher"),
        format!("#!/bin/sh\ncat >/dev/null\ncat <<'PLAN'\n{plan}\nPLAN\n"),
    )
    .unwrap();
    let reply = fixture.start(Lane::WebSocket, "pane.spawn_private").reply();
    let pane = reply["result"]["pane_id"].as_str().unwrap();
    private_pane::wait_for_text(fixture.ws, "test-launch", pane, "ready");
    assert_ok(ask(
        &fixture,
        json!({"id":"exit","method":"pane.send_keys","params":{"pane_id":pane,"keys":["Enter"]}}),
    ));
    thread::sleep(Duration::from_millis(1100));
    assert!(
        !fixture.home.join("survived").exists(),
        "pane helper survived its leader"
    );
}

#[test]
fn slow_private_inventory_allows_input_reads_and_events_on_one_websocket() {
    let fixture = Fixture::new();
    let mut connection = fixture.connect(Lane::WebSocket);
    connection.send(
        "events.subscribe",
        json!({"live_only":true,"subscriptions":[{"type":"workspace.created"}]}),
    );
    assert!(connection.reply().get("result").is_some());
    connection.send("server.private_rigs", json!({}));
    fixture.wait_for_runs(1);
    connection.send(
        "pane.send_input",
        json!({"pane_id":fixture.pane,"text":"printf '%s%s\\n' live -output","keys":["Enter"]}),
    );
    connection.send(
        "workspace.create",
        json!({"cwd":fixture.home,"focus":false}),
    );
    let mut saw_output = false;
    let mut saw_event = false;
    while !(saw_output && saw_event) {
        connection.send(
            "pane.read",
            json!({"pane_id":fixture.pane,"source":"recent"}),
        );
        loop {
            let frame = connection.reply();
            assert_ne!(frame["result"]["type"], "private_rigs", "inventory finished before ordinary traffic: output={saw_output}, event={saw_event}");
            if frame["event"] == "workspace_created" {
                saw_event = true;
            }
            if let Some(text) = frame["result"]["read"]["text"].as_str() {
                saw_output |= text.contains("live-output");
                break;
            }
        }
    }
    while connection.reply()["result"]["type"] != "private_rigs" {}
}

#[test]
fn slow_private_launcher_keeps_ordinary_input_and_output_responsive() {
    let f = Fixture::new();
    f.input_to_output(f.connect(Lane::Local), Lane::Local, 0);
    let mut runs = Vec::new();
    for lane in [Lane::WebSocket, Lane::Desk] {
        for method in ["server.private_rigs", "pane.spawn_private"] {
            let probe = f.connect(lane);
            let mut conn = f.start(lane, method);
            let n = runs.len() + 1;
            f.wait_for_runs(n);
            runs.push((lane, method, f.input_to_output(probe, lane, n)));
            assert_eq!(
                f.markers("done-"),
                n - 1,
                "launcher finished before the ordinary output arrived: {runs:?}"
            );
            let reply = conn.reply();
            assert!(reply.get("result").is_some(), "{reply}");
        }
    }
    eprintln!("private launcher input-to-output timings: {runs:?}");
    assert!(
        runs.iter()
            .all(|(_, _, elapsed)| *elapsed <= Duration::from_millis(200)),
        "{runs:?}"
    );
}

#[test]
fn private_plans_are_bounded_and_cancelled_on_disconnect_or_reconfiguration() {
    let f = Fixture::new();
    let mut requests = Vec::new();
    for (index, lane) in [Lane::Desk, Lane::WebSocket, Lane::Desk, Lane::WebSocket]
        .into_iter()
        .enumerate()
    {
        requests.push(f.start(lane, "pane.spawn_private"));
        f.wait_for_runs(index + 1);
    }
    let refused = f.start(Lane::WebSocket, "pane.spawn_private").reply();
    assert_eq!(refused["error"]["code"], "private_unavailable");
    assert_eq!(f.markers("done-"), 0);
    // Leave TCP open after a WebSocket Close behind a queued request.
    let mut closing_ws = None;
    for conn in requests {
        if let Connection::WebSocket(mut ws) = conn {
            ws.send(Message::text(
                json!({"id":"queued","method":"pane.list","params":{}}).to_string(),
            ))
            .unwrap();
            ws.close(None).unwrap();
            closing_ws = Some(ws);
        }
    }
    assert!(support::wait_until(
        Duration::from_secs(5),
        Duration::from_millis(10),
        || f.markers("done-") == 4
    ));
    // A successful later plan lets the disconnected requests finish dispatching.
    let mut good = f.start(Lane::WebSocket, "pane.spawn_private");
    f.wait_for_runs(5);
    good.send("pane.list", json!({}));
    let before = good.reply();
    assert!(before["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|pane| pane["private"] != true));
    let first = good.reply();
    good.send("pane.list", json!({}));
    let list = good.reply();
    assert!(list["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["pane_id"] == first["result"]["pane_id"]));
    drop(closing_ws);
    let good = first;
    assert_eq!(good["result"]["type"], "private_pane_spawned", "{good}");
    for (i, lane) in [Lane::WebSocket, Lane::WebSocket, Lane::Desk]
        .into_iter()
        .enumerate()
    {
        let mut pending = f.start(lane, "pane.spawn_private");
        f.wait_for_runs(6 + i);
        let enabled = format!(
            "{}\n[private_panes]\nlauncher={:?}\n",
            websocket_config(f.ws.port(), "test-launch"),
            f.home.join("launcher")
        );
        let other = f.home.join("other-launcher");
        fs::copy(f.home.join("launcher"), &other).unwrap();
        let changed = if i == 1 {
            format!(
                "{}\n[private_panes]\nlauncher={other:?}\n",
                websocket_config(f.ws.port(), "test-launch")
            )
        } else {
            websocket_config(f.ws.port(), "test-launch")
        };
        write_config_everywhere(&f.home, &changed);
        assert_ok(request(
            &f.socket,
            json!({"id":"disable","method":"server.reload_config","params":{}}),
        ));
        if i != 2 {
            assert_eq!(pending.reply()["error"]["code"], "private_unavailable");
        }
        write_config_everywhere(&f.home, &enabled);
        assert_ok(request(
            &f.socket,
            json!({"id":"enable","method":"server.reload_config","params":{}}),
        ));
        if i == 2 {
            assert_eq!(pending.reply()["error"]["code"], "private_unavailable");
        }
    }
    let mut inspector = f.connect(Lane::WebSocket);
    inspector.send("pane.list", json!({}));
    let panes = inspector.reply();
    assert_eq!(
        panes["result"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["private"] == true)
            .count(),
        1
    );
}
