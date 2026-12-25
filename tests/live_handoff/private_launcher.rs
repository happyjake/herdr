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
                let mut stream =
                    UnixStream::connect(self.socket.with_file_name("s-client.sock")).unwrap();
                assert_eq!(
                    client_shell_handshake(&mut stream, 1, 80, 24).unwrap().1,
                    None
                );
                loop {
                    let (tag, bytes) = support::read_server_message(&mut stream).unwrap();
                    if tag != support::SERVER_MESSAGE_ENDPOINT_CONTROL {
                        continue;
                    }
                    let ((kind, text), _): ((String, String), _) =
                        bincode::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
                    if kind == "shell.snapshot.v1" {
                        let snapshot: Value = serde_json::from_str(&text).unwrap();
                        let boot = snapshot["boot_id"].as_str().unwrap().to_owned();
                        break Connection::Desk {
                            stream,
                            boot,
                            commands: snapshot["commands"].clone(),
                            screen: Screen::default(),
                        };
                    }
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
    let first = good.reply();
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
