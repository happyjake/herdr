//! Protocol equivalence between the Unix socket API and the WebSocket API.
//!
//! These tests run a real `herdr server` with the WebSocket listener bound on
//! localhost and drive the same requests over both transports, asserting the
//! payloads are identical modulo framing (JSON lines vs one JSON message per
//! text frame). Responses are compared as parsed JSON values so the assertion
//! is framing-independent. Handshake rejection and the off-by-default
//! behavior are covered here too; token validation unit tests live in
//! `src/api/websocket.rs`.
#![cfg(unix)]

pub mod support;

#[cfg(unix)]
#[path = "ws_api/askpass.rs"]
mod askpass;

#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use support::{
    cleanup_test_base, register_runtime_dir, register_spawned_herdr_pid,
    unregister_spawned_herdr_pid, wait_for_socket,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const TEST_TOKEN: &str = "ws-api-test-token";
const TEST_SERVER_NAME: &str = "ws-test-server";
const TEST_REACH: &str = "ws-test-host";
const TEST_SESSION_NAME: &str = "ws-test-session";
const TEST_WS_IDLE_PING_AFTER_MS: &str = "250";
const TEST_WS_IDLE_CLOSE_AFTER_MS: &str = "900";
/// How long a test waits for what has to come. Only a failure waits it out, so
/// it is long enough for a machine that is busy with other work.
const PATIENCE: Duration = Duration::from_secs(30);

/// Takes turns under `cargo test` only: nextest runs every test in a process of
/// its own, where .config/nextest.toml limits how many run at once.
fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn unique_test_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    PathBuf::from(format!("/tmp/hws-{}-{nanos}", std::process::id()))
}

/// Reserve a port by binding to an ephemeral one and releasing it. The tiny
/// window between release and the server's bind is an accepted test-only
/// race; nothing else in the suite touches these ports.
fn pick_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("ephemeral port addr").port();
    drop(listener);
    port
}

struct SpawnedHerdr {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

impl SpawnedHerdr {
    #[cfg(target_os = "linux")]
    fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }
}

impl Drop for SpawnedHerdr {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        // SIGTERM, a stop the server shuts down cleanly on. portable-pty's
        // kill sends SIGHUP, which the server ignores: the wait below then ran
        // out, and the sweep after it killed the server outright, leaving what
        // the server cleans up as it exits (a model listing) still running.
        support::stop_spawned_herdr(&mut *self.child);

        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let mut status = 0;
                let result =
                    unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                if result == pid as libc::pid_t || result == -1 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }

            unregister_spawned_herdr_pid(Some(pid));
        }
    }
}

fn cleanup_spawned_herdr(spawned: SpawnedHerdr, base: PathBuf) {
    drop(spawned);
    cleanup_test_base(&base);
}

/// Spawn a real herdr server. `websocket` is the config section body to
/// append after `onboarding = false`, empty for the default (no listener).
fn spawn_herdr_with_config(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    websocket_section: &str,
) -> SpawnedHerdr {
    spawn_herdr_with_config_and_env(
        config_home,
        runtime_dir,
        socket_path,
        websocket_section,
        &[],
    )
}

fn spawn_herdr_with_config_and_env(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    websocket_section: &str,
    extra_env: &[(&str, &str)],
) -> SpawnedHerdr {
    spawn_herdr_with_launch(
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        config_home,
        runtime_dir,
        Some(socket_path),
        None,
        websocket_section,
        extra_env,
    )
}

fn spawn_named_session_herdr_with_config(
    config_home: &Path,
    runtime_dir: &Path,
    session_name: &str,
    websocket_section: &str,
) -> SpawnedHerdr {
    spawn_herdr_with_launch(
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        config_home,
        runtime_dir,
        None,
        Some(session_name),
        websocket_section,
        &[],
    )
}

fn spawn_herdr_with_launch(
    executable: &Path,
    config_home: &Path,
    runtime_dir: &Path,
    socket_override: Option<&Path>,
    session_name: Option<&str>,
    websocket_section: &str,
    extra_env: &[(&str, &str)],
) -> SpawnedHerdr {
    spawn_herdr_with_launch_mode(
        executable,
        config_home,
        runtime_dir,
        socket_override,
        session_name,
        websocket_section,
        extra_env,
        LaunchMode::Server,
    )
}

/// How the spawned herdr runs. `Server` runs `herdr server` itself. `Client`
/// runs plain `herdr`, a client that finds no server and starts one in the
/// background: a process outside this test's tree, which the test base's
/// cleanup has to find and stop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    Server,
    Client,
}

#[allow(clippy::too_many_arguments)]
fn spawn_herdr_with_launch_mode(
    executable: &Path,
    config_home: &Path,
    runtime_dir: &Path,
    socket_override: Option<&Path>,
    session_name: Option<&str>,
    websocket_section: &str,
    extra_env: &[(&str, &str)],
    mode: LaunchMode,
) -> SpawnedHerdr {
    // Debug builds read the herdr-dev config dir; write the release dir too
    // so the fixture does not depend on the build profile.
    for dir in ["herdr", "herdr-dev"] {
        fs::create_dir_all(config_home.join(dir)).unwrap();
        fs::write(
            config_home.join(dir).join("config.toml"),
            format!("onboarding = false\n{websocket_section}"),
        )
        .unwrap();
    }
    fs::create_dir_all(runtime_dir).unwrap();
    register_runtime_dir(runtime_dir);

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(executable);
    cmd.env("HERDR_TEST_WORKSPACE_IDS", "unprefixed");
    if let Some(session_name) = session_name {
        cmd.arg("--session");
        cmd.arg(session_name);
    }
    if mode == LaunchMode::Server {
        cmd.arg("server");
    }
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    if let Some(socket_override) = socket_override {
        cmd.env("HERDR_SOCKET_PATH", socket_override);
    } else {
        cmd.env_remove("HERDR_SOCKET_PATH");
    }
    // An inherited config override (tests running inside a herdr pane) would
    // make the spawned server read the real config instead of the fixture.
    cmd.env_remove("HERDR_CONFIG_PATH");
    cmd.env_remove("HERDR_CLIENT_SOCKET_PATH");
    cmd.env_remove("HERDR_SESSION");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("HERDR_ENV");
    // Point the server's temp dir into the test base so its attachment
    // scratch dir is per-test and cleaned up with everything else.
    cmd.env("TMPDIR", runtime_dir);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    let child = pair.slave.spawn_command(cmd).unwrap();
    support::drain_unused_pty_output(&*pair.master);
    register_spawned_herdr_pid(child.process_id());

    SpawnedHerdr {
        _master: pair.master,
        child,
    }
}

fn websocket_section(port: u16) -> String {
    format!(
        "[websocket_api]\nbind = \"127.0.0.1:{port}\"\ntoken = \"{TEST_TOKEN}\"\nname = \"{TEST_SERVER_NAME}\"\nreach = \"{TEST_REACH}\"\n"
    )
}

fn wait_for_ws_listener(addr: SocketAddr, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("websocket listener did not appear at {addr}");
}

fn server_log_path(config_home: &Path) -> PathBuf {
    let app_dir = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    config_home.join(app_dir).join("herdr-server.log")
}

fn wait_for_log_contains(path: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if fs::read_to_string(path).is_ok_and(|content| content.contains(needle)) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

// ---- Unix socket client (same shape as tests/api_ping.rs) ----

struct JsonLineReader {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl JsonLineReader {
    fn connect(socket_path: &Path) -> Self {
        Self {
            stream: UnixStream::connect(socket_path).unwrap(),
            buf: Vec::new(),
        }
    }

    fn send_line(&mut self, json: &str) {
        self.stream.write_all(json.as_bytes()).unwrap();
        self.stream.write_all(b"\n").unwrap();
        self.stream.flush().unwrap();
    }

    /// One response line with the newline framing stripped — the raw payload.
    fn read_raw_line(&mut self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        self.stream.set_nonblocking(true).unwrap();

        loop {
            if Instant::now() >= deadline {
                panic!("timed out waiting for json line");
            }

            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line = String::from_utf8(self.buf.drain(..=pos).collect()).unwrap();
                line.truncate(line.len() - 1);
                self.stream.set_nonblocking(false).unwrap();
                return line;
            }

            let mut bytes = [0u8; 256];
            match self.stream.read(&mut bytes) {
                Ok(0) => panic!("stream closed while waiting for json line"),
                Ok(n) => self.buf.extend_from_slice(&bytes[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("failed to read json line: {err}"),
            }
        }
    }

    fn read_json_line(&mut self, timeout: Duration) -> serde_json::Value {
        serde_json::from_str(&self.read_raw_line(timeout)).unwrap()
    }
}

fn unix_request(socket_path: &Path, json: &str) -> serde_json::Value {
    let mut reader = JsonLineReader::connect(socket_path);
    reader.send_line(json);
    reader.read_json_line(PATIENCE)
}

fn open_unix_subscription(socket_path: &Path, json: &str) -> JsonLineReader {
    let mut reader = JsonLineReader::connect(socket_path);
    reader.send_line(json);
    reader
}

// ---- WebSocket client ----

fn retryable_socket_read(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

struct ClientSocket {
    stream: TcpStream,
    handshaking: bool,
}

impl Read for ClientSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.stream.read(buffer) {
            // Tungstenite retains the pending handshake only on WouldBlock.
            Err(error) if self.handshaking && retryable_socket_read(&error) => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            result => result,
        }
    }
}

impl Write for ClientSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

struct WsClient {
    websocket: WebSocket<ClientSocket>,
}

impl WsClient {
    fn connect(addr: SocketAddr, token: &str) -> Self {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut request = format!("ws://{addr}").into_client_request().unwrap();
        request.headers_mut().insert(
            tungstenite::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let websocket = complete_client_handshake(request, stream);
        Self { websocket }
    }

    fn send(&mut self, json: &str) {
        self.websocket.send(Message::text(json)).unwrap();
    }

    /// One text frame's payload — WS framing carries no newline.
    fn read_raw(&mut self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for websocket json message"
            );
            match self.websocket.read() {
                Ok(Message::Text(text)) => return text.as_str().to_string(),
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                Ok(other) => panic!("unexpected websocket message: {other:?}"),
                Err(tungstenite::Error::Io(err)) if retryable_socket_read(&err) => continue,
                Err(err) => panic!("failed to read websocket message: {err}"),
            }
        }
    }

    fn read_json(&mut self, timeout: Duration) -> serde_json::Value {
        serde_json::from_str(&self.read_raw(timeout)).unwrap()
    }

    fn try_read_json(&mut self, timeout: Duration) -> Option<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            match self.websocket.read() {
                Ok(Message::Text(text)) => {
                    return Some(serde_json::from_str(text.as_str()).unwrap());
                }
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                Ok(other) => panic!("unexpected websocket message: {other:?}"),
                Err(tungstenite::Error::Io(err)) if retryable_socket_read(&err) => continue,
                Err(err) => panic!("failed to read websocket message: {err}"),
            }
        }
    }

    fn request(&mut self, json: &str) -> serde_json::Value {
        self.send(json);
        self.read_json(PATIENCE)
    }
}

/// Drive a client handshake to completion over a read-timeout stream, where
/// a slow server read surfaces as `HandshakeError::Interrupted`.
fn complete_client_handshake(
    request: tungstenite::handshake::client::Request,
    stream: TcpStream,
) -> WebSocket<ClientSocket> {
    let deadline = Instant::now() + PATIENCE;
    let socket = ClientSocket {
        stream,
        handshaking: true,
    };
    let mut result = tungstenite::client::client(request, socket);
    loop {
        assert!(Instant::now() < deadline, "ws handshake timed out");
        match result {
            Ok((mut websocket, _response)) => {
                websocket.get_mut().handshaking = false;
                return websocket;
            }
            Err(tungstenite::HandshakeError::Interrupted(pending)) => {
                result = pending.handshake();
            }
            Err(tungstenite::HandshakeError::Failure(err)) => panic!("ws handshake failed: {err}"),
        }
    }
}

fn wait_for_event_matching<F>(
    read: &mut dyn FnMut(Duration) -> serde_json::Value,
    expected: &str,
    timeout: Duration,
    mut matches: F,
) -> serde_json::Value
where
    F: FnMut(&serde_json::Value) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let value = read(remaining.max(Duration::from_millis(1)));
        if value["event"] == expected && matches(&value) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for event {expected}"
        );
    }
}

/// Assert two fetches converge on identical values. Retries because live
/// server state (a shell pane painting its prompt) may legitimately change
/// between the two reads; equivalence only requires that the same request
/// against the same state produces the same payload.
fn assert_eventually_identical(
    label: &str,
    mut unix_fetch: impl FnMut() -> serde_json::Value,
    mut ws_fetch: impl FnMut() -> serde_json::Value,
) {
    let deadline = Instant::now() + PATIENCE;
    let (mut unix_value, mut ws_value) = (unix_fetch(), ws_fetch());
    loop {
        if unix_value == ws_value {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label} diverged between transports:\nunix: {unix_value}\nws:   {ws_value}"
        );
        thread::sleep(Duration::from_millis(100));
        unix_value = unix_fetch();
        ws_value = ws_fetch();
    }
}

struct WsTestServer {
    base: PathBuf,
    config_home: PathBuf,
    socket_path: PathBuf,
    ws_addr: SocketAddr,
    child: SpawnedHerdr,
}

fn start_ws_test_server() -> WsTestServer {
    start_ws_test_server_with_env(&[])
}

fn start_ws_test_server_with_short_liveness() -> WsTestServer {
    start_ws_test_server_with_env(&[
        (
            "HERDR_TEST_WS_IDLE_PING_AFTER_MS",
            TEST_WS_IDLE_PING_AFTER_MS,
        ),
        (
            "HERDR_TEST_WS_IDLE_CLOSE_AFTER_MS",
            TEST_WS_IDLE_CLOSE_AFTER_MS,
        ),
    ])
}

fn start_ws_test_server_with_env(extra_env: &[(&str, &str)]) -> WsTestServer {
    start_ws_test_server_with_executable_and_env(Path::new(env!("CARGO_BIN_EXE_herdr")), extra_env)
}

fn start_ws_test_server_with_executable_and_env(
    executable: &Path,
    extra_env: &[(&str, &str)],
) -> WsTestServer {
    start_ws_test_server_at(executable, unique_test_dir(), extra_env)
}

fn start_ws_test_server_at(
    executable: &Path,
    base: PathBuf,
    extra_env: &[(&str, &str)],
) -> WsTestServer {
    start_ws_test_server_at_with_config(executable, base, "", extra_env)
}

fn start_ws_test_server_at_with_config(
    executable: &Path,
    base: PathBuf,
    config_tail: &str,
    extra_env: &[(&str, &str)],
) -> WsTestServer {
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let ws_port = pick_free_port();
    let ws_addr: SocketAddr = format!("127.0.0.1:{ws_port}").parse().unwrap();

    let child = spawn_herdr_with_launch(
        executable,
        &config_home,
        &runtime_dir,
        Some(&socket_path),
        None,
        &format!("{}{config_tail}", websocket_section(ws_port)),
        extra_env,
    );
    wait_for_socket(&socket_path, PATIENCE);
    wait_for_ws_listener(ws_addr, PATIENCE);

    WsTestServer {
        base,
        config_home,
        socket_path,
        ws_addr,
        child,
    }
}

fn start_named_session_ws_test_server(session_name: &str) -> WsTestServer {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let app_dir = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    let socket_path = config_home
        .join(app_dir)
        .join("sessions")
        .join(session_name)
        .join("herdr.sock");
    let ws_port = pick_free_port();
    let ws_addr: SocketAddr = format!("127.0.0.1:{ws_port}").parse().unwrap();

    let child = spawn_named_session_herdr_with_config(
        &config_home,
        &runtime_dir,
        session_name,
        &websocket_section(ws_port),
    );
    wait_for_socket(&socket_path, PATIENCE);
    wait_for_ws_listener(ws_addr, PATIENCE);

    WsTestServer {
        base,
        config_home,
        socket_path,
        ws_addr,
        child,
    }
}

fn wait_for_websocket_close(websocket: &mut WebSocket<ClientSocket>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for websocket close"
        );
        match websocket.read() {
            Ok(Message::Close(_)) => return,
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
            Ok(other) => panic!("unexpected websocket message while waiting for close: {other:?}"),
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return;
            }
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                return;
            }
            Err(tungstenite::Error::Io(err)) if retryable_socket_read(&err) => continue,
            Err(err) => panic!("failed while waiting for websocket close: {err}"),
        }
    }
}

fn test_ws_idle_close_after() -> Duration {
    Duration::from_millis(TEST_WS_IDLE_CLOSE_AFTER_MS.parse::<u64>().unwrap())
}

#[test]
fn agent_settings_websocket_reads_fixture_home_without_leaking_secrets_to_tracing() {
    let _lock = test_lock();
    let base = std::env::temp_dir().join(format!("has-{}", std::process::id()));
    let home = base.join("home");
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("api.sock");
    let pi_dir = home.join("pi-config");
    let claude_dir = home.join(".claude");
    let codex_dir = home.join("codex-config");
    for dir in [&pi_dir, &claude_dir, &codex_dir] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        pi_dir.join("settings.json"),
        r#"{
        "defaultProvider":"provider", "defaultModel":"model", "defaultThinkingLevel":"xhigh",
        "enabledModels":["provider/second", "provider/*", "gone/model"],
        "apiKey":"pi-private-token", "env":{"TOKEN":"pi-env-token"}
    }"#,
    )
    .unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{
        "model":"sonnet", "effortLevel":"high", "permissions":{"defaultMode":"custom-mode"},
        "env":{"TOKEN":"claude-private-token"}
    }"#,
    )
    .unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model = 'model'\nmodel_reasoning_effort = 'high'\napproval_policy = 'custom-policy'\nsandbox_mode = 'custom-sandbox'\n[env]\nTOKEN = 'codex-private-token'\n",
    )
    .unwrap();
    let codex_cache_path = codex_dir.join("models_cache.json");
    let codex_cache = r#"{
        "identity":"cache-identity-secret",
        "models":[
            {"slug":"model","display_name":"Listed Model","visibility":"list",
             "supported_reasoning_levels":[{"effort":"high","description":"cache-effort-secret"}]},
            {"slug":"hidden","visibility":"hide"}
        ]
    }"#;
    fs::write(&codex_cache_path, codex_cache).unwrap();
    // The server lists agy's models by running `agy models`; this one is first
    // on the server's PATH, so the answer does not depend on the machine.
    let bin_dir = base.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_agy = bin_dir.join("agy");
    fs::write(
        &fake_agy,
        "#!/bin/sh\n[ \"$1\" = models ] || exit 2\necho 'Fetching available models...' >&2\n\
         printf 'gemini-pro-orchestrator-argon\\tOrchestrator (Argon)\\ngemini-4-argon-high\\tGemini 4 Argon (High)\\n'\n",
    )
    .unwrap();
    // pi's patterns are expanded against `pi --list-models`, which lists
    // only under the agent directory the server hands down. pi lists from
    // the pane shell, here a login sh: only its startup file puts this pi on
    // the PATH and sets the key it lists with.
    let shell_bin_dir = home.join("shell-bin");
    fs::create_dir_all(&shell_bin_dir).unwrap();
    fs::write(
        home.join(".profile"),
        "export PATH=\"$HOME/shell-bin:$PATH\"\nexport PROVIDER_FIXTURE_KEY=set\n",
    )
    .unwrap();
    let fake_pi = shell_bin_dir.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\n[ \"$1\" = --list-models ] || exit 2\n\
         [ \"$PI_CODING_AGENT_DIR\" = '~/pi-config' ] || exit 3\n\
         [ \"$PROVIDER_FIXTURE_KEY\" = set ] || exit 4\n\
         echo 'Warning: No models match pattern \"gone/model\"' >&2\n\
         echo 'provider  model   context  max-out  thinking  images'\n\
         echo 'other     model   128K     16.4K    no        no'\n\
         echo 'provider  first   1M       32.8K    yes       yes'\n\
         echo 'provider  second  1M       32.8K    yes       yes'\n\
         echo 'provider  third   1M       32.8K    yes       no'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        for fake in [&fake_agy, &fake_pi] {
            fs::set_permissions(fake, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let port = pick_free_port();
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut child = spawn_herdr_with_config_and_env(
        &config_home,
        &runtime_dir,
        &socket_path,
        &format!(
            "{}[terminal]\nshell_mode = \"login\"\n",
            websocket_section(port)
        ),
        &[
            ("HOME", home.to_str().unwrap()),
            ("PI_CODING_AGENT_DIR", "~/pi-config"),
            ("CLAUDE_CONFIG_DIR", claude_dir.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("HERDR_LOG", "herdr=trace"),
            ("PATH", path.as_str()),
        ],
    );
    wait_for_socket(&socket_path, Duration::from_secs(10));
    wait_for_ws_listener(addr, Duration::from_secs(10));
    let mut ws = WsClient::connect(addr, TEST_TOKEN);
    let pong = ws.request(r#"{"id":"settings_ping","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["capabilities"]["agent_settings"], true);
    let request = r#"{"id":"settings_present","method":"server.agent_settings","params":{}}"#;
    let response = ws.request(request);
    assert_eq!(
        response,
        serde_json::json!({"id":"settings_present", "result":{
            "type":"server_agent_settings",
            "pi":{"default":{"model":"provider/model", "effort":"xhigh", "permissions":null}, "reason":null, "models":["provider/second", "provider/first", "provider/third"]},
            "claude":{"default":{"model":"sonnet", "effort":"high", "permissions":{"approval":null, "sandbox":null, "mode":"custom-mode"}},
                      "reason":null, "models":["fable", "opus", "sonnet", "haiku"]},
            "codex":{"default":{"model":"model", "effort":"high", "permissions":{"approval":"custom-policy", "sandbox":"custom-sandbox", "mode":null}},
                     "reason":null, "models":[{"id":"model", "name":"Listed Model", "efforts":["high"]}]},
            "agy":{"models":[
                {"id":"gemini-pro-orchestrator-argon", "name":"Orchestrator (Argon)"},
                {"id":"gemini-4-argon-high", "name":"Gemini 4 Argon (High)"}
            ]}
        }})
    );
    assert_eq!(unix_request(&socket_path, request), response);

    // Read again after changes, including parser errors whose diagnostics
    // would contain planted secrets if they escaped into logs or responses.
    for (agent, path, malformed) in [
        (
            "pi",
            pi_dir.join("settings.json"),
            r#"{"apiKey":"pi-malformed-secret""#,
        ),
        (
            "claude",
            claude_dir.join("settings.json"),
            r#"{"env":{"TOKEN":"claude-malformed-secret"}"#,
        ),
        (
            "codex",
            codex_dir.join("config.toml"),
            "token = ['codex-malformed-secret'",
        ),
    ] {
        let original = fs::read(&path).unwrap();
        fs::write(&path, malformed).unwrap();
        let request = serde_json::json!({"id":format!("settings_bad_{agent}"), "method":"server.agent_settings", "params":{}});
        let bad = ws.request(&request.to_string());
        let mut expected = response["result"].clone();
        expected[agent]["default"] = serde_json::Value::Null;
        expected[agent]["reason"] = "unreadable".into();
        if agent == "pi" {
            expected[agent]["models"] = serde_json::json!([]);
        }
        assert_eq!(
            bad,
            serde_json::json!({"id":format!("settings_bad_{agent}"), "result":expected})
        );
        fs::remove_file(&path).unwrap();
        let missing = ws.request(&request.to_string());
        expected[agent]["reason"] = "no_settings".into();
        assert_eq!(missing["result"], expected);
        fs::write(path, original).unwrap();
    }
    fs::write(
        &codex_cache_path,
        r#"{"models":["cache-malformed-secret"]}"#,
    )
    .unwrap();
    let mut expected = response["result"].clone();
    expected["codex"]["models"] = serde_json::json!([]);
    let bad_cache = r#"{"id":"settings_bad_cache","method":"server.agent_settings","params":{}}"#;
    assert_eq!(ws.request(bad_cache)["result"], expected);
    fs::write(&codex_cache_path, codex_cache).unwrap();
    let final_request = r#"{"id":"settings_final","method":"server.agent_settings","params":{}}"#;
    assert_eq!(ws.request(final_request)["result"], response["result"]);
    let log_path = server_log_path(&config_home);
    let deadline = Instant::now() + Duration::from_secs(5);
    let log = loop {
        let log = fs::read_to_string(&log_path).unwrap();
        if log
            .lines()
            .any(|line| line.contains("api.request.complete") && line.contains("settings_final"))
        {
            break log;
        }
        assert!(
            Instant::now() < deadline,
            "API completion tracing must be active"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(log
        .lines()
        .any(|line| line.contains("api.request.start") && line.contains("server.agent_settings")));
    for secret in [
        "apiKey",
        "TOKEN",
        "pi-private-token",
        "pi-env-token",
        "claude-private-token",
        "codex-private-token",
        "pi-malformed-secret",
        "claude-malformed-secret",
        "codex-malformed-secret",
        "cache-identity-secret",
        "cache-effort-secret",
        "cache-malformed-secret",
    ] {
        assert!(
            !log.contains(secret),
            "settings secret appeared in API tracing"
        );
    }
    drop(ws);
    support::stop_spawned_herdr(child.child.as_mut());
    cleanup_spawned_herdr(child, base);
}

#[test]
fn ping_response_is_identical_over_unix_socket_and_websocket() {
    let _lock = test_lock();
    let server = start_named_session_ws_test_server(TEST_SESSION_NAME);

    let request = r#"{"id":"req_eq_ping","method":"ping","params":{}}"#;

    // Compare the raw payloads: the unix line minus its newline and the WS
    // text frame must match byte for byte — identical modulo framing — with
    // one exception. An SSH agent registration is a lease held by one local
    // connection, so only the unix socket can offer it and each transport
    // reports that truthfully.
    let mut unix_reader = JsonLineReader::connect(&server.socket_path);
    unix_reader.send_line(request);
    let unix_raw = unix_reader.read_raw_line(PATIENCE);

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    ws.send(request);
    let ws_raw = ws.read_raw(PATIENCE);

    assert!(
        ws_raw.contains("\"ssh_agent_registration\":false"),
        "the websocket cannot hold an SSH agent lease: {ws_raw}"
    );
    assert_eq!(
        transport_neutral_raw_pong(&unix_raw),
        ws_raw,
        "raw ping payloads must be identical"
    );

    let ws_response: serde_json::Value = serde_json::from_str(&ws_raw).unwrap();
    assert_eq!(ws_response["result"]["type"], "pong");
    assert_eq!(ws_response["result"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        ws_response["result"]["capabilities"]["claimed_starters"],
        true
    );
    // The server's declared and live facts ride the same pong on both
    // transports (the raw equality above already proves they match).
    assert_eq!(ws_response["result"]["name"], TEST_SERVER_NAME);
    assert_eq!(ws_response["result"]["reach"], TEST_REACH);
    assert_eq!(ws_response["result"]["session"], TEST_SESSION_NAME);

    let exe = ws_response["result"]["exe"]
        .as_str()
        .expect("pong must report the running executable");
    assert!(Path::new(exe).is_absolute(), "reported exe: {exe}");
    assert_eq!(
        Path::new(exe),
        fs::canonicalize(env!("CARGO_BIN_EXE_herdr")).unwrap()
    );

    cleanup_spawned_herdr(server.child, server.base);
}

#[tokio::test]
async fn build_commit_time_is_reported_in_pong_and_snapshot_only_when_stamped() {
    let (pong, snapshot) = tokio::task::spawn_blocking(|| {
        let _lock = test_lock();
        // A runtime value must have no effect on a compile-time stamp.
        let server = start_ws_test_server_with_env(&[("HERDR_BUILD_COMMITTED_AT", "1")]);
        let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
        let pong = ws.request(r#"{"id":"build_ping","method":"ping","params":{}}"#);
        let snapshot =
            ws.request(r#"{"id":"build_snapshot","method":"session.snapshot","params":{}}"#);
        drop(ws);
        cleanup_spawned_herdr(server.child, server.base);
        (pong, snapshot)
    })
    .await
    .unwrap();

    assert_eq!(pong["result"]["type"], "pong");
    assert_eq!(snapshot["result"]["type"], "session_snapshot");
    let expected = option_env!("HERDR_BUILD_COMMITTED_AT")
        .filter(|stamp| stamp.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|stamp| stamp.parse::<std::num::NonZeroU64>().ok())
        .map(|stamp| serde_json::Value::from(stamp.get()));
    assert_eq!(
        [
            pong["result"].get("build_committed_at"),
            snapshot["result"]["snapshot"].get("build_committed_at"),
        ],
        [expected.as_ref(); 2],
        "unexpected build commit time in {pong} or {snapshot}"
    );
}

/// A unix-socket pong as the websocket would report it. An SSH agent
/// registration is a lease held by one local connection, so only the unix
/// socket can offer it; everything else must match across transports.
fn transport_neutral_raw_pong(unix_raw: &str) -> String {
    unix_raw.replace(
        "\"ssh_agent_registration\":true",
        "\"ssh_agent_registration\":false",
    )
}

/// A unix-socket pong as the websocket would report it (see
/// [`transport_neutral_raw_pong`] for the raw line).
fn transport_neutral_pong(mut pong: serde_json::Value) -> serde_json::Value {
    if let Some(capabilities) = pong["result"]["capabilities"].as_object_mut() {
        capabilities.insert("ssh_agent_registration".into(), false.into());
    }
    pong
}

#[test]
fn pong_omits_session_that_cannot_address_overridden_socket() {
    let _lock = test_lock();
    let server = start_ws_test_server_with_env(&[("HERDR_SESSION", TEST_SESSION_NAME)]);
    let request = r#"{"id":"req_override_session","method":"ping","params":{}}"#;

    let unix_response = unix_request(&server.socket_path, request);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(request);

    assert_eq!(transport_neutral_pong(unix_response), ws_response);
    assert!(
        ws_response["result"].get("session").is_none(),
        "an inherited session cannot address the overridden socket: {ws_response}"
    );
    assert_eq!(ws_response["result"]["reach"], TEST_REACH);
    assert!(ws_response["result"]["exe"].is_string());

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn pong_omits_exe_after_running_binary_is_unlinked() {
    let _lock = test_lock();
    let executable_base = unique_test_dir();
    fs::create_dir_all(&executable_base).unwrap();
    let executable = executable_base.join("herdr-running-copy");
    fs::copy(env!("CARGO_BIN_EXE_herdr"), &executable).unwrap();

    let server = start_ws_test_server_with_executable_and_env(&executable, &[]);
    fs::remove_file(&executable).unwrap();
    assert!(!executable.exists());

    let request = r#"{"id":"req_unlinked_exe","method":"ping","params":{}}"#;
    let unix_response = unix_request(&server.socket_path, request);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(request);

    assert_eq!(transport_neutral_pong(unix_response), ws_response);
    assert!(
        ws_response["result"].get("exe").is_none(),
        "an unlinked running executable cannot be invoked: {ws_response}"
    );
    assert_eq!(ws_response["result"]["reach"], TEST_REACH);

    cleanup_spawned_herdr(server.child, server.base);
    cleanup_test_base(&executable_base);
}

#[test]
fn pong_omits_exe_after_running_binary_is_replaced() {
    let _lock = test_lock();
    let executable_base = unique_test_dir();
    fs::create_dir_all(&executable_base).unwrap();
    let executable = executable_base.join("herdr-running-copy");
    fs::copy(env!("CARGO_BIN_EXE_herdr"), &executable).unwrap();

    let server = start_ws_test_server_with_executable_and_env(&executable, &[]);
    let replacement = executable_base.join("herdr-replacement-copy");
    fs::copy(env!("CARGO_BIN_EXE_herdr"), &replacement).unwrap();
    fs::rename(&replacement, &executable).unwrap();
    assert!(executable.is_file());

    let request = r#"{"id":"req_replaced_exe","method":"ping","params":{}}"#;
    let unix_response = unix_request(&server.socket_path, request);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(request);

    assert_eq!(transport_neutral_pong(unix_response), ws_response);
    assert!(
        ws_response["result"].get("exe").is_none(),
        "a replacement file is not the running executable: {ws_response}"
    );
    assert_eq!(ws_response["result"]["reach"], TEST_REACH);

    cleanup_spawned_herdr(server.child, server.base);
    cleanup_test_base(&executable_base);
}

#[cfg(unix)]
#[test]
fn pong_omits_exe_when_running_path_is_not_utf8() {
    let _lock = test_lock();
    let executable_base = unique_test_dir();
    fs::create_dir_all(&executable_base).unwrap();
    let executable = executable_base.join(OsStr::from_bytes(b"herdr-\xff-running-copy"));
    assert!(executable.to_str().is_none());
    if let Err(err) = fs::copy(env!("CARGO_BIN_EXE_herdr"), &executable) {
        #[cfg(target_os = "macos")]
        if err.raw_os_error() == Some(libc::EILSEQ) {
            // APFS rejects invalid-byte filenames before the server can be
            // launched. Linux runs the real-process assertion below; do not
            // replace it with an injected path that current_exe() never saw.
            cleanup_test_base(&executable_base);
            return;
        }
        panic!("copy server to non-UTF-8 executable path: {err}");
    }

    let server = start_ws_test_server_with_executable_and_env(&executable, &[]);
    let request = r#"{"id":"req_non_utf8_exe","method":"ping","params":{}}"#;
    let unix_response = unix_request(&server.socket_path, request);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(request);

    assert_eq!(transport_neutral_pong(unix_response), ws_response);
    assert!(
        ws_response["result"].get("exe").is_none(),
        "a non-UTF-8 executable path cannot be advertised: {ws_response}"
    );
    assert_eq!(ws_response["result"]["reach"], TEST_REACH);

    cleanup_spawned_herdr(server.child, server.base);
    cleanup_test_base(&executable_base);
}

#[test]
fn websocket_reaps_silent_client_after_first_request_and_logs_reason() {
    let _lock = test_lock();
    let server = start_ws_test_server_with_short_liveness();
    let log_path = server_log_path(&server.config_home);

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let response = ws.request(r#"{"id":"req_reap_seed","method":"ping","params":{}}"#);
    assert_eq!(response["result"]["type"], "pong");

    let reap_reason = "timed out waiting for websocket pong after idle ping";
    let log_found = wait_for_log_contains(
        &log_path,
        reap_reason,
        test_ws_idle_close_after() + Duration::from_secs(3),
    );
    assert!(
        log_found,
        "server log must record the reap reason {reap_reason:?}; log path: {}",
        log_path.display()
    );

    wait_for_websocket_close(&mut ws.websocket, Duration::from_secs(2));

    let recovered = unix_request(
        &server.socket_path,
        r#"{"id":"req_reap_recovered","method":"ping","params":{}}"#,
    );
    assert_eq!(recovered["result"]["type"], "pong");

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn websocket_idle_but_alive_client_survives_liveness_pings() {
    let _lock = test_lock();
    let server = start_ws_test_server_with_short_liveness();
    let log_path = server_log_path(&server.config_home);

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let response = ws.request(r#"{"id":"req_alive_seed","method":"ping","params":{}}"#);
    assert_eq!(response["result"]["type"], "pong");

    let mut ping_count = 0;
    let deadline = Instant::now() + Duration::from_secs(4);
    while ping_count < 3 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for liveness pings"
        );
        match ws.websocket.read() {
            Ok(Message::Ping(_)) => {
                ping_count += 1;
                ws.websocket.flush().unwrap();
            }
            Ok(Message::Pong(_)) => {}
            Ok(other) => panic!("idle client expected only protocol pings, got: {other:?}"),
            Err(tungstenite::Error::Io(err)) if retryable_socket_read(&err) => continue,
            Err(err) => panic!("idle-but-alive websocket closed unexpectedly: {err}"),
        }
    }

    let response = ws.request(r#"{"id":"req_alive_after_cycles","method":"ping","params":{}}"#);
    assert_eq!(response["result"]["type"], "pong");

    let log = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        !log.contains("timed out waiting for websocket pong after idle ping"),
        "idle-but-alive client must not be reaped; log:\n{log}"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

/// Rewrite the spawned server's config with a different `[websocket_api]`
/// section body, matching the layout `spawn_herdr_with_config` wrote.
fn rewrite_herdr_config(config_home: &Path, websocket_section: &str) {
    for dir in ["herdr", "herdr-dev"] {
        fs::write(
            config_home.join(dir).join("config.toml"),
            format!("onboarding = false\n{websocket_section}"),
        )
        .unwrap();
    }
}

#[test]
fn pong_declarations_follow_config_reload_and_omit_unset_values() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let ws_port = pick_free_port();
    let ws_addr: SocketAddr = format!("127.0.0.1:{ws_port}").parse().unwrap();

    // No `name` in the config: the server declares the machine hostname.
    let nameless_section =
        format!("[websocket_api]\nbind = \"127.0.0.1:{ws_port}\"\ntoken = \"{TEST_TOKEN}\"\n");
    let child =
        spawn_herdr_with_config(&config_home, &runtime_dir, &socket_path, &nameless_section);
    wait_for_socket(&socket_path, PATIENCE);
    wait_for_ws_listener(ws_addr, PATIENCE);

    let ping = r#"{"id":"req_name","method":"ping","params":{}}"#;
    let default_pong = unix_request(&socket_path, ping);
    let default_name = default_pong["result"]["name"]
        .as_str()
        .expect("pong must declare a name even without one configured")
        .to_string();
    assert!(!default_name.is_empty());
    assert!(
        default_pong["result"].get("reach").is_none(),
        "an undeclared reach must be omitted: {default_pong}"
    );
    assert!(
        default_pong["result"].get("session").is_none(),
        "the default session must be omitted: {default_pong}"
    );

    let mut ws = WsClient::connect(ws_addr, TEST_TOKEN);
    assert_eq!(ws.request(ping)["result"]["name"], default_name.as_str());

    // Rename via config reload — the same path token rotation uses. No
    // restart: the websocket connection opened above keeps working and the
    // very next pong carries the new name on both transports.
    rewrite_herdr_config(
        &config_home,
        &format!("{nameless_section}name = \"renamed-server\"\nreach = \"reloaded-host\"\n"),
    );
    let reloaded = unix_request(
        &socket_path,
        r#"{"id":"req_name_reload","method":"server.reload_config","params":{}}"#,
    );
    assert_eq!(reloaded["result"]["type"], "config_reload");

    let renamed_pong = unix_request(&socket_path, ping);
    assert_eq!(renamed_pong["result"]["name"], "renamed-server");
    assert_eq!(renamed_pong["result"]["reach"], "reloaded-host");
    let ws_reloaded = ws.request(ping);
    assert_eq!(ws_reloaded["result"]["name"], "renamed-server");
    assert_eq!(ws_reloaded["result"]["reach"], "reloaded-host");

    // Empty has the same semantic meaning as absent: the operator has not
    // declared a route, so the additive field disappears on the next pong.
    rewrite_herdr_config(
        &config_home,
        &format!("{nameless_section}name = \"renamed-server\"\nreach = \"\"\n"),
    );
    let reloaded = unix_request(
        &socket_path,
        r#"{"id":"req_reach_unset","method":"server.reload_config","params":{}}"#,
    );
    assert_eq!(reloaded["result"]["type"], "config_reload");

    let unset_pong = unix_request(&socket_path, ping);
    assert!(unset_pong["result"].get("reach").is_none());
    assert!(ws.request(ping)["result"].get("reach").is_none());

    cleanup_spawned_herdr(child, base);
}

#[test]
fn websocket_handshake_tolerates_unknown_query_parameters() {
    // A client that reads only the token from the pairing URL's query — or
    // replays the whole query including the name and any future parameters —
    // must keep connecting. Pins the QR-compatibility contract.
    let _lock = test_lock();
    let server = start_ws_test_server();

    let url = format!(
        "ws://{}/?token={TEST_TOKEN}&name=some%20server&future=1",
        server.ws_addr
    );
    let stream = TcpStream::connect(server.ws_addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let request = url.into_client_request().unwrap();
    let mut ws = WsClient {
        websocket: complete_client_handshake(request, stream),
    };

    let pong = ws.request(r#"{"id":"req_query_extra","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");
    assert_eq!(pong["result"]["name"], TEST_SERVER_NAME);

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn pane_list_and_pane_read_are_identical_over_unix_socket_and_websocket() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let created = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_eq_ws1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            server.base.display()
        ),
    );
    assert_eq!(created["result"]["type"], "workspace_created");
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let list_request = r#"{"id":"req_eq_list","method":"pane.list","params":{}}"#;
    let ws_listed = ws.request(list_request);
    let ws_pane = ws_listed["result"]["panes"]
        .as_array()
        .expect("pane.list returns panes")
        .iter()
        .find(|pane| pane["pane_id"] == pane_id.as_str())
        .unwrap_or_else(|| panic!("the created pane is listed over the websocket: {ws_listed}"));
    assert!(
        ws_pane["agent_status_changed_at"].is_u64(),
        "the websocket transport carries agent_status_changed_at too: {ws_pane}"
    );

    assert_eventually_identical(
        "pane.list",
        || unix_request(&server.socket_path, list_request),
        || ws.request(list_request),
    );

    let read_request = format!(
        r#"{{"id":"req_eq_read","method":"pane.read","params":{{"pane_id":"{pane_id}","source":"visible"}}}}"#
    );
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    assert_eventually_identical(
        "pane.read",
        || unix_request(&server.socket_path, &read_request),
        || ws.request(&read_request),
    );

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn stale_terminal_id_reports_its_historical_pane_ref_over_websocket() {
    use serde_json::json;

    let _lock = test_lock();
    let server = start_ws_test_server();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let created = ws.request(
        &json!({"id":"create","method":"workspace.create","params":{"cwd":server.base}})
            .to_string(),
    );
    let pane = &created["result"]["root_pane"];
    let pane_id = pane["pane_id"].as_str().unwrap();
    let pane_ref = pane["pane_ref"].as_str().unwrap();
    let terminal_id = pane["terminal_id"].as_str().unwrap();
    let pane_only = ws.request(
        &json!({"id":"get","method":"pane.get","params":{"pane_id":terminal_id}}).to_string(),
    );
    assert_eq!(pane_only["error"]["code"], "pane_not_found", "{pane_only}");
    assert!(
        !pane_only["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not live"),
        "{pane_only}"
    );
    let reported = ws.request(
        &json!({"id":"report","method":"pane.report_agent_session","params":{
            "pane_id":pane_id,"source":"herdr:claude","agent":"claude","seq":1,
            "agent_session_id":"stale-terminal-test"
        }})
        .to_string(),
    );
    assert_eq!(reported["result"]["type"], "ok", "{reported}");

    let closed = ws.request(
        &json!({"id":"close","method":"pane.close","params":{"pane_id":pane_id}}).to_string(),
    );
    assert_eq!(closed["result"]["type"], "ok", "{closed}");
    let history =
        json!({"id":"history","method":"pane.history","params":{"pane_id":pane_id}}).to_string();
    assert!(support::wait_until(
        PATIENCE,
        Duration::from_millis(25),
        || {
            ws.request(&history)["result"]["events"]
                .as_array()
                .is_some_and(|events| events.iter().any(|event| event["type"] == "pane_closed"))
        }
    ));

    let read = json!({"id":"read","method":"pane.read","params":{
        "pane_id":terminal_id,"source":"visible"
    }})
    .to_string();
    let response = ws.request(&read);
    assert_eq!(response, unix_request(&server.socket_path, &read));
    assert_eq!(response["error"]["code"], "pane_not_found", "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(terminal_id) && message.contains("not live"),
        "{message}"
    );
    assert!(
        message.contains(pane_ref) && message.contains("herdr pane list"),
        "{message}"
    );
    for method in [
        "pane.files",
        "pane.changes",
        "pane.commits",
        "pane.work",
        "pane.checkouts",
        "pane.tree",
    ] {
        let stale = ws.request(
            &json!({"id":"stale","method":method,"params":{"pane_id":terminal_id}}).to_string(),
        );
        assert_eq!(stale["error"], response["error"], "{method}: {stale}");
        let unknown = ws.request(
            &json!({"id":"unknown","method":method,"params":{"pane_id":"term_unknown"}})
                .to_string(),
        );
        assert_eq!(
            unknown["error"]["code"], "pane_not_found",
            "{method}: {unknown}"
        );
        let message = unknown["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("term_unknown") && message.contains("not live"),
            "{method}: {message}"
        );
        assert!(
            !message.contains("last recorded") && !message.contains(pane_ref),
            "{method}: {message}"
        );
    }

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn offset_reads_are_identical_over_unix_socket_and_websocket() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let created = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_off_ws1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            server.base.display()
        ),
    );
    assert_eq!(created["result"]["type"], "workspace_created");
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Print known history so an offset window lands above the tail.
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let sent = ws.request(&format!(
        r#"{{"id":"off_send","method":"pane.send_text","params":{{"pane_id":"{pane_id}","text":"for i in $(seq 1 80); do echo \"wsoff-$i\"; done"}}}}"#
    ));
    assert_eq!(sent["result"]["type"], "ok");
    let entered = ws.request(&format!(
        r#"{{"id":"off_enter","method":"pane.send_keys","params":{{"pane_id":"{pane_id}","keys":["Enter"]}}}}"#
    ));
    assert_eq!(entered["result"]["type"], "ok");
    ws.send(&format!(
        r#"{{"id":"off_wait","method":"pane.wait_for_output","params":{{"pane_id":"{pane_id}","source":"recent","lines":40,"match":{{"type":"substring","value":"wsoff-80"}},"timeout_ms":10000}}}}"#
    ));
    let waited = ws.read_json(Duration::from_secs(11));
    assert_eq!(waited["result"]["type"], "output_matched");

    let offset_request = format!(
        r#"{{"id":"req_off_read","method":"pane.read","params":{{"pane_id":"{pane_id}","source":"recent","lines":10,"offset_from_bottom":30}}}}"#
    );
    assert_eventually_identical(
        "pane.read with offset_from_bottom",
        || unix_request(&server.socket_path, &offset_request),
        || ws.request(&offset_request),
    );

    let response = unix_request(&server.socket_path, &offset_request);
    let read = &response["result"]["read"];
    assert_eq!(read["effective_offset"], 30);
    assert_eq!(read["has_more"], true);
    let text = read["text"].as_str().unwrap();
    assert!(
        text.contains("wsoff-") && !text.contains("wsoff-80"),
        "a 30-row offset window must sit above the tail: {text:?}"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn send_text_and_wait_for_output_work_over_one_websocket_connection() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let created = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_ws_flow1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            server.base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    // One connection, sequential requests: send text, press enter, wait for
    // the echoed output — the whole phone "respond" path over WS only.
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let sent = ws.request(&format!(
        r#"{{"id":"ws_send","method":"pane.send_text","params":{{"pane_id":"{pane_id}","text":"echo ws-roundtrip-ok"}}}}"#
    ));
    assert_eq!(sent["result"]["type"], "ok");

    let entered = ws.request(&format!(
        r#"{{"id":"ws_enter","method":"pane.send_keys","params":{{"pane_id":"{pane_id}","keys":["Enter"]}}}}"#
    ));
    assert_eq!(entered["result"]["type"], "ok");

    ws.send(&format!(
        r#"{{"id":"ws_wait","method":"pane.wait_for_output","params":{{"pane_id":"{pane_id}","source":"recent","lines":40,"match":{{"type":"substring","value":"ws-roundtrip-ok"}},"timeout_ms":5000}}}}"#
    ));
    let waited = ws.read_json(Duration::from_secs(6));
    assert_eq!(waited["id"], "ws_wait");
    assert_eq!(waited["result"]["type"], "output_matched");
    assert!(waited["result"]["matched_line"]
        .as_str()
        .unwrap()
        .contains("ws-roundtrip-ok"));

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn events_subscription_payloads_are_identical_over_unix_socket_and_websocket() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let subscribe = r#"{"id":"sub_eq","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.created"},{"type":"tab.created"},{"type":"pane.created"}]}}"#;

    let mut unix_reader = open_unix_subscription(&server.socket_path, subscribe);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    ws.send(subscribe);

    let unix_ack = unix_reader.read_json_line(Duration::from_secs(2));
    let ws_ack = ws.read_json(Duration::from_secs(2));
    assert_eq!(unix_ack, ws_ack);
    assert_eq!(ws_ack["result"]["type"], "subscription_started");

    let created = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_eq_evt","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            server.base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut read_unix = |timeout: Duration| unix_reader.read_json_line(timeout);
    let mut read_ws = |timeout: Duration| ws.read_json(timeout);

    // The same event stream must deliver the same payloads on both
    // transports. Streaming order within one connection follows the hub
    // sequence, so match each expected kind and compare whole envelopes.
    for kind in ["workspace_created", "tab_created", "pane_created"] {
        let unix_event =
            wait_for_event_matching(&mut read_unix, kind, Duration::from_secs(3), |_| true);
        let ws_event =
            wait_for_event_matching(&mut read_ws, kind, Duration::from_secs(3), |_| true);
        assert_eq!(unix_event, ws_event, "event {kind} diverged");
    }

    // Liveness: a later event still flows to both.
    let renamed = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_eq_evt2","method":"tab.create","params":{{"workspace_id":"{workspace_id}","focus":true}}}}"#
        ),
    );
    assert_eq!(renamed["result"]["type"], "tab_created");
    let unix_event = wait_for_event_matching(
        &mut read_unix,
        "tab_created",
        Duration::from_secs(3),
        |_| true,
    );
    let ws_event =
        wait_for_event_matching(&mut read_ws, "tab_created", Duration::from_secs(3), |_| {
            true
        });
    assert_eq!(unix_event, ws_event, "live tab_created diverged");

    cleanup_spawned_herdr(server.child, server.base);
}

// ---- Attachments ----

const ATTACHMENT_TTL_SECS: u64 = 24 * 60 * 60;

/// The scratch dir the spawned server derives: its TMPDIR is the test
/// runtime dir (see `spawn_herdr_with_config`), canonicalized — the server
/// resolves the temp root so returned paths are absolute and symlink-free —
/// plus the uid-scoped name.
fn attachment_scratch_dir(server: &WsTestServer) -> PathBuf {
    let user_id = unsafe { libc::geteuid() };
    fs::canonicalize(server.base.join("runtime"))
        .unwrap()
        .join(format!("herdr-attachments-{user_id}"))
}

fn scratch_entries(dir: &Path) -> Vec<PathBuf> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            paths
        }
        Err(_) => Vec::new(),
    }
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn test_png_bytes() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(b"herdr-ws-api-test-png-payload");
    bytes
}

fn test_jpeg_bytes() -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    bytes.extend_from_slice(b"JFIF\0herdr-ws-api-test-jpeg-payload");
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

/// Assert one successful attachment.create response against the observable
/// contract: a fully written owner-only file with a server-generated
/// space-free name, the extension the magic bytes dictate, and an expiry of
/// about now + TTL. Returns the created path.
fn assert_created_attachment(
    response: &serde_json::Value,
    scratch_dir: &Path,
    sent_bytes: &[u8],
    extension: &str,
) -> PathBuf {
    assert_eq!(
        response["result"]["type"], "attachment_created",
        "unexpected response: {response}"
    );
    let path = PathBuf::from(response["result"]["path"].as_str().unwrap());
    assert!(
        path.is_absolute(),
        "path must be absolute: {}",
        path.display()
    );
    assert_eq!(path.parent(), Some(scratch_dir));
    assert_eq!(fs::read(&path).unwrap(), sent_bytes, "bytes must match");

    let name = path.file_name().unwrap().to_string_lossy();
    assert!(!name.contains(' '), "name must be space-free: {name}");
    assert!(
        name.ends_with(&format!(".{extension}")),
        "extension must follow the magic bytes: {name}"
    );

    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "attachment file must be owner-only");
        let dir_mode = fs::metadata(scratch_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "scratch dir must be owner-only");
    }

    let expires_at = response["result"]["expires_at"].as_u64().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        expires_at >= now + ATTACHMENT_TTL_SECS - 120
            && expires_at <= now + ATTACHMENT_TTL_SECS + 120,
        "expires_at must be about now + 24h, got {expires_at} (now {now})"
    );

    path
}

#[test]
fn attachment_create_behaves_identically_over_unix_socket_and_websocket() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);

    // Happy path over the unix socket.
    let png = test_png_bytes();
    let unix_response = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_attach_unix","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
            base64_of(&png)
        ),
    );
    let unix_path = assert_created_attachment(&unix_response, &scratch_dir, &png, "png");

    // Happy path over the websocket, same observable contract.
    let jpeg = test_jpeg_bytes();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(&format!(
        r#"{{"id":"req_attach_ws","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
        base64_of(&jpeg)
    ));
    let ws_path = assert_created_attachment(&ws_response, &scratch_dir, &jpeg, "jpg");
    assert_ne!(unix_path, ws_path, "the server names every file uniquely");

    // Rejections are deterministic, so the raw error payloads must be
    // byte-identical across transports — identical modulo framing, the same
    // pin the ping test holds.
    let bad_format = format!(
        r#"{{"id":"req_attach_eq_err","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
        base64_of(b"GIF89a not a supported image")
    );
    let mut unix_reader = JsonLineReader::connect(&server.socket_path);
    unix_reader.send_line(&bad_format);
    let unix_raw = unix_reader.read_raw_line(PATIENCE);
    ws.send(&bad_format);
    let ws_raw = ws.read_raw(PATIENCE);
    assert_eq!(unix_raw, ws_raw, "raw rejection payloads must be identical");
    let error: serde_json::Value = serde_json::from_str(&unix_raw).unwrap();
    assert_eq!(error["error"]["code"], "attachment_unsupported_format");

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn attachment_create_rejections_leave_no_file_or_temp_artifact() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);

    // One successful upload first, so the assertion below proves rejections
    // add nothing to a live scratch dir rather than to a missing one.
    let png = test_png_bytes();
    let created = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_attach_seed","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
            base64_of(&png)
        ),
    );
    assert_eq!(created["result"]["type"], "attachment_created");
    let baseline = scratch_entries(&scratch_dir);
    assert_eq!(baseline.len(), 1);

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    for (id, bytes_b64, code) in [
        (
            "req_reject_format",
            base64_of(b"plain text, not an image"),
            "attachment_unsupported_format",
        ),
        (
            "req_reject_b64",
            "definitely %% not base64".to_string(),
            "invalid_params",
        ),
    ] {
        let request = format!(
            r#"{{"id":"{id}","method":"attachment.create","params":{{"bytes_b64":"{bytes_b64}"}}}}"#
        );
        for response in [
            unix_request(&server.socket_path, &request),
            ws.request(&request),
        ] {
            assert_eq!(response["error"]["code"], code, "response: {response}");
        }
    }

    assert_eq!(
        scratch_entries(&scratch_dir),
        baseline,
        "rejections must leave no file or temp artifact behind"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn an_over_cap_attachment_that_fits_the_transport_gets_the_distinct_error() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);

    // Mirrors MAX_ATTACHMENT_BYTES in src/api/attachment.rs: the decoded cap
    // leaves envelope headroom below the 1 MiB message cap, so a payload one
    // byte over it still rides the transport and must earn the distinct
    // in-band error — not a framing-level connection drop.
    const MAX_ATTACHMENT_BYTES: usize = (1024 * 1024 - 4096) / 4 * 3;
    let request = format!(
        r#"{{"id":"req_attach_over_cap","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
        base64_of(&vec![0u8; MAX_ATTACHMENT_BYTES + 1])
    );
    assert!(
        request.len() <= 1024 * 1024,
        "the over-cap request must fit the transport cap ({} bytes)",
        request.len()
    );

    let mut unix_reader = JsonLineReader::connect(&server.socket_path);
    unix_reader.send_line(&request);
    let unix_raw = unix_reader.read_raw_line(PATIENCE);

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    ws.send(&request);
    let ws_raw = ws.read_raw(PATIENCE);

    assert_eq!(unix_raw, ws_raw, "raw oversize payloads must be identical");
    let error: serde_json::Value = serde_json::from_str(&unix_raw).unwrap();
    assert_eq!(error["error"]["code"], "attachment_too_large");
    assert_eq!(
        scratch_entries(&scratch_dir),
        Vec::<PathBuf>::new(),
        "an oversize rejection must leave no file behind"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

/// The sizes the server declares it will take. A client hard-codes neither,
/// so neither does this test.
fn declared_file_attachment_limits(response: &serde_json::Value) -> (usize, u64) {
    let declared = &response["result"]["capabilities"]["file_attachments"];
    assert!(
        declared.is_object(),
        "the pong must declare file_attachments: {response}"
    );
    (
        declared["chunk_bytes"].as_u64().unwrap() as usize,
        declared["max_bytes"].as_u64().unwrap(),
    )
}

/// Deterministic bytes that are not an image and do not compress into
/// coincidence, so a wrongly ordered or duplicated chunk shows up.
fn upload_payload(size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size);
    let mut state = 0x0123_4567_89ab_cdefu64;
    while bytes.len() < size {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(size);
    bytes
}

fn begin_request(id: &str, name: &str, size: u64) -> String {
    format!(
        r#"{{"id":"{id}","method":"attachment.begin","params":{{"name":"{name}","size":{size}}}}}"#
    )
}

fn append_request(id: &str, upload_id: &str, offset: usize, bytes: &[u8]) -> String {
    format!(
        r#"{{"id":"{id}","method":"attachment.append","params":{{"upload_id":"{upload_id}","offset":{offset},"bytes_b64":"{}"}}}}"#,
        base64_of(bytes)
    )
}

fn commit_request(id: &str, upload_id: &str, size: u64) -> String {
    format!(
        r#"{{"id":"{id}","method":"attachment.commit","params":{{"upload_id":"{upload_id}","size":{size}}}}}"#
    )
}

#[test]
fn the_pong_declares_the_file_attachment_sizes_identically_over_both_transports() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let ping = r#"{"id":"req_file_attachments_cap","method":"ping","params":{}}"#;
    let mut unix_reader = JsonLineReader::connect(&server.socket_path);
    unix_reader.send_line(ping);
    let unix_raw = unix_reader.read_raw_line(PATIENCE);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    ws.send(ping);
    let ws_raw = ws.read_raw(PATIENCE);
    assert_eq!(
        transport_neutral_raw_pong(&unix_raw),
        ws_raw,
        "raw pong payloads must be identical"
    );

    let pong: serde_json::Value = serde_json::from_str(&ws_raw).unwrap();
    let (chunk_bytes, max_bytes) = declared_file_attachment_limits(&pong);
    assert_eq!(max_bytes, 67_108_864);
    assert_eq!(chunk_bytes, 783_360);

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn a_named_attachment_stores_any_file_over_both_transports() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);

    // Bytes that no sniff would ever accept, which is the point: a client
    // that names its file gets the file it named.
    let log = b"panic: index out of range\n\tat main.rs:42\n".to_vec();
    let request = format!(
        r#"{{"id":"req_attach_named","method":"attachment.create","params":{{"bytes_b64":"{}","name":"crash reports/2026-01-02 run.log"}}}}"#,
        base64_of(&log)
    );

    let unix_response = unix_request(&server.socket_path, &request);
    assert_eq!(
        unix_response["result"]["type"], "attachment_created",
        "unexpected response: {unix_response}"
    );
    let unix_path = PathBuf::from(unix_response["result"]["path"].as_str().unwrap());
    assert_eq!(unix_path.parent(), Some(scratch_dir.as_path()));
    assert_eq!(fs::read(&unix_path).unwrap(), log);

    let name = unix_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(!name.contains(' '), "path must stay paste-safe: {name}");
    assert!(
        name.ends_with("-2026-01-02_run.log"),
        "the stored file must wear the client's name: {name}"
    );

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(&request);
    let ws_path = PathBuf::from(ws_response["result"]["path"].as_str().unwrap());
    assert_ne!(unix_path, ws_path, "the server names every file uniquely");
    assert_eq!(fs::read(&ws_path).unwrap(), log);

    // The photo contract is untouched: the same bytes with no name are still
    // refused for not being an image.
    let unnamed = format!(
        r#"{{"id":"req_attach_unnamed","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
        base64_of(&log)
    );
    assert_eq!(
        unix_request(&server.socket_path, &unnamed)["error"]["code"],
        "attachment_unsupported_format"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn a_file_beyond_one_message_lands_through_a_chunked_upload() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let pong = ws.request(r#"{"id":"req_chunked_cap","method":"ping","params":{}}"#);
    let (chunk_bytes, _max_bytes) = declared_file_attachment_limits(&pong);

    // A log of the size this feature exists for: tens of megabytes, far past
    // anything one message can carry.
    let payload = upload_payload(50 * 1024 * 1024);
    assert!(payload.len() > chunk_bytes * 10);

    let begin = ws.request(&begin_request(
        "req_begin",
        "logs/agent session.log",
        payload.len() as u64,
    ));
    assert_eq!(
        begin["result"]["type"], "attachment_upload_started",
        "unexpected response: {begin}"
    );
    let upload_id = begin["result"]["upload_id"].as_str().unwrap().to_string();
    assert!(upload_id.len() <= 128, "upload id too long: {upload_id}");
    assert!(
        upload_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
        "upload id outside the contract's charset: {upload_id}"
    );

    let mut offset = 0usize;
    while offset < payload.len() {
        let end = (offset + chunk_bytes).min(payload.len());
        let appended = ws.request(&append_request(
            "req_append",
            &upload_id,
            offset,
            &payload[offset..end],
        ));
        assert_eq!(
            appended["result"]["type"], "attachment_appended",
            "unexpected response: {appended}"
        );
        assert_eq!(
            appended["result"]["received"].as_u64().unwrap(),
            end as u64,
            "received must be the bytes on disk"
        );
        offset = end;
    }

    let committed = ws.request(&commit_request(
        "req_commit",
        &upload_id,
        payload.len() as u64,
    ));
    let path = assert_committed_upload(&committed, &scratch_dir, &payload, "-agent_session.log");

    assert_eq!(
        scratch_entries(&scratch_dir),
        vec![path],
        "a finished upload leaves only the file it produced"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

/// Assert one successful `attachment.commit` against the same observable
/// contract `attachment.create` answers with, plus the client's name.
fn assert_committed_upload(
    response: &serde_json::Value,
    scratch_dir: &Path,
    sent_bytes: &[u8],
    name_suffix: &str,
) -> PathBuf {
    assert_eq!(
        response["result"]["type"], "attachment_created",
        "unexpected response: {response}"
    );
    let path = PathBuf::from(response["result"]["path"].as_str().unwrap());
    assert!(
        path.is_absolute(),
        "path must be absolute: {}",
        path.display()
    );
    assert_eq!(path.parent(), Some(scratch_dir));

    let stored = fs::read(&path).unwrap();
    assert_eq!(stored.len(), sent_bytes.len(), "wrong number of bytes");
    assert!(
        stored == sent_bytes,
        "stored bytes differ from what was sent"
    );

    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(!name.contains(' '), "name must be space-free: {name}");
    assert!(
        name.ends_with(name_suffix),
        "the stored file must wear the client's name: {name}"
    );

    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a committed upload must be owner-only");
    }

    let expires_at = response["result"]["expires_at"].as_u64().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        expires_at >= now + ATTACHMENT_TTL_SECS - 120
            && expires_at <= now + ATTACHMENT_TTL_SECS + 120,
        "expires_at must be about now + 24h, got {expires_at} (now {now})"
    );

    path
}

#[test]
fn appends_may_ride_in_flight_because_one_connection_answers_in_order() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let chunks: Vec<Vec<u8>> = (0..4u8)
        .map(|index| vec![b'a' + index; 4096 + usize::from(index)])
        .collect();
    let whole: Vec<u8> = chunks.concat();

    let begin = ws.request(&begin_request(
        "req_begin",
        "pipelined.bin",
        whole.len() as u64,
    ));
    let upload_id = begin["result"]["upload_id"].as_str().unwrap().to_string();

    // Four appends written before any answer is read: the contract's own
    // pipelining rule, which only holds if the connection answers in order.
    let mut offset = 0usize;
    let mut expected = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        ws.send(&append_request(
            &format!("req_append_{index}"),
            &upload_id,
            offset,
            chunk,
        ));
        offset += chunk.len();
        expected.push((format!("req_append_{index}"), offset as u64));
    }
    for (id, received) in expected {
        let response = ws.read_json(Duration::from_secs(10));
        assert_eq!(response["id"], id, "answers must arrive in order");
        assert_eq!(response["result"]["received"].as_u64().unwrap(), received);
    }

    let committed = ws.request(&commit_request(
        "req_commit",
        &upload_id,
        whole.len() as u64,
    ));
    assert_committed_upload(&committed, &scratch_dir, &whole, "-pipelined.bin");

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn chunked_upload_refusals_carry_their_named_codes_and_leave_the_partial_alone() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let pong = ws.request(r#"{"id":"req_refusal_cap","method":"ping","params":{}}"#);
    let (_chunk_bytes, max_bytes) = declared_file_attachment_limits(&pong);

    // Over the ceiling: refused before a byte flies, naming both numbers.
    let refused = ws.request(&begin_request("req_begin_huge", "huge.bin", max_bytes + 1));
    assert_eq!(refused["error"]["code"], "attachment_too_large");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&(max_bytes + 1).to_string()) && message.contains(&max_bytes.to_string()),
        "the refusal must name both numbers: {message}"
    );
    assert_eq!(
        scratch_entries(&scratch_dir),
        Vec::<PathBuf>::new(),
        "a refused begin must leave no file"
    );

    // An id this server never minted reaches no file at all.
    for (id, method, params) in [
        (
            "req_append_unknown",
            "attachment.append",
            r#"{"upload_id":"upload-nope-0","offset":0,"bytes_b64":"aGk="}"#,
        ),
        (
            "req_append_traversal",
            "attachment.append",
            r#"{"upload_id":"upload-../escape","offset":0,"bytes_b64":"aGk="}"#,
        ),
        (
            "req_commit_unknown",
            "attachment.commit",
            r#"{"upload_id":"upload-nope-0","size":0}"#,
        ),
    ] {
        let response = ws.request(&format!(
            r#"{{"id":"{id}","method":"{method}","params":{params}}}"#
        ));
        assert_eq!(
            response["error"]["code"], "attachment_unknown_upload",
            "unexpected response: {response}"
        );
    }
    assert_eq!(scratch_entries(&scratch_dir), Vec::<PathBuf>::new());

    // A live upload refuses everything that does not match the disk.
    let begin = ws.request(&begin_request("req_begin", "notes.txt", 16));
    let upload_id = begin["result"]["upload_id"].as_str().unwrap().to_string();
    let partial = scratch_dir.join(format!("{upload_id}.partial"));
    assert_eq!(
        ws.request(&append_request("req_first", &upload_id, 0, b"12345"))["result"]["received"]
            .as_u64()
            .unwrap(),
        5
    );

    let duplicate = ws.request(&append_request("req_duplicate", &upload_id, 0, b"12345"));
    assert_eq!(duplicate["error"]["code"], "attachment_offset_mismatch");
    assert!(
        duplicate["error"]["message"]
            .as_str()
            .unwrap()
            .contains('5'),
        "the refusal must carry received: {duplicate}"
    );

    let ahead = ws.request(&append_request("req_ahead", &upload_id, 9, b"12345"));
    assert_eq!(ahead["error"]["code"], "attachment_offset_mismatch");

    let past_declared = ws.request(&append_request("req_past", &upload_id, 5, &[b'x'; 12]));
    assert_eq!(past_declared["error"]["code"], "attachment_too_large");

    let short_commit = ws.request(&commit_request("req_short", &upload_id, 16));
    assert_eq!(short_commit["error"]["code"], "attachment_size_mismatch");
    assert_eq!(
        fs::read(&partial).unwrap(),
        b"12345",
        "a refused commit must leave the partial exactly as it was"
    );

    // Which is why the client can finish the file it started.
    ws.request(&append_request("req_rest", &upload_id, 5, b"67890"));
    let committed = ws.request(&commit_request("req_commit", &upload_id, 10));
    let path = assert_committed_upload(&committed, &scratch_dir, b"1234567890", "-notes.txt");
    assert_eq!(scratch_entries(&scratch_dir), vec![path]);

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn an_abandoned_upload_is_swept_like_any_other_scratch_file() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let ws_port = pick_free_port();

    // An upload abandoned before an earlier server run ended: both files
    // past the TTL, exactly what a listener restart finds.
    let user_id = unsafe { libc::geteuid() };
    let scratch_dir = runtime_dir.join(format!("herdr-attachments-{user_id}"));
    fs::create_dir_all(&scratch_dir).unwrap();
    let stale = SystemTime::now() - Duration::from_secs(ATTACHMENT_TTL_SECS + 3600);
    let abandoned: Vec<PathBuf> = ["upload-1-0.partial", "upload-1-0.upload"]
        .iter()
        .map(|name| {
            let path = scratch_dir.join(name);
            fs::write(&path, b"abandoned").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(stale)
                .unwrap();
            path
        })
        .collect();
    let fresh = scratch_dir.join("upload-2-0.partial");
    fs::write(&fresh, b"still going").unwrap();

    let child = spawn_herdr_with_config(
        &config_home,
        &runtime_dir,
        &socket_path,
        &websocket_section(ws_port),
    );
    wait_for_socket(&socket_path, PATIENCE);

    let deadline = Instant::now() + Duration::from_secs(5);
    while abandoned.iter().any(|path| path.exists()) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    for path in &abandoned {
        assert!(
            !path.exists(),
            "the sweep must remove an abandoned upload: {}",
            path.display()
        );
    }
    assert!(fresh.exists(), "an upload within the TTL must survive");

    cleanup_spawned_herdr(child, base);
}

#[test]
fn attachment_sweep_removes_expired_files_at_listener_start_and_spares_fresh_ones() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let ws_port = pick_free_port();

    // Plant the scratch dir before the server exists: one file past the TTL,
    // one fresh, exactly what a listener restart finds after downtime.
    let user_id = unsafe { libc::geteuid() };
    let scratch_dir = runtime_dir.join(format!("herdr-attachments-{user_id}"));
    fs::create_dir_all(&scratch_dir).unwrap();
    let expired = scratch_dir.join("attachment-1-0.png");
    fs::write(&expired, b"expired").unwrap();
    fs::File::options()
        .write(true)
        .open(&expired)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(ATTACHMENT_TTL_SECS + 3600))
        .unwrap();
    let fresh = scratch_dir.join("attachment-2-0.png");
    fs::write(&fresh, b"fresh").unwrap();

    let child = spawn_herdr_with_config(
        &config_home,
        &runtime_dir,
        &socket_path,
        &websocket_section(ws_port),
    );
    wait_for_socket(&socket_path, PATIENCE);

    let deadline = Instant::now() + Duration::from_secs(5);
    while expired.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !expired.exists(),
        "the sweep must remove expired files at listener start"
    );
    assert!(fresh.exists(), "the sweep must spare files within the TTL");

    cleanup_spawned_herdr(child, base);
}

#[test]
fn oversize_attachment_requests_die_at_the_unchanged_transport_cap() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let scratch_dir = attachment_scratch_dir(&server);

    // ~900 KiB of payload encodes past the 1 MiB per-message cap. The cap is
    // deliberately untouched, so both transports must refuse the request at
    // the framing layer — no response, no file.
    let oversize_request = format!(
        r#"{{"id":"req_attach_oversize","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
        base64_of(&vec![0u8; 900 * 1024])
    );
    assert!(oversize_request.len() > 1024 * 1024);

    // Unix socket: the server drops the connection without answering. The
    // write itself may fail once the server hangs up mid-payload.
    let mut stream = UnixStream::connect(&server.socket_path).unwrap();
    let written = stream
        .write_all(oversize_request.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush());
    if written.is_ok() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buffer = [0; 8192];
        let mut response = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "Unix socket must close on oversize");
            stream.set_read_timeout(Some(remaining)).unwrap();
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => response.extend_from_slice(&buffer[..count]),
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => break,
                Err(err) if retryable_socket_read(&err) => continue,
                Err(err) => panic!("unexpected unix read failure: {err}"),
            }
        }
        assert!(
            response.is_empty(),
            "an oversize request must get no response, got: {}",
            String::from_utf8_lossy(&response)
        );
    }

    // WebSocket: the listener's message-size limit kills the connection.
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let sent = ws.websocket.send(Message::text(oversize_request.clone()));
    match sent {
        Ok(()) => {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "connection must close on oversize"
                );
                match ws.websocket.read() {
                    Ok(Message::Text(text)) => {
                        panic!("oversize request must not be answered: {text}")
                    }
                    Ok(_) => continue,
                    Err(tungstenite::Error::Io(err)) if retryable_socket_read(&err) => continue,
                    Err(_) => break,
                }
            }
        }
        Err(tungstenite::Error::Io(err)) if is_closed_during_oversize_write(&err) => {}
        Err(err) => panic!("unexpected websocket send failure: {err}"),
    }

    fn is_closed_during_oversize_write(err: &std::io::Error) -> bool {
        matches!(
            err.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::WriteZero
        )
    }

    // The server keeps serving within-cap requests, and nothing landed.
    let png = test_png_bytes();
    let recovered = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_attach_after_oversize","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
            base64_of(&png)
        ),
    );
    assert_eq!(recovered["result"]["type"], "attachment_created");
    assert_eq!(
        scratch_entries(&scratch_dir).len(),
        1,
        "only the within-cap upload may exist"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

/// Where a recorded attachment path is rewritten to live. Neutral and
/// absolute, so the fixture still proves the contract's paste-safe shape
/// without naming the machine that recorded it.
const FIXTURE_SCRATCH_DIR: &str = "/tmp/herdr-attachments";

/// And where its server binary is rewritten to live, for the same reason.
const FIXTURE_SERVER_EXE: &str = "/opt/herdr/herdr";

/// Recorded wire fixture for the mobile repo's fake herdr server — the same
/// discipline as its pane-read recordings: real request/response frames in
/// the `{firstLiveFrameIndex, recording: [{dir, ms, frame}]}` envelope.
///
/// Validate mode (default) checks the committed fixture still matches the
/// contract this branch serves. Record mode re-captures it from a real
/// server over the WebSocket transport:
///
/// ```bash
/// HERDR_UPDATE_ATTACHMENT_FIXTURE=1 just test-one attachment_fixture
/// ```
#[test]
fn attachment_fixture_for_the_mobile_fake_server_is_current() {
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/attachment/attachment-recording.json");

    if std::env::var_os("HERDR_UPDATE_ATTACHMENT_FIXTURE").is_some() {
        let _lock = test_lock();
        record_attachment_fixture(&fixture_path);
        return;
    }

    let content = fs::read_to_string(&fixture_path).unwrap_or_else(|err| {
        panic!(
            "failed to read {}; run `HERDR_UPDATE_ATTACHMENT_FIXTURE=1 just test-one attachment_fixture`: {err}",
            fixture_path.display()
        )
    });
    // A fixture two repositories share may not carry the machine that
    // recorded it: no home or temp root, no per-user scratch dir, no uid.
    for machine_specific in [
        "/private/tmp/",
        "/hws-",
        "herdr-attachments-",
        "/Users/",
        "/home/",
    ] {
        assert!(
            !content.contains(machine_specific),
            "the fixture names the recording machine ({machine_specific}); \
             re-record it so the recorder's normalization applies"
        );
    }

    let fixture: serde_json::Value = serde_json::from_str(&content).unwrap();
    assert_eq!(fixture["firstLiveFrameIndex"], 0);
    let frames = fixture["recording"].as_array().unwrap();
    for entry in frames {
        if let Some(path) = entry["frame"]["result"]["path"].as_str() {
            assert!(
                path.starts_with(&format!("{FIXTURE_SCRATCH_DIR}/")),
                "every recorded attachment path must wear the neutral fixture \
                 scratch dir: {path}"
            );
        }
        if let Some(exe) = entry["frame"]["result"]["exe"].as_str() {
            assert_eq!(exe, FIXTURE_SERVER_EXE);
        }
    }

    let recv_frame = |id: &str| -> &serde_json::Value {
        frames
            .iter()
            .find(|entry| entry["dir"] == "recv" && entry["frame"]["id"] == id)
            .unwrap_or_else(|| panic!("fixture has no recv frame for {id}"))
    };
    let send_frame = |id: &str| -> &serde_json::Value {
        frames
            .iter()
            .find(|entry| entry["dir"] == "send" && entry["frame"]["id"] == id)
            .unwrap_or_else(|| panic!("fixture has no send frame for {id}"))
    };

    assert_eq!(recv_frame("req_ping")["frame"]["result"]["type"], "pong");

    assert!(
        recv_frame("req_ping")["frame"]["result"]["capabilities"]["file_attachments"].is_object(),
        "the pong must declare the file attachment sizes"
    );

    for (id, extension) in [
        ("req_attach_png", ".png"),
        ("req_attach_jpeg", ".jpg"),
        ("req_attach_named", "-crash_report.log"),
    ] {
        let sent = send_frame(id);
        assert_eq!(sent["frame"]["method"], "attachment.create");
        assert!(sent["frame"]["params"]["bytes_b64"].is_string());

        let result = &recv_frame(id)["frame"]["result"];
        assert_eq!(result["type"], "attachment_created");
        let path = result["path"].as_str().unwrap();
        assert!(path.starts_with('/'), "path must be absolute: {path}");
        assert!(!path.contains(' '), "path must be space-free: {path}");
        assert!(path.ends_with(extension), "wrong extension: {path}");
        assert!(result["expires_at"].as_u64().unwrap() > 0);
    }
    assert_eq!(
        send_frame("req_attach_named")["frame"]["params"]["name"],
        "logs/crash report.log"
    );

    // The chunked upload, whole: an id minted once and echoed by every call
    // that follows it.
    let upload_id = recv_frame("req_upload_begin")["frame"]["result"]["upload_id"]
        .as_str()
        .unwrap();
    assert_eq!(
        recv_frame("req_upload_begin")["frame"]["result"]["type"],
        "attachment_upload_started"
    );
    for (index, id) in ["req_upload_append_0", "req_upload_append_1"]
        .iter()
        .enumerate()
    {
        let sent = send_frame(id);
        assert_eq!(sent["frame"]["method"], "attachment.append");
        assert_eq!(sent["frame"]["params"]["upload_id"], upload_id);
        let result = &recv_frame(id)["frame"]["result"];
        assert_eq!(result["type"], "attachment_appended");
        assert!(
            result["received"].as_u64().unwrap() > index as u64,
            "received must grow with every chunk"
        );
    }
    assert_eq!(
        send_frame("req_upload_commit")["frame"]["params"]["upload_id"],
        upload_id
    );
    let committed = &recv_frame("req_upload_commit")["frame"]["result"];
    assert_eq!(committed["type"], "attachment_created");
    let path = committed["path"].as_str().unwrap();
    assert!(!path.contains(' '), "path must be space-free: {path}");
    assert!(path.ends_with("-session.log"), "wrong name: {path}");
    assert!(committed["expires_at"].as_u64().unwrap() > 0);

    assert_eq!(
        recv_frame("req_attach_bad_format")["frame"]["error"]["code"],
        "attachment_unsupported_format"
    );
    assert_eq!(
        recv_frame("req_attach_bad_b64")["frame"]["error"]["code"],
        "invalid_params"
    );
    assert_eq!(
        recv_frame("req_upload_unknown")["frame"]["error"]["code"],
        "attachment_unknown_upload"
    );
}

fn record_attachment_fixture(fixture_path: &Path) {
    let server = start_ws_test_server();
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let mut frames = Vec::new();
    let mut seq = 0u64;
    // A monotonic tick instead of wall-clock keeps the fixture deterministic
    // while preserving order — same convention as the mobile repo captures.
    let mut record = |dir: &str, raw: &str, frames: &mut Vec<serde_json::Value>| {
        let mut frame: serde_json::Value = serde_json::from_str(raw).unwrap();
        // The pong names the running binary's own path. Where the recording
        // machine keeps its build is no part of the contract, and pinning a
        // shared fixture to one checkout only makes it wrong elsewhere.
        if let Some(exe) = frame.pointer_mut("/result/exe") {
            *exe = serde_json::Value::String(FIXTURE_SERVER_EXE.to_string());
        }
        // Same for a stored attachment's path: the contract is the shape of
        // the name the server gives the file, not the temp root and uid of
        // whichever machine happened to record it.
        if let Some(path) = frame.pointer_mut("/result/path") {
            if let Some(basename) = path.as_str().and_then(|path| path.rsplit('/').next()) {
                *path = serde_json::Value::String(format!("{FIXTURE_SCRATCH_DIR}/{basename}"));
            }
        }
        frames.push(serde_json::json!({
            "dir": dir,
            "ms": seq,
            "frame": frame,
        }));
        seq += 1;
    };

    let requests = [
        (r#"{"id":"req_ping","method":"ping","params":{}}"#).to_string(),
        format!(
            r#"{{"id":"req_attach_png","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
            base64_of(&test_png_bytes())
        ),
        format!(
            r#"{{"id":"req_attach_jpeg","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
            base64_of(&test_jpeg_bytes())
        ),
        format!(
            r#"{{"id":"req_attach_named","method":"attachment.create","params":{{"bytes_b64":"{}","name":"logs/crash report.log"}}}}"#,
            base64_of(b"panic: index out of range\n")
        ),
        format!(
            r#"{{"id":"req_attach_bad_format","method":"attachment.create","params":{{"bytes_b64":"{}"}}}}"#,
            base64_of(b"GIF89a not a supported image")
        ),
        (r#"{"id":"req_attach_bad_b64","method":"attachment.create","params":{"bytes_b64":"definitely %% not base64"}}"#)
            .to_string(),
        (r#"{"id":"req_upload_unknown","method":"attachment.append","params":{"upload_id":"upload-nope-0","offset":0,"bytes_b64":"aGk="}}"#)
            .to_string(),
    ];
    for request in requests {
        record("send", &request, &mut frames);
        ws.send(&request);
        let response = ws.read_raw(PATIENCE);
        record("recv", &response, &mut frames);
    }

    // A chunked upload, whose ids only the server can mint, so its requests
    // are built from the answers as they arrive.
    let chunks: [&[u8]; 2] = [b"first half of a session log\n", b"second half\n"];
    let size: usize = chunks.iter().map(|chunk| chunk.len()).sum();
    let begin = begin_request("req_upload_begin", "logs/session.log", size as u64);
    record("send", &begin, &mut frames);
    ws.send(&begin);
    let begun = ws.read_raw(PATIENCE);
    record("recv", &begun, &mut frames);
    let upload_id = serde_json::from_str::<serde_json::Value>(&begun).unwrap()["result"]
        ["upload_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut offset = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        let append = append_request(
            &format!("req_upload_append_{index}"),
            &upload_id,
            offset,
            chunk,
        );
        offset += chunk.len();
        record("send", &append, &mut frames);
        ws.send(&append);
        let response = ws.read_raw(PATIENCE);
        record("recv", &response, &mut frames);
    }

    let commit = commit_request("req_upload_commit", &upload_id, size as u64);
    record("send", &commit, &mut frames);
    ws.send(&commit);
    let response = ws.read_raw(PATIENCE);
    record("recv", &response, &mut frames);

    let fixture = serde_json::json!({
        "firstLiveFrameIndex": 0,
        "recording": frames,
    });
    fs::create_dir_all(fixture_path.parent().unwrap()).unwrap();
    fs::write(
        fixture_path,
        format!("{}\n", serde_json::to_string_pretty(&fixture).unwrap()),
    )
    .unwrap();

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn server_stop_over_websocket_stops_the_server() {
    let _lock = test_lock();
    let mut server = start_ws_test_server();

    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    // Only this test's own running server may answer the stop, so the exit
    // below is attributable to it and not to a sibling on a reused port.
    assert!(
        server.child.child.try_wait().unwrap().is_none(),
        "this test's server exited before server.stop was sent"
    );
    let stopped = ws.request(r#"{"id":"req_stop","method":"server.stop","params":{}}"#);
    assert_eq!(stopped["result"]["type"], "ok", "{stopped}");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if server.child.child.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "server.stop over the websocket did not stop the server"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        TcpStream::connect(server.ws_addr).is_err(),
        "the websocket listener outlived the stopped server"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn websocket_handshake_is_rejected_without_a_valid_token() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    // Missing token.
    let err = tungstenite::connect(format!("ws://{}", server.ws_addr)).unwrap_err();
    match err {
        tungstenite::Error::Http(response) => assert_eq!(response.status().as_u16(), 401),
        other => panic!("expected http 401, got: {other:?}"),
    }

    // Wrong token.
    let mut request = format!("ws://{}", server.ws_addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        tungstenite::http::header::AUTHORIZATION,
        "Bearer definitely-wrong".parse().unwrap(),
    );
    let err = tungstenite::connect(request).unwrap_err();
    match err {
        tungstenite::Error::Http(response) => assert_eq!(response.status().as_u16(), 401),
        other => panic!("expected http 401, got: {other:?}"),
    }

    // The server keeps serving authorized clients afterwards.
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let pong = ws.request(r#"{"id":"req_after_401","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    cleanup_spawned_herdr(server.child, server.base);
}

// ---- Pairing CLI ----

struct PairOutcome {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

/// Run `herdr pair` against the same config dir and API socket a spawned
/// test server uses, with inherited herdr overrides cleared.
fn run_pair_cli(config_home: &Path, runtime_dir: &Path, socket_path: &Path) -> PairOutcome {
    let output = crate::support::herdr_command()
        .arg("pair")
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("HERDR_SOCKET_PATH", socket_path)
        .env_remove("HERDR_CONFIG_PATH")
        .env_remove("HERDR_CLIENT_SOCKET_PATH")
        .env_remove("HERDR_ENV")
        .output()
        .expect("run herdr pair");
    PairOutcome {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    }
}

fn minted_token_from_pair_stdout(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("token ")
                .map(|token| token.trim().to_string())
        })
        .unwrap_or_else(|| panic!("pair output must contain a token line:\n{stdout}"))
}

/// The stored token survives for the next server start. The pair CLI writes
/// the config dir matching its build profile, so accept either variant.
fn stored_config_contains(config_home: &Path, needle: &str) -> bool {
    ["herdr", "herdr-dev"].iter().any(|dir| {
        fs::read_to_string(config_home.join(dir).join("config.toml"))
            .is_ok_and(|content| content.contains(needle))
    })
}

fn expect_handshake_rejected(addr: SocketAddr, token: &str) {
    let mut request = format!("ws://{addr}").into_client_request().unwrap();
    request.headers_mut().insert(
        tungstenite::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    match tungstenite::connect(request).unwrap_err() {
        tungstenite::Error::Http(response) => assert_eq!(response.status().as_u16(), 401),
        other => panic!("expected http 401 for token {token:?}, got: {other:?}"),
    }
}

#[test]
fn pair_cli_rotates_the_token_and_the_live_listener_enforces_it() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let config_home = server.base.join("config");
    let runtime_dir = server.base.join("runtime");

    // Baseline: the initially configured token authenticates.
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let pong = ws.request(r#"{"id":"req_pair_base","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    let pair = run_pair_cli(&config_home, &runtime_dir, &server.socket_path);
    assert_eq!(
        pair.exit_code, 0,
        "stdout:\n{}\nstderr:\n{}",
        pair.stdout, pair.stderr
    );
    let minted = minted_token_from_pair_stdout(&pair.stdout);

    // The payload carries the endpoint, token, and configured server name in
    // connectable form, plus a terminal QR rendering of the same URL.
    assert!(
        pair.stdout.contains(&format!(
            "ws://{}/?token={minted}&name={TEST_SERVER_NAME}",
            server.ws_addr
        )),
        "payload url missing:\n{}",
        pair.stdout
    );
    // The plaintext endpoint stays bare: no token, no name.
    let endpoint_line = pair
        .stdout
        .lines()
        .find(|line| line.trim_start().starts_with("endpoint"))
        .unwrap_or_else(|| panic!("plaintext endpoint missing:\n{}", pair.stdout));
    assert_eq!(
        endpoint_line.trim(),
        format!("endpoint  ws://{}", server.ws_addr)
    );
    assert!(
        pair.stdout.contains('█') || pair.stdout.contains('▀') || pair.stdout.contains('▄'),
        "terminal qr missing:\n{}",
        pair.stdout
    );

    // The freshly minted token authenticates against the live listener; the
    // previous token is rejected without a server restart.
    expect_handshake_rejected(server.ws_addr, TEST_TOKEN);
    let mut ws = WsClient::connect(server.ws_addr, &minted);
    let pong = ws.request(r#"{"id":"req_pair_new","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    // Re-running rotates again: the earlier mint stops authenticating.
    let second = run_pair_cli(&config_home, &runtime_dir, &server.socket_path);
    assert_eq!(second.exit_code, 0, "stderr:\n{}", second.stderr);
    let minted_again = minted_token_from_pair_stdout(&second.stdout);
    assert_ne!(minted, minted_again);

    expect_handshake_rejected(server.ws_addr, &minted);
    let mut ws = WsClient::connect(server.ws_addr, &minted_again);
    let pong = ws.request(r#"{"id":"req_pair_second","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    // The rotation is persisted: only the latest token is stored.
    assert!(stored_config_contains(&config_home, &minted_again));
    assert!(!stored_config_contains(&config_home, &minted));

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn pair_cli_explains_required_config_when_listener_is_not_configured() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    for dir in ["herdr", "herdr-dev"] {
        fs::create_dir_all(config_home.join(dir)).unwrap();
        fs::write(
            config_home.join(dir).join("config.toml"),
            "onboarding = false\n",
        )
        .unwrap();
    }
    fs::create_dir_all(&runtime_dir).unwrap();

    let pair = run_pair_cli(&config_home, &runtime_dir, &runtime_dir.join("herdr.sock"));

    assert_ne!(pair.exit_code, 0, "stdout:\n{}", pair.stdout);
    assert!(
        pair.stderr.contains("[websocket_api]") && pair.stderr.contains("bind"),
        "explanation must name the required config:\n{}",
        pair.stderr
    );
    assert!(
        !pair.stdout.contains("ws://") && !pair.stdout.contains("token"),
        "no payload may be printed without a configured listener:\n{}",
        pair.stdout
    );

    cleanup_test_base(&base);
}

#[test]
fn pair_cli_provisions_the_token_before_the_first_server_start() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let port = pick_free_port();
    for dir in ["herdr", "herdr-dev"] {
        fs::create_dir_all(config_home.join(dir)).unwrap();
        fs::write(
            config_home.join(dir).join("config.toml"),
            format!("onboarding = false\n[websocket_api]\nbind = \"127.0.0.1:{port}\"\n"),
        )
        .unwrap();
    }
    fs::create_dir_all(&runtime_dir).unwrap();

    let pair = run_pair_cli(&config_home, &runtime_dir, &runtime_dir.join("herdr.sock"));

    assert_eq!(pair.exit_code, 0, "stderr:\n{}", pair.stderr);
    let minted = minted_token_from_pair_stdout(&pair.stdout);
    // No configured name: the URL still carries one — the hostname default.
    assert!(pair
        .stdout
        .contains(&format!("ws://127.0.0.1:{port}/?token={minted}&name=")));
    assert!(
        pair.stdout.contains("No running herdr server"),
        "must say the token applies at next start:\n{}",
        pair.stdout
    );
    assert!(stored_config_contains(&config_home, &minted));

    cleanup_test_base(&base);
}

#[test]
fn no_websocket_config_opens_no_port_and_keeps_unix_socket_working() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let probe_port = pick_free_port();

    let child = spawn_herdr_with_config(&config_home, &runtime_dir, &socket_path, "");
    wait_for_socket(&socket_path, PATIENCE);

    let pong = unix_request(
        &socket_path,
        r#"{"id":"req_default_ping","method":"ping","params":{}}"#,
    );
    assert_eq!(pong["result"]["type"], "pong");

    let refused = TcpStream::connect(format!("127.0.0.1:{probe_port}"));
    assert!(
        refused.is_err(),
        "no listener may appear on an unconfigured port"
    );

    #[cfg(target_os = "linux")]
    {
        let pid = child.pid().expect("spawned server pid");
        assert_eq!(
            listening_tcp_local_ports(pid),
            Vec::<u16>::new(),
            "an unconfigured server must own no listening tcp sockets"
        );
    }

    cleanup_spawned_herdr(child, base);
}

#[cfg(target_os = "linux")]
#[test]
fn websocket_listener_owns_exactly_the_configured_port() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let pid = server.child.pid().expect("spawned server pid");
    assert_eq!(
        listening_tcp_local_ports(pid),
        vec![server.ws_addr.port()],
        "the configured websocket port must be the only listening tcp socket"
    );

    cleanup_spawned_herdr(server.child, server.base);
}

/// Ports of TCP sockets in LISTEN state owned by `pid`, from /proc.
#[cfg(target_os = "linux")]
fn listening_tcp_local_ports(pid: u32) -> Vec<u16> {
    use std::collections::HashSet;

    let mut socket_inodes = HashSet::new();
    for entry in fs::read_dir(format!("/proc/{pid}/fd")).expect("read process fds") {
        let Ok(entry) = entry else { continue };
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy().to_string();
        if let Some(inode) = target
            .strip_prefix("socket:[")
            .and_then(|rest| rest.strip_suffix(']'))
        {
            socket_inodes.insert(inode.to_string());
        }
    }

    let mut ports = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(content) = fs::read_to_string(table) else {
            continue;
        };
        for line in content.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 {
                continue;
            }
            let listen_state = fields[3] == "0A";
            if !listen_state || !socket_inodes.contains(fields[9]) {
                continue;
            }
            if let Some((_, port_hex)) = fields[1].rsplit_once(':') {
                if let Ok(port) = u16::from_str_radix(port_hex, 16) {
                    ports.push(port);
                }
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

// ---- The credential registry ----
//
// The verbs are served on the connection thread, the one place both
// transports pass through, so these tests drive them over the Unix socket
// and the WebSocket alike and compare the payloads. What differs between the
// transports is only who the caller is: a WebSocket connection acts as the
// credential it presented at the handshake, while the local socket owner
// acts with managing authority (and may name a credential explicitly, which
// is how limited-tier behavior is reachable there at all).

fn mint_request(id: &str, label: &str) -> String {
    format!(r#"{{"id":"{id}","method":"credential.mint","params":{{"label":"{label}"}}}}"#)
}

fn list_request(id: &str) -> String {
    format!(r#"{{"id":"{id}","method":"credential.list","params":{{}}}}"#)
}

fn revoke_request(id: &str, credential_id: &str) -> String {
    format!(
        r#"{{"id":"{id}","method":"credential.revoke","params":{{"credential_id":"{credential_id}"}}}}"#
    )
}

fn minted_credential(response: &serde_json::Value) -> (String, String) {
    assert_eq!(
        response["result"]["type"], "credential_minted",
        "expected a mint, got: {response}"
    );
    (
        response["result"]["credential"]["credential_id"]
            .as_str()
            .expect("minted credential id")
            .to_string(),
        response["result"]["token"]
            .as_str()
            .expect("minted token")
            .to_string(),
    )
}

fn listed_ids(response: &serde_json::Value) -> Vec<String> {
    response["result"]["credentials"]
        .as_array()
        .unwrap_or_else(|| panic!("expected a credential list, got: {response}"))
        .iter()
        .map(|credential| credential["credential_id"].as_str().unwrap().to_string())
        .collect()
}

/// A listing minus its live clock. `last_seen_unix` moves with every
/// request — the connection that asks is itself observed — so the two
/// transports can only be compared on the facts that hold still.
fn without_last_seen(response: &serde_json::Value) -> serde_json::Value {
    let mut value = response.clone();
    if let Some(credentials) = value["result"]["credentials"].as_array_mut() {
        for credential in credentials {
            credential
                .as_object_mut()
                .expect("credential object")
                .remove("last_seen_unix");
        }
    }
    value
}

fn registry_file_path(config_home: &Path) -> PathBuf {
    let app_dir = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    config_home.join(app_dir).join("credentials.json")
}

#[test]
fn credential_verbs_answer_identically_over_unix_socket_and_websocket() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    // The capability rides the pong, and the pong stays byte-identical
    // across transports. `protocol` is unchanged: the verbs are additive.
    let ping = r#"{"id":"req_credential_cap","method":"ping","params":{}}"#;
    let mut unix_reader = JsonLineReader::connect(&server.socket_path);
    unix_reader.send_line(ping);
    let unix_raw = unix_reader.read_raw_line(PATIENCE);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    ws.send(ping);
    let ws_raw = ws.read_raw(PATIENCE);
    assert_eq!(
        transport_neutral_raw_pong(&unix_raw),
        ws_raw,
        "raw pong payloads must be identical"
    );
    let pong: serde_json::Value = serde_json::from_str(&ws_raw).unwrap();
    assert_eq!(pong["result"]["capabilities"]["credential_registry"], true);

    // Minting works from either transport and never returns a stored secret
    // twice: the token appears in the mint response and nowhere else.
    let over_socket = unix_request(
        &server.socket_path,
        &mint_request("req_mint_socket", "over-socket"),
    );
    let over_websocket = ws.request(&mint_request("req_mint_ws", "over-websocket"));
    let (socket_id, socket_token) = minted_credential(&over_socket);
    let (ws_id, ws_token) = minted_credential(&over_websocket);
    assert_ne!(socket_id, ws_id);
    assert_ne!(socket_token, ws_token);
    for (label, response) in [
        ("over-socket", &over_socket),
        ("over-websocket", &over_websocket),
    ] {
        assert_eq!(response["result"]["credential"]["tier"], "limited");
        assert_eq!(response["result"]["credential"]["label"], label);
        assert!(
            response["result"]["credential"]["created_at_unix"]
                .as_u64()
                .is_some_and(|created| created > 0),
            "{response}"
        );
        assert!(
            response["result"]["credential"]
                .get("last_seen_unix")
                .is_none(),
            "an unused credential has no last-seen: {response}"
        );
        assert_eq!(
            response["result"]["token"].as_str().map(str::len),
            Some(43),
            "{response}"
        );
    }

    // One registry, whichever transport asks.
    let list = list_request("req_credential_list");
    let unix_list = unix_request(&server.socket_path, &list);
    let ws_list = ws.request(&list);
    assert_eq!(without_last_seen(&unix_list), without_last_seen(&ws_list));
    let ids = listed_ids(&unix_list);
    assert_eq!(ids.len(), 3, "managing plus both mints: {unix_list}");
    assert_eq!(unix_list["result"]["credentials"][0]["tier"], "managing");
    assert!(ids.contains(&socket_id) && ids.contains(&ws_id), "{ids:?}");
    // Listing reports credentials, never their tokens.
    assert!(!unix_list.to_string().contains(&socket_token));
    assert!(!unix_list.to_string().contains(&ws_token));

    // A revoke over one transport is live on the other, and the second
    // attempt is refused identically — refusals carry no clocks, so these
    // payloads compare whole.
    let revoke = revoke_request("req_credential_revoke", &ws_id);
    let revoked = unix_request(&server.socket_path, &revoke);
    assert_eq!(revoked["result"]["type"], "credential_revoked");
    assert_eq!(revoked["result"]["revoked"], serde_json::json!([ws_id]));
    let unix_again = unix_request(&server.socket_path, &revoke);
    let ws_again = ws.request(&revoke);
    assert_eq!(unix_again["error"]["code"], "credential_not_found");
    assert_eq!(unix_again, ws_again);

    // revoke_all ends every limited credential at once and keeps managing.
    ws.request(&mint_request("req_mint_extra", "extra"));
    let revoke_all =
        r#"{"id":"req_credential_revoke_all","method":"credential.revoke_all","params":{}}"#;
    let all = unix_request(&server.socket_path, revoke_all);
    assert_eq!(all["result"]["type"], "credential_revoked");
    assert_eq!(
        all["result"]["revoked"].as_array().map(Vec::len),
        Some(2),
        "the surviving mints must end together: {all}"
    );
    let after = ws.request(revoke_all);
    assert_eq!(
        after["result"]["revoked"],
        serde_json::json!([]),
        "a second revoke_all has nothing left to end: {after}"
    );
    let remaining = unix_request(&server.socket_path, &list_request("req_credential_left"));
    assert_eq!(listed_ids(&remaining).len(), 1, "{remaining}");
    assert_eq!(remaining["result"]["credentials"][0]["tier"], "managing");

    // The managing credential is untouched by any of it.
    let pong = ws.request(r#"{"id":"req_credential_still","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn a_limited_credential_drives_the_pane_api_but_cannot_manage_the_registry() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let mut managing = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let minted = managing.request(&mint_request("req_link_mint", "desk browser"));
    let (limited_id, limited_token) = minted_credential(&minted);
    let peer = managing.request(&mint_request("req_link_peer", "other browser"));
    let (peer_id, _peer_token) = minted_credential(&peer);

    // A minted credential connects and drives the whole pane API — the same
    // payload the managing credential gets. That is what "limited" does not
    // mean: it is limited in authority over the registry, nothing else.
    let mut limited = WsClient::connect(server.ws_addr, &limited_token);
    let pane_list = r#"{"id":"req_link_panes","method":"pane.list","params":{}}"#;
    assert_eventually_identical(
        "pane.list for a limited credential",
        || managing.request(pane_list),
        || limited.request(pane_list),
    );

    // Every management verb is refused with a code, not a silence.
    for request in [
        mint_request("req_link_mint_denied", "peer"),
        list_request("req_link_list_denied"),
        revoke_request("req_link_revoke_denied", &peer_id),
    ] {
        let refused = limited.request(&request);
        assert_eq!(
            refused["error"]["code"], "credential_forbidden",
            "limited credentials may not manage the registry: {refused}"
        );
    }
    // ...and the peer it tried to revoke is still standing.
    let listed = managing.request(&list_request("req_link_after_denied"));
    assert!(listed_ids(&listed).contains(&peer_id), "{listed}");

    // The connection cannot claim to be someone else, either.
    let impersonation = limited.request(&format!(
        r#"{{"id":"req_link_impersonate","method":"credential.list","params":{{"acting_token":"{TEST_TOKEN}"}}}}"#
    ));
    assert_eq!(impersonation["error"]["code"], "invalid_params");

    // Self-revoke is the one management act a limited credential may do, and
    // it ends that credential's access on its very next request — the code
    // a client keys its wipe-and-relink path on.
    let goodbye = limited
        .request(r#"{"id":"req_link_self_revoke","method":"credential.revoke","params":{}}"#);
    assert_eq!(
        goodbye["result"]["revoked"],
        serde_json::json!([limited_id]),
        "{goodbye}"
    );
    let refused = limited.request(r#"{"id":"req_link_after_self","method":"ping","params":{}}"#);
    assert_eq!(refused["error"]["code"], "credential_revoked", "{refused}");
    // Coming back gets the same verdict rather than a silent rejection —
    // a browser cannot read a 401, so revocation has to be sayable.
    let mut returning = WsClient::connect(server.ws_addr, &limited_token);
    let refused = returning.request(r#"{"id":"req_link_return","method":"ping","params":{}}"#);
    assert_eq!(refused["error"]["code"], "credential_revoked", "{refused}");

    // The phone is untouched by the browser logging itself out.
    let pong = managing.request(r#"{"id":"req_link_phone","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    cleanup_spawned_herdr(server.child, server.base);
}

/// Revoking must reach a browser that is sitting on an open subscription,
/// not just refuse its next request: "log that browser out" has to mean the
/// browser goes dark wherever it is.
#[test]
fn revoking_a_credential_ends_the_stream_it_already_holds() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let mut managing = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let minted = managing.request(&mint_request("req_stream_mint", "browser"));
    let (limited_id, limited_token) = minted_credential(&minted);

    let mut limited = WsClient::connect(server.ws_addr, &limited_token);
    let ack = limited.request(
        r#"{"id":"req_stream_sub","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.focused"}],"live_only":true}}"#,
    );
    assert_eq!(ack["result"]["type"], "subscription_started");

    let revoked = unix_request(
        &server.socket_path,
        &revoke_request("req_stream_revoke", &limited_id),
    );
    assert_eq!(
        revoked["result"]["revoked"],
        serde_json::json!([limited_id])
    );

    // The browser must be told *why* its stream ended. A bare close is what
    // transient trouble looks like, so the verdict has to arrive as JSON
    // before the socket goes.
    let verdict = limited.read_json(PATIENCE);
    assert_eq!(
        verdict["error"]["code"], "credential_revoked",
        "a revoked stream must carry its verdict: {verdict}"
    );
    wait_for_websocket_close(&mut limited.websocket, Duration::from_secs(5));

    cleanup_spawned_herdr(server.child, server.base);
}

/// The Unix socket has no handshake, so a caller there names the credential
/// it acts as. That is the transport's own affordance — owning the socket
/// file is already full authority — and it is what makes the tier rules
/// observable over both transports.
#[test]
fn tier_rules_and_last_seen_hold_over_the_unix_socket_too() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let minted = unix_request(
        &server.socket_path,
        &mint_request("req_socket_mint", "socket browser"),
    );
    let (limited_id, limited_token) = minted_credential(&minted);
    let peer = unix_request(
        &server.socket_path,
        &mint_request("req_socket_peer", "peer"),
    );
    let (peer_id, _peer_token) = minted_credential(&peer);

    // Last-seen is server-observed: absent until the credential is used,
    // and reported through list afterwards.
    let before = unix_request(&server.socket_path, &list_request("req_socket_before"));
    let entry_before = before["result"]["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|credential| credential["credential_id"] == limited_id.as_str())
        .cloned()
        .expect("minted credential is listed");
    assert!(entry_before.get("last_seen_unix").is_none(), "{before}");

    // Acting as the limited credential, every management verb is refused.
    for params in [
        format!(r#"{{"label":"nope","acting_token":"{limited_token}"}}"#),
        format!(r#"{{"acting_token":"{limited_token}"}}"#),
        format!(r#"{{"credential_id":"{peer_id}","acting_token":"{limited_token}"}}"#),
    ]
    .iter()
    .zip(["credential.mint", "credential.list", "credential.revoke"])
    .map(|(params, method)| {
        format!(r#"{{"id":"req_socket_denied","method":"{method}","params":{params}}}"#)
    }) {
        let refused = unix_request(&server.socket_path, &params);
        assert_eq!(
            refused["error"]["code"], "credential_forbidden",
            "{params} -> {refused}"
        );
    }

    let mut limited = WsClient::connect(server.ws_addr, &limited_token);
    let pong = limited.request(r#"{"id":"req_socket_use","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["type"], "pong");

    let after = unix_request(&server.socket_path, &list_request("req_socket_after"));
    let entry_after = after["result"]["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|credential| credential["credential_id"] == limited_id.as_str())
        .cloned()
        .expect("minted credential is still listed");
    let last_seen = entry_after["last_seen_unix"]
        .as_u64()
        .unwrap_or_else(|| panic!("a used credential reports last-seen: {after}"));
    assert!(
        last_seen >= entry_after["created_at_unix"].as_u64().unwrap(),
        "{after}"
    );

    // Self-revoke works over this transport too, and only for itself.
    let goodbye = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_socket_self","method":"credential.revoke","params":{{"acting_token":"{limited_token}"}}}}"#
        ),
    );
    assert_eq!(
        goodbye["result"]["revoked"],
        serde_json::json!([limited_id])
    );
    let gone = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_socket_gone","method":"credential.list","params":{{"acting_token":"{limited_token}"}}}}"#
        ),
    );
    assert_eq!(gone["error"]["code"], "credential_revoked", "{gone}");
    let survivors = unix_request(&server.socket_path, &list_request("req_socket_survivors"));
    assert!(listed_ids(&survivors).contains(&peer_id), "{survivors}");

    cleanup_spawned_herdr(server.child, server.base);
}

/// The registry is runtime state beside the session: a restart keeps every
/// credential, `herdr pair` rotates the managing credential alone, and
/// config.toml learns nothing about any of it.
#[test]
fn the_registry_survives_restart_and_a_repair_rotates_only_the_managing_credential() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let config_home = server.base.join("config");
    let runtime_dir = server.base.join("runtime");
    let ws_port = server.ws_addr.port();

    let mut managing = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let first = managing.request(&mint_request("req_persist_first", "phone-linked"));
    let (first_id, first_token) = minted_credential(&first);
    let second = managing.request(&mint_request("req_persist_second", "desk"));
    let (second_id, second_token) = minted_credential(&second);
    let managing_id_before =
        listed_ids(&managing.request(&list_request("req_persist_before")))[0].clone();

    // Nothing about the registry lives in config.toml, and the file beside
    // the session holds fingerprints rather than credentials.
    for needle in [&first_id, &first_token, &second_id, &second_token] {
        assert!(
            !stored_config_contains(&config_home, needle),
            "config.toml must not learn about the registry: {needle}"
        );
    }
    let registry_path = registry_file_path(&config_home);
    let stored = fs::read_to_string(&registry_path)
        .unwrap_or_else(|err| panic!("registry at {}: {err}", registry_path.display()));
    assert!(stored.contains(&first_id), "{stored}");
    for token in [&first_token, &second_token, &TEST_TOKEN.to_string()] {
        assert!(
            !stored.contains(token),
            "the registry stores no tokens: {stored}"
        );
    }

    // Restart the server on the same config, socket, and port.
    drop(managing);
    drop(server.child);
    let child = spawn_herdr_with_launch(
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        &config_home,
        &runtime_dir,
        Some(&server.socket_path),
        None,
        &websocket_section(ws_port),
        &[],
    );
    wait_for_socket(&server.socket_path, PATIENCE);
    wait_for_ws_listener(server.ws_addr, PATIENCE);

    let restarted = unix_request(&server.socket_path, &list_request("req_persist_restart"));
    let ids = listed_ids(&restarted);
    assert!(
        ids.contains(&first_id) && ids.contains(&second_id),
        "every credential survives a restart: {restarted}"
    );
    let mut limited = WsClient::connect(server.ws_addr, &first_token);
    assert_eq!(
        limited.request(r#"{"id":"req_persist_use","method":"ping","params":{}}"#)["result"]
            ["type"],
        "pong"
    );

    // Re-pairing mints a new managing credential. The old pairing token
    // stops authenticating; every limited credential stands.
    let pair = run_pair_cli(&config_home, &runtime_dir, &server.socket_path);
    assert_eq!(pair.exit_code, 0, "stderr:\n{}", pair.stderr);
    let rotated = minted_token_from_pair_stdout(&pair.stdout);
    expect_handshake_rejected(server.ws_addr, TEST_TOKEN);

    let mut repaired = WsClient::connect(server.ws_addr, &rotated);
    let listed = repaired.request(&list_request("req_persist_rotated"));
    let ids = listed_ids(&listed);
    assert_eq!(listed["result"]["credentials"][0]["tier"], "managing");
    assert_ne!(
        ids[0], managing_id_before,
        "a re-pair starts a new managing credential: {listed}"
    );
    assert!(
        ids.contains(&first_id) && ids.contains(&second_id),
        "limited credentials survive a rotation: {listed}"
    );
    for token in [&first_token, &second_token] {
        let mut survivor = WsClient::connect(server.ws_addr, token);
        assert_eq!(
            survivor.request(r#"{"id":"req_persist_survivor","method":"ping","params":{}}"#)
                ["result"]["type"],
            "pong"
        );
    }

    cleanup_spawned_herdr(child, server.base);
}

/// A server that predates the registry cannot parse the verbs at all: the
/// method is unknown, so it answers `invalid_request` with an empty response
/// id, on either transport. That refusal — not a timeout, not a silence — is
/// what capability absence looks like to a client.
#[test]
fn an_unknown_credential_verb_is_refused_the_way_an_older_server_refuses_all_of_them() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let request = r#"{"id":"req_unknown_verb","method":"credential.unheard_of","params":{}}"#;
    let unix_response = unix_request(&server.socket_path, request);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let ws_response = ws.request(request);

    assert_eq!(unix_response, ws_response);
    // An unknown method is a request that fails to decode, so both transports
    // refuse it as invalid, echoing the id they recovered from it.
    assert_eq!(unix_response["id"], "req_unknown_verb");
    assert_eq!(unix_response["error"]["code"], "invalid_request");

    cleanup_spawned_herdr(server.child, server.base);
}

/// The revocation-discovery contract: a linked browser must be able to tell
/// "my credential was revoked" (wipe, return to the QR) from "transient
/// trouble" (retry, change nothing). A browser cannot read a handshake's
/// HTTP status, so the verdict has to arrive as JSON on an established
/// connection — on reconnect as much as mid-session.
#[test]
fn a_revoked_browser_is_told_so_on_reconnect_over_both_transports() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let mut managing = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let minted = managing.request(&mint_request("req_wipe_mint", "browser"));
    let (limited_id, limited_token) = minted_credential(&minted);

    let revoked = unix_request(
        &server.socket_path,
        &revoke_request("req_wipe_revoke", &limited_id),
    );
    assert_eq!(
        revoked["result"]["revoked"],
        serde_json::json!([limited_id])
    );

    // WebSocket: the handshake is accepted so the verdict can be delivered,
    // and every request gets it — no pane data, no subscription, no state.
    for request in [
        r#"{"id":"req_wipe_panes","method":"pane.list","params":{}}"#,
        r#"{"id":"req_wipe_sub","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.focused"}]}}"#,
    ] {
        let mut returning = WsClient::connect(server.ws_addr, &limited_token);
        let refused = returning.request(request);
        assert_eq!(
            refused["error"]["code"], "credential_revoked",
            "{request} -> {refused}"
        );
        assert!(refused.get("result").is_none(), "{refused}");
    }

    // The verdict is terminal: the socket closes after it.
    let mut returning = WsClient::connect(server.ws_addr, &limited_token);
    let refused = returning.request(r#"{"id":"req_wipe_ping","method":"ping","params":{}}"#);
    assert_eq!(refused["error"]["code"], "credential_revoked", "{refused}");
    assert_eq!(refused["id"], "req_wipe_ping");
    wait_for_websocket_close(&mut returning.websocket, Duration::from_secs(5));

    // Unix socket: the same verdict, by the same code.
    let refused = unix_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"req_wipe_socket","method":"credential.list","params":{{"acting_token":"{limited_token}"}}}}"#
        ),
    );
    assert_eq!(refused["error"]["code"], "credential_revoked", "{refused}");

    // A token this server never minted stays an opaque rejection: only a
    // credential the server actually revoked earns the verdict.
    expect_handshake_rejected(server.ws_addr, "never-minted-token-000");

    cleanup_spawned_herdr(server.child, server.base);
}

/// A server that plain `herdr` starts in the background declares the same
/// capabilities on both transports, or a client reads a capable server as one
/// too old to link against. It is not a child of this test, so the cleanup
/// must stop it too.
#[test]
fn a_client_started_server_advertises_the_credential_registry_capability() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let ws_port = pick_free_port();
    let ws_addr: SocketAddr = format!("127.0.0.1:{ws_port}").parse().unwrap();

    let child = spawn_herdr_with_launch_mode(
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        &config_home,
        &runtime_dir,
        Some(&socket_path),
        None,
        &websocket_section(ws_port),
        &[],
        LaunchMode::Client,
    );
    wait_for_socket(&socket_path, Duration::from_secs(10));
    wait_for_ws_listener(ws_addr, Duration::from_secs(10));

    let ping = r#"{"id":"req_client_started_cap","method":"ping","params":{}}"#;
    let unix_response = unix_request(&socket_path, ping);
    let mut ws = WsClient::connect(ws_addr, TEST_TOKEN);
    let ws_response = ws.request(ping);

    assert_eq!(
        transport_neutral_pong(unix_response.clone()),
        ws_response,
        "both transports declare the same capabilities on a client-started server"
    );
    assert_eq!(
        unix_response["result"]["capabilities"]["credential_registry"], true,
        "{unix_response}"
    );

    // And the verbs actually work there.
    let minted = unix_request(
        &socket_path,
        &mint_request("req_client_started_mint", "browser"),
    );
    assert_eq!(minted["result"]["credential"]["tier"], "limited");

    cleanup_spawned_herdr(child, base);
    // The listener is the evidence the background server is gone; asking the
    // cleanup's own process sweep would ask the instrument that missed it.
    assert!(
        support::wait_until(Duration::from_secs(3), Duration::from_millis(50), || {
            TcpStream::connect(ws_addr).is_err()
        }),
        "the server plain herdr started still listens at {ws_addr} after its test"
    );
}

/// A model listing still running when the server stops dies with it. The
/// listing leads a session of its own, so the server's exit does not reach
/// it, and it would go on running pi and writing into the server's temporary
/// directory after the server is gone.
#[test]
fn a_model_listing_still_running_when_the_server_stops_dies_with_it() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    let home = base.join("home");
    let pi_dir = home.join("pi-config");
    let shell_bin_dir = home.join("shell-bin");
    fs::create_dir_all(&pi_dir).unwrap();
    fs::create_dir_all(&shell_bin_dir).unwrap();
    // pi lists from the pane shell, a login sh here, whose startup file puts
    // this pi first. It records its pid and never finishes on its own.
    fs::write(
        home.join(".profile"),
        "export PATH=\"$HOME/shell-bin:$PATH\"\n",
    )
    .unwrap();
    let fake_pi = shell_bin_dir.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\necho $$ > \"$HOME/listing.pid\"\nexec sleep 30\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut spawned = spawn_herdr_with_config_and_env(
        &config_home,
        &runtime_dir,
        &socket_path,
        "[terminal]\nshell_mode = \"login\"\n",
        &[
            ("HOME", home.to_str().unwrap()),
            ("PI_CODING_AGENT_DIR", pi_dir.to_str().unwrap()),
        ],
    );
    wait_for_socket(&socket_path, Duration::from_secs(10));
    let pid_file = home.join("listing.pid");
    support::wait_for_file(&pid_file, Duration::from_secs(10));
    assert!(support::wait_until(
        Duration::from_secs(2),
        Duration::from_millis(20),
        || fs::read_to_string(&pid_file).is_ok_and(|text| text.ends_with('\n'))
    ));
    let listing: libc::pid_t = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 only checks that the process exists.
    assert_eq!(
        unsafe { libc::kill(listing, 0) },
        0,
        "the listing is running"
    );
    // The server takes SIGTERM as a stop only once its event loop runs, which
    // starts after the listing; until then the signal ends it outright. An
    // answer from the loop shows it is running.
    let snapshot = unix_request(
        &socket_path,
        r#"{"id":"loop_running","method":"session.snapshot","params":{}}"#,
    );
    assert!(snapshot.get("result").is_some(), "{snapshot}");

    support::stop_spawned_herdr(&mut *spawned.child);
    spawned.child.wait().unwrap();
    assert!(
        support::wait_until(Duration::from_secs(3), Duration::from_millis(20), || {
            // SAFETY: signal 0 only checks that the process exists.
            let status = unsafe { libc::kill(listing, 0) };
            status != 0
        }),
        "the listing (pid {listing}) outlived the server"
    );
    cleanup_spawned_herdr(spawned, base);
}

/// The stolen-phone case, end to end: `credential.revoke_all` logs every
/// linked browser out at once, and every one of them must be able to find
/// that out. A revocation store that forgot the oldest of a batch would
/// leave those browsers retrying against a silent rejection forever.
#[test]
fn revoke_all_leaves_every_logged_out_browser_able_to_learn_it() {
    let _lock = test_lock();
    let server = start_ws_test_server();
    let mut managing = WsClient::connect(server.ws_addr, TEST_TOKEN);

    // Comfortably more than any per-batch limit the registry has ever had.
    let mut tokens = Vec::new();
    for index in 0..70 {
        let minted = managing.request(&mint_request(
            &format!("req_bulk_mint_{index}"),
            &format!("browser {index}"),
        ));
        let (_id, token) = minted_credential(&minted);
        tokens.push(token);
    }

    let ended = unix_request(
        &server.socket_path,
        r#"{"id":"req_bulk_revoke_all","method":"credential.revoke_all","params":{}}"#,
    );
    assert_eq!(
        ended["result"]["revoked"].as_array().map(Vec::len),
        Some(tokens.len()),
        "{ended}"
    );

    for (index, token) in tokens.iter().enumerate() {
        let mut returning = WsClient::connect(server.ws_addr, token);
        let refused = returning.request(&format!(
            r#"{{"id":"req_bulk_return_{index}","method":"ping","params":{{}}}}"#
        ));
        assert_eq!(
            refused["error"]["code"],
            "credential_revoked",
            "browser {index} of {} could not learn it was logged out: {refused}",
            tokens.len()
        );
    }

    cleanup_spawned_herdr(server.child, server.base);
}

#[test]
fn subscribed_client_receives_coalesced_pane_cwd_and_workspace_label_updates_with_replay() {
    let _lock = test_lock();
    let server = start_ws_test_server();

    let dir_init = server.base.join("dir_init");
    let dir_burst_1 = server.base.join("dir_burst_1");
    let dir_burst_2 = server.base.join("dir_burst_2");
    let dir_nested = server.base.join("dir_nested");
    let dir_fg_only = server.base.join("dir_fg_only");
    for dir in [
        &dir_init,
        &dir_burst_1,
        &dir_burst_2,
        &dir_nested,
        &dir_fg_only,
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    let dir_init = fs::canonicalize(&dir_init).unwrap();
    let dir_burst_1 = fs::canonicalize(&dir_burst_1).unwrap();
    let dir_burst_2 = fs::canonicalize(&dir_burst_2).unwrap();
    let dir_nested = fs::canonicalize(&dir_nested).unwrap();
    let dir_fg_only = fs::canonicalize(&dir_fg_only).unwrap();

    let mut control = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let created = control.request(&format!(
        r#"{{"id":"req_create_ws","method":"workspace.create","params":{{"cwd":{}}}}}"#,
        serde_json::to_string(&dir_init.display().to_string()).unwrap()
    ));
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(created["result"]["workspace"]["label"], "dir_init");

    // Wait for initial shell prompt to settle before subscribing.
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = control.request(&format!(
            r#"{{"id":"req_prompt_probe","method":"pane.send_input","params":{{"pane_id":"{pane_id}","text":"echo SHELL_READY\n"}}}}"#
        ));
        let read = control.request(&format!(
            r#"{{"id":"req_read_probe","method":"pane.read","params":{{"pane_id":"{pane_id}","source":"recent"}}}}"#
        ));
        if read["result"]["read"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("SHELL_READY"))
        {
            break;
        }
        assert!(
            Instant::now() < settle_deadline,
            "shell did not become ready"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let mut sub = WsClient::connect(server.ws_addr, TEST_TOKEN);
    let sub_ack = sub.request(
        r#"{"id":"req_sub","method":"events.subscribe","params":{"subscriptions":[{"type":"pane.updated"},{"type":"workspace.updated"}]}}"#,
    );
    assert_eq!(
        sub_ack["result"]["type"], "subscription_started",
        "{sub_ack}"
    );

    // 1. No-op `cd .` and foreground-only non-shell cwd churn must not emit.
    let _ = control.request(&format!(
        r#"{{"id":"req_noop_cd","method":"pane.send_input","params":{{"pane_id":"{pane_id}","text":"cd . && env -C {} /bin/sleep 0.2 && echo NOOP_DONE\n"}}}}"#,
        dir_fg_only.display()
    ));
    let noop_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let read = control.request(&format!(
            r#"{{"id":"req_read_noop","method":"pane.read","params":{{"pane_id":"{pane_id}","source":"recent"}}}}"#
        ));
        if read["result"]["read"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("NOOP_DONE"))
        {
            break;
        }
        assert!(
            Instant::now() < noop_deadline,
            "noop command did not finish"
        );
        thread::sleep(Duration::from_millis(50));
    }
    while let Some(ev) = sub.try_read_json(Duration::from_millis(300)) {
        let matches_target = ev["data"]["pane"]["pane_id"].as_str() == Some(pane_id.as_str())
            || ev["data"]["workspace"]["workspace_id"].as_str() == Some(workspace_id.as_str());
        assert!(
            !matches_target,
            "unexpected update event on noop/foreground-only churn: {ev}"
        );
    }

    // 2. A rapid `cd` burst coalesces into a single pane_updated for the final cwd
    //    and emits workspace_updated for the default cwd-following workspace label.
    let _ = control.request(&format!(
        r#"{{"id":"req_cd_burst","method":"pane.send_input","params":{{"pane_id":"{pane_id}","text":"cd {} && cd {}\n"}}}}"#,
        dir_burst_1.display(),
        dir_burst_2.display()
    ));

    let mut saw_pane_burst_2 = false;
    let mut saw_ws_burst_2 = false;
    let burst_deadline = Instant::now() + PATIENCE;
    while !(saw_pane_burst_2 && saw_ws_burst_2) {
        assert!(
            Instant::now() < burst_deadline,
            "timed out waiting for burst pane_updated and workspace_updated"
        );
        let ev = sub.read_json(burst_deadline.saturating_duration_since(Instant::now()));
        if ev["event"] == "pane_updated"
            && ev["data"]["pane"]["pane_id"].as_str() == Some(pane_id.as_str())
        {
            assert_eq!(
                ev["data"]["pane"]["cwd"].as_str(),
                Some(dir_burst_2.to_str().unwrap()),
                "intermediate burst cwd should be coalesced: {ev}"
            );
            saw_pane_burst_2 = true;
        } else if ev["event"] == "workspace_updated"
            && ev["data"]["workspace"]["workspace_id"].as_str() == Some(workspace_id.as_str())
        {
            assert_eq!(
                ev["data"]["workspace"]["label"].as_str(),
                Some("dir_burst_2"),
                "workspace label should follow final burst cwd: {ev}"
            );
            saw_ws_burst_2 = true;
        }
    }

    // 3. A `cd` inside a nested shell is sampled via pane_shell_cwd and emits both
    //    pane_updated and workspace_updated.
    let _ = control.request(&format!(
        r#"{{"id":"req_nested_sh","method":"pane.send_input","params":{{"pane_id":"{pane_id}","text":"/bin/sh\n"}}}}"#
    ));
    thread::sleep(Duration::from_millis(150));
    let _ = control.request(&format!(
        r#"{{"id":"req_nested_cd","method":"pane.send_input","params":{{"pane_id":"{pane_id}","text":"cd {}\n"}}}}"#,
        dir_nested.display()
    ));

    let nested_pane_ev = wait_for_event_matching(
        &mut |timeout| sub.read_json(timeout),
        "pane_updated",
        Duration::from_secs(5),
        |ev| {
            ev["data"]["pane"]["pane_id"].as_str() == Some(pane_id.as_str())
                && ev["data"]["pane"]["cwd"].as_str() == Some(dir_nested.to_str().unwrap())
        },
    );
    assert!(nested_pane_ev["data"]["pane"]["foreground_cwd"].is_string());

    let _nested_ws_ev = wait_for_event_matching(
        &mut |timeout| sub.read_json(timeout),
        "workspace_updated",
        Duration::from_secs(5),
        |ev| {
            ev["data"]["workspace"]["workspace_id"].as_str() == Some(workspace_id.as_str())
                && ev["data"]["workspace"]["label"].as_str() == Some("dir_nested")
        },
    );

    // 4. Explicit workspace.rename emits workspace_updated; renaming to the same
    //    label emits nothing.
    let renamed = control.request(&format!(
        r#"{{"id":"req_rename_ws","method":"workspace.rename","params":{{"workspace_id":"{workspace_id}","label":"custom_space"}}}}"#
    ));
    assert_eq!(renamed["result"]["workspace"]["label"], "custom_space");

    let _rename_ev = wait_for_event_matching(
        &mut |timeout| sub.read_json(timeout),
        "workspace_updated",
        Duration::from_secs(5),
        |ev| {
            ev["data"]["workspace"]["workspace_id"].as_str() == Some(workspace_id.as_str())
                && ev["data"]["workspace"]["label"].as_str() == Some("custom_space")
        },
    );

    let _ = control.request(&format!(
        r#"{{"id":"req_rename_ws_noop","method":"workspace.rename","params":{{"workspace_id":"{workspace_id}","label":"custom_space"}}}}"#
    ));
    while let Some(ev) = sub.try_read_json(Duration::from_millis(250)) {
        assert_ne!(
            ev["data"]["workspace"]["workspace_id"].as_str(),
            Some(workspace_id.as_str()),
            "noop rename should not emit workspace_updated: {ev}"
        );
    }

    cleanup_spawned_herdr(server.child, server.base);
}

/// `pane.preface` end to end: a real pane whose screen was printed over its
/// PTY, a record planted under the server's home and reported the way the
/// harness integration reports it, and the server placing the seam between
/// the two.
#[test]
fn preface_places_the_seam_between_a_real_screen_and_a_reported_record() {
    let _lock = test_lock();
    const SESSION: &str = "0f6e0c2a-5b1d-4c8e-9a7f-3e2d1c0b9a88";
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let home = PathBuf::from(format!("/tmp/hwsh-{}-{nanos}", std::process::id()));
    let record = home.join(format!(
        ".claude/projects/-invented-harbour/{SESSION}.jsonl"
    ));
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(
        &record,
        include_str!("../src/preface/fixtures/claude-record.jsonl"),
    )
    .unwrap();
    let server = start_ws_test_server_with_env(&[("HOME", home.to_str().unwrap())]);
    let mut ws = WsClient::connect(server.ws_addr, TEST_TOKEN);

    let pong = ws.request(r#"{"id":"pf_ping","method":"ping","params":{}}"#);
    assert_eq!(pong["result"]["capabilities"]["preface"], true, "{pong}");

    let create = |ws: &mut WsClient, id: &str| {
        let created = ws.request(&format!(
            r#"{{"id":"{id}","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            server.base.display()
        ));
        assert_eq!(created["result"]["type"], "workspace_created", "{created}");
        created["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let pane_id = create(&mut ws, "pf_create");

    // The rows a Claude pane leaves for its newest turns, printed by the
    // pane's own shell. The marker is split so the typed command line never
    // matches it.
    let sent = ws.request(
        &serde_json::json!({"id":"pf_send", "method":"pane.send_text", "params":{
            "pane_id": pane_id,
            "text": "printf '%s\\n' '\u{276f} also keep the old pier names' '\u{23fa} Chunked by pier.' '\u{276f} ship the pier map' '  with the legend' '\u{23fa} Section 1.' '\u{276f} and print it for the harbour office'; printf '%s-%s\\n' seeded done",
        }})
        .to_string(),
    );
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    let entered = ws.request(&format!(
        r#"{{"id":"pf_enter","method":"pane.send_keys","params":{{"pane_id":"{pane_id}","keys":["Enter"]}}}}"#
    ));
    assert_eq!(entered["result"]["type"], "ok");
    ws.send(&format!(
        r#"{{"id":"pf_wait","method":"pane.wait_for_output","params":{{"pane_id":"{pane_id}","source":"recent","lines":40,"match":{{"type":"substring","value":"seeded-done"}},"timeout_ms":10000}}}}"#
    ));
    assert_eq!(
        ws.read_json(Duration::from_secs(11))["result"]["type"],
        "output_matched"
    );

    let reported = ws.request(
        &serde_json::json!({"id":"pf_report", "method":"pane.report_agent_session", "params":{
            "pane_id": pane_id,
            "source": "herdr:claude",
            "agent": "claude",
            "seq": 1,
            "agent_session_id": SESSION,
            "agent_session_path": record.to_str().unwrap(),
        }})
        .to_string(),
    );
    assert_eq!(reported["result"]["type"], "ok", "{reported}");

    let preface = ws.request(&format!(
        r#"{{"id":"pf_preface","method":"pane.preface","params":{{"pane_id":"{pane_id}","top_offset":null,"top_lines":null,"max_turns":50}}}}"#
    ));
    let result = &preface["result"];
    assert_eq!(result["type"], "preface", "{preface}");
    assert_eq!(result["pane_id"], pane_id.as_str());
    assert_eq!(result["reason"], serde_json::Value::Null, "{preface}");
    let turns = result["preface"]["turns"].as_array().expect("turns");
    // The oldest prompt on the screen is the record's sixth turn, so the
    // five before it are the preface, oldest first.
    assert_eq!(turns.len(), 5, "{preface}");
    assert_eq!(
        turns[0]["prompt"],
        "trace why the ferry timetable importer drops the last sailing of the day\nkeep the fix small"
    );
    assert_eq!(turns[0]["end"], "answered");
    assert_eq!(turns[3]["start"], "task");
    assert_eq!(turns[4]["prompt"], "now chunk the timetable by pier");
    assert_eq!(result["preface"]["agent"], "claude");
    assert_eq!(result["preface"]["session_id"], SESSION);
    assert_eq!(result["preface"]["omitted"], 0);

    // A shell pane reporting a harness this server has no reader for.
    let shell_id = create(&mut ws, "pf_create_shell");
    let reported = ws.request(
        &serde_json::json!({"id":"pf_report_shell", "method":"pane.report_agent_session", "params":{
            "pane_id": shell_id,
            "source": "herdr:droid",
            "agent": "droid",
            "seq": 1,
            "agent_session_id": "droid-session",
        }})
        .to_string(),
    );
    assert_eq!(reported["result"]["type"], "ok", "{reported}");
    let refused = ws.request(&format!(
        r#"{{"id":"pf_shell","method":"pane.preface","params":{{"pane_id":"{shell_id}","top_offset":null,"top_lines":null,"max_turns":50}}}}"#
    ));
    assert_eq!(refused["result"]["type"], "preface", "{refused}");
    assert_eq!(refused["result"]["preface"], serde_json::Value::Null);
    assert_eq!(refused["result"]["reason"], "unsupported_agent");

    cleanup_spawned_herdr(server.child, server.base);
    let _ = fs::remove_dir_all(&home);
}

#[path = "ws_api/pictures.rs"]
mod pictures;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ws_api/agent_lifecycle.rs"]
mod agent_lifecycle;

#[path = "ws_api/named_files.rs"]
mod named_files;
#[path = "ws_api/password_requests.rs"]
mod password_requests;
