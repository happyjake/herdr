#![cfg(unix)]

pub mod support;

#[path = "live_handoff/private_launcher.rs"]
mod private_launcher;
#[path = "live_handoff/private_pane.rs"]
mod private_pane;
#[path = "live_handoff/private_visibility.rs"]
mod private_visibility;
#[path = "live_handoff/workspace_ids.rs"]
mod workspace_ids;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use support::{
    cleanup_test_base, client_shell_handshake, register_runtime_dir, register_spawned_herdr_pid,
    send_client_shell_shift_enter, unregister_spawned_herdr_pid, wait_for_client_shell_bootstrap,
    wait_for_message_variant, wait_for_socket, SERVER_MESSAGE_ENDPOINT_CONTROL,
    SERVER_MESSAGE_SERVER_SHUTDOWN,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

struct SpawnedHerdr {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

struct RequestError {
    retryable: bool,
    message: String,
}

/// Also stop an imported replacement if an assertion unwinds past its creator.
struct StopTestServerOnDrop(PathBuf);

impl Drop for StopTestServerOnDrop {
    fn drop(&mut self) {
        let _ = try_request(
            &self.0,
            serde_json::json!({
                "id": "cleanup", "method": "server.stop", "params": {}
            }),
        );
    }
}

impl Drop for SpawnedHerdr {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        support::stop_spawned_herdr(&mut *self.child);
        unregister_spawned_herdr_pid(pid);
    }
}

fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn unique_test_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!("/tmp/hlh-{}-{n}", std::process::id()))
}

fn spawn_server(config_home: &Path, runtime_dir: &Path, api_socket: &Path) -> SpawnedHerdr {
    spawn_server_with_env(config_home, runtime_dir, api_socket, &[])
}

fn spawn_server_with_env(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
    extra_env: &[(&str, &str)],
) -> SpawnedHerdr {
    let own_path = extra_env.iter().any(|(key, _)| *key == "PATH");
    support::write_server_config(config_home, own_path);
    fs::create_dir_all(runtime_dir).unwrap();
    spawn_server_process(config_home, runtime_dir, api_socket, extra_env)
}

/// Debug builds read the herdr-dev config dir; write the release dir too so
/// the config applies whichever build runs.
fn write_config_everywhere(config_home: &Path, config: &str) {
    for dir in ["herdr", "herdr-dev"] {
        fs::create_dir_all(config_home.join(dir)).unwrap();
        fs::write(config_home.join(dir).join("config.toml"), config).unwrap();
    }
}

fn spawn_server_with_config_and_env(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
    config: &str,
    extra_env: &[(&str, &str)],
) -> SpawnedHerdr {
    write_config_everywhere(config_home, config);
    fs::create_dir_all(runtime_dir).unwrap();
    spawn_server_process(config_home, runtime_dir, api_socket, extra_env)
}

fn spawn_server_process(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
    extra_env: &[(&str, &str)],
) -> SpawnedHerdr {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
    support::isolate_herdr_test_process(&mut cmd);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("HERDR_SOCKET_PATH", api_socket);
    cmd.env(
        "HERDR_CLIENT_SOCKET_PATH",
        runtime_dir.join("herdr-client.sock"),
    );
    cmd.env("SHELL", "/bin/sh");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_herdr_pid(child.process_id());
    SpawnedHerdr {
        _master: pair.master,
        child,
    }
}

fn spawn_named_session_server(
    config_home: &Path,
    runtime_dir: &Path,
    session_name: &str,
) -> SpawnedHerdr {
    fs::create_dir_all(config_home.join("herdr-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    fs::write(
        config_home.join("herdr-dev/config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
    support::isolate_herdr_test_process(&mut cmd);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("HERDR_SESSION", session_name);
    cmd.env_remove("HERDR_SOCKET_PATH");
    cmd.env_remove("HERDR_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_herdr_pid(child.process_id());
    SpawnedHerdr {
        _master: pair.master,
        child,
    }
}

fn spawn_default_session_server(config_home: &Path, runtime_dir: &Path) -> SpawnedHerdr {
    fs::create_dir_all(config_home.join("herdr-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    fs::write(
        config_home.join("herdr-dev/config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
    support::isolate_herdr_test_process(&mut cmd);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("XDG_STATE_HOME", runtime_dir.join("state"));
    cmd.env_remove("HERDR_SESSION");
    cmd.env_remove("HERDR_SOCKET_PATH");
    cmd.env_remove("HERDR_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_herdr_pid(child.process_id());
    SpawnedHerdr {
        _master: pair.master,
        child,
    }
}

fn spawn_server_with_args_and_socket_env(
    config_home: &Path,
    runtime_dir: &Path,
    session_name: Option<&str>,
    api_socket_env: Option<&Path>,
    client_socket_env: Option<&Path>,
) -> SpawnedHerdr {
    fs::create_dir_all(config_home.join("herdr-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    fs::write(
        config_home.join("herdr-dev/config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
    support::isolate_herdr_test_process(&mut cmd);
    if let Some(session_name) = session_name {
        cmd.arg("--session");
        cmd.arg(session_name);
    }
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env_remove("HERDR_SESSION");
    if let Some(api_socket_env) = api_socket_env {
        cmd.env("HERDR_SOCKET_PATH", api_socket_env);
    } else {
        cmd.env_remove("HERDR_SOCKET_PATH");
    }
    if let Some(client_socket_env) = client_socket_env {
        cmd.env("HERDR_CLIENT_SOCKET_PATH", client_socket_env);
    } else {
        cmd.env_remove("HERDR_CLIENT_SOCKET_PATH");
    }
    cmd.env("SHELL", "/bin/sh");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_herdr_pid(child.process_id());
    SpawnedHerdr {
        _master: pair.master,
        child,
    }
}

fn try_request(
    socket_path: &Path,
    request: serde_json::Value,
) -> Result<serde_json::Value, RequestError> {
    let mut stream = UnixStream::connect(socket_path).map_err(|err| RequestError {
        retryable: true,
        message: format!("connect {}: {err}", socket_path.display()),
    })?;
    let request_text = request.to_string();
    stream
        .write_all(request_text.as_bytes())
        .map_err(|err| RequestError {
            retryable: true,
            message: format!("write request to {}: {err}", socket_path.display()),
        })?;
    stream.write_all(b"\n").map_err(|err| RequestError {
        retryable: true,
        message: format!("write newline to {}: {err}", socket_path.display()),
    })?;
    stream.flush().map_err(|err| RequestError {
        retryable: true,
        message: format!("flush request to {}: {err}", socket_path.display()),
    })?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|err| RequestError {
            retryable: true,
            message: format!("read response from {}: {err}", socket_path.display()),
        })?;
    if line.is_empty() {
        return Err(RequestError {
            retryable: true,
            message: format!(
                "empty response from {} for request {request_text}",
                socket_path.display()
            ),
        });
    }
    serde_json::from_str(&line).map_err(|err| RequestError {
        retryable: false,
        message: format!(
            "parse response from {} for request {request_text}: {err}; response was {line:?}",
            socket_path.display()
        ),
    })
}

fn request(socket_path: &Path, request: serde_json::Value) -> serde_json::Value {
    try_request(socket_path, request).unwrap_or_else(|err| panic!("{}", err.message))
}

fn assert_ok(response: serde_json::Value) {
    assert!(
        response.get("result").is_some(),
        "api request failed: {response}"
    );
}

fn wait_for_api(socket_path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut last_error = String::new();
    while Instant::now() < deadline {
        match try_request(
            socket_path,
            serde_json::json!({"id":"test:ping","method":"ping","params":{}}),
        ) {
            Ok(response) if response.get("result").is_some() => return,
            Ok(response) => panic!("api ping returned non-success response: {response}"),
            Err(err) if !err.retryable => panic!("{}", err.message),
            Err(err) => {
                last_error = err.message;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "api did not become ready at {}; last error: {last_error}",
        socket_path.display()
    );
}

fn write_plugin_manifest(root: &Path, plugin_id: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(
        root.join("herdr-plugin.toml"),
        format!(
            r#"id = "{plugin_id}"
name = "Live handoff test"
version = "0.1.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos", "windows"]
"#
        ),
    )
    .unwrap();
}

fn link_plugin(socket_path: &Path, root: &Path) {
    assert_ok(request(
        socket_path,
        serde_json::json!({
            "id": "test:plugin:link",
            "method": "plugin.link",
            "params": {"path": root, "enabled": true}
        }),
    ));
}

fn listed_plugin_ids(socket_path: &Path) -> Vec<String> {
    let response = request(
        socket_path,
        serde_json::json!({"id":"test:plugin:list","method":"plugin.list","params":{}}),
    );
    assert_ok(response.clone());
    response["result"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|plugin| plugin["plugin_id"].as_str().unwrap().to_string())
        .collect()
}

fn saved_plugin_ids(registry_path: &Path) -> Vec<String> {
    let mut ids =
        serde_json::from_str::<Vec<serde_json::Value>>(&fs::read_to_string(registry_path).unwrap())
            .unwrap()
            .into_iter()
            .map(|plugin| plugin["plugin_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
    ids.sort();
    ids
}

fn wait_for_output(socket_path: &Path, pane_id: &str, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_text = String::new();
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let response = request(
            socket_path,
            serde_json::json!({
                "id": "test:pane:read",
                "method": "pane.read",
                "params": {
                    "pane_id": pane_id,
                    "source": "visible",
                    "lines": 20,
                    "format": "text",
                    "strip_ansi": true
                }
            }),
        );
        last_response = response.clone();
        let text = response["result"]["read"]["text"]
            .as_str()
            .unwrap_or_default();
        last_text = text.to_string();
        if text.contains(needle) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "pane output did not contain {needle:?}; last text was {last_text:?}; last response was {last_response}"
    );
}

fn wait_for_read_source_contains(
    socket_path: &Path,
    pane_id: &str,
    source: &str,
    lines: usize,
    needle: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_text = String::new();
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let response = request(
            socket_path,
            serde_json::json!({
                "id": "test:pane:read",
                "method": "pane.read",
                "params": {
                    "pane_id": pane_id,
                    "source": source,
                    "lines": lines,
                    "format": "text",
                    "strip_ansi": true
                }
            }),
        );
        last_response = response.clone();
        let text = response["result"]["read"]["text"]
            .as_str()
            .unwrap_or_default();
        last_text = text.to_string();
        if text.contains(needle) {
            return last_text;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "pane {source} read did not contain {needle:?}; last text was {last_text:?}; last response was {last_response}"
    );
}

/// Page a pane's unwrapped history at an explicit offset from the bottom;
/// an offset past the top clamps to the oldest window.
fn wait_for_read_offset_contains(
    socket_path: &Path,
    pane_id: &str,
    offset_from_bottom: u64,
    needle: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_text = String::new();
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let response = request(
            socket_path,
            serde_json::json!({
                "id": "test:pane:read",
                "method": "pane.read",
                "params": {
                    "pane_id": pane_id,
                    "source": "recent_unwrapped",
                    "lines": 1000,
                    "offset_from_bottom": offset_from_bottom,
                    "format": "text",
                    "strip_ansi": true
                }
            }),
        );
        last_response = response.clone();
        let text = response["result"]["read"]["text"]
            .as_str()
            .unwrap_or_default();
        last_text = text.to_string();
        if text.contains(needle) {
            return last_text;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "pane offset read did not contain {needle:?}; last text was {last_text:?}; last response was {last_response}"
    );
}

fn wait_for_file_contains(path: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut last_text = String::new();
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path) {
            last_text = text;
            if last_text.contains(needle) {
                return last_text;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "{} did not contain {needle:?}; last text was {last_text:?}",
        path.display()
    );
}

fn wait_for_pid_marker(path: &Path, timeout: Duration) -> u32 {
    // Shell redirection creates the file before echo writes the PID. Wait for
    // the newline too, so a partially written PID cannot be accepted.
    let text = wait_for_file_contains(path, "\n", timeout);
    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .and_then(|pid| pid.parse().ok())
        .filter(|pid| *pid > 0)
        .unwrap_or_else(|| panic!("invalid PID marker at {}: {text:?}", path.display()))
}

#[test]
fn pid_marker_waits_for_complete_line() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let marker = base.join("child.pid");
    // Keep each incomplete marker unchanged throughout the wait. In particular,
    // READY 12 must time out rather than return a truncated but parseable PID.
    for partial in ["", "READY ", "READY 12"] {
        fs::write(&marker, partial).unwrap();
        let timeout = Duration::from_millis(100);
        let started = Instant::now();
        let panic = std::panic::catch_unwind(|| wait_for_pid_marker(&marker, timeout))
            .expect_err("incomplete marker should time out");
        assert!(
            started.elapsed() >= timeout,
            "marker {partial:?} failed early"
        );
        let message = panic.downcast_ref::<String>().expect("timeout diagnostic");
        assert_eq!(
            message,
            &format!(
                "{} did not contain {:?}; last text was {partial:?}",
                marker.display(),
                "\n"
            )
        );
    }
    fs::write(&marker, "READY 1234\n").unwrap();
    assert_eq!(wait_for_pid_marker(&marker, Duration::from_secs(1)), 1234);
    fs::remove_dir_all(base).unwrap();
}

#[cfg(target_os = "linux")]
fn server_ptmx_fd_count(pid: u32) -> usize {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        // ptmx master node: /dev/ptmx or /dev/pts/ptmx (devpts); slaves /dev/pts/<N> excluded.
        .filter(|target| target == Path::new("/dev/ptmx") || target == Path::new("/dev/pts/ptmx"))
        .count()
}

#[cfg(target_os = "macos")]
fn server_ptmx_fd_count(pid: u32) -> usize {
    let Ok(output) = std::process::Command::new("lsof")
        .args(["-nP", "-p", &pid.to_string()])
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("/dev/ptmx"))
        .count()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_server_ptmx_fd_count(pid: u32, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut last_count = 0;
    while Instant::now() < deadline {
        last_count = server_ptmx_fd_count(pid);
        if last_count == expected {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("server pid {pid} had {last_count} ptmx master fds; expected {expected}");
}

#[cfg(target_os = "linux")]
fn wait_for_replacement_server_pid(runtime_dir: &Path, old_pid: u32, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    let mut last_pids = Vec::new();
    while Instant::now() < deadline {
        last_pids = support::herdr_server_pids_for_runtime_dir(runtime_dir).unwrap_or_default();
        if let Some(pid) = last_pids.iter().copied().find(|pid| *pid != old_pid) {
            return pid;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "replacement server for {} did not appear; last pids: {:?}",
        runtime_dir.display(),
        last_pids
    );
}

#[cfg(target_os = "macos")]
fn wait_for_replacement_server_pid(_runtime_dir: &Path, old_pid: u32, timeout: Duration) -> u32 {
    let handoff_socket_pattern = format!("herdr-handoff-{old_pid}.sock");
    let deadline = Instant::now() + timeout;
    let mut last_stdout = String::new();
    while Instant::now() < deadline {
        if let Ok(output) = std::process::Command::new("pgrep")
            .args(["-af", &handoff_socket_pattern])
            .output()
        {
            last_stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            for line in last_stdout.lines() {
                let Some(pid_text) = line.split_whitespace().next() else {
                    continue;
                };
                let Ok(pid) = pid_text.parse::<u32>() else {
                    continue;
                };
                if pid != old_pid {
                    return pid;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "replacement server for {} did not appear; last pgrep output: {}",
        _runtime_dir.display(),
        last_stdout
    );
}

fn unused_local_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait_for_http_contains(port: u16, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut last_response = String::new();
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ =
                stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            last_response = response;
            if last_response.contains(needle) {
                return last_response;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "http server on port {port} did not return {needle:?}; last response was {last_response:?}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn live_server_holds_one_pty_master_fd_per_pane() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let server_pid = spawned
        .child
        .process_id()
        .expect("test server should expose pid");
    wait_for_server_ptmx_fd_count(server_pid, 0, Duration::from_secs(5));

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_server_ptmx_fd_count(server_pid, 1, Duration::from_secs(5));

    let second = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split-second",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": true
            }
        }),
    );
    assert_ok(second.clone());
    let second_pane_id = second["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_server_ptmx_fd_count(server_pid, 2, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split-third",
            "method": "pane.split",
            "params": {
                "target_pane_id": second_pane_id,
                "direction": "down",
                "focus": true
            }
        }),
    ));
    wait_for_server_ptmx_fd_count(server_pid, 3, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let replacement_pid =
        wait_for_replacement_server_pid(&runtime_dir, server_pid, Duration::from_secs(10));
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_server_ptmx_fd_count(replacement_pid, 3, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn live_handoff_unknown_pane_exit_preserves_session_on_shutdown() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .expect("root pane id")
        .to_string();
    let old_pid = spawned.child.process_id().expect("old server pid");

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let replacement_pid =
        wait_for_replacement_server_pid(&runtime_dir, old_pid, Duration::from_secs(10));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let process_info = request(
        &api_socket,
        serde_json::json!({
            "id": "test:process-info",
            "method": "pane.process_info",
            "params": {"pane_id": pane_id}
        }),
    );
    let shell_pid = process_info["result"]["process_info"]["shell_pid"]
        .as_u64()
        .expect("shell pid") as libc::pid_t;
    assert_eq!(unsafe { libc::kill(shell_pid, libc::SIGHUP) }, 0);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let panes = request(
            &api_socket,
            serde_json::json!({"id":"test:panes","method":"pane.list","params":{}}),
        );
        if panes["result"]["panes"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            break;
        }
        assert!(Instant::now() < deadline, "handoff pane was not removed");
        thread::sleep(Duration::from_millis(20));
    }

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{replacement_pid}")).exists() {
        assert!(Instant::now() < deadline, "replacement server did not stop");
        thread::sleep(Duration::from_millis(20));
    }

    let session: serde_json::Value = serde_json::from_slice(
        &fs::read(config_home.join("herdr-dev/session.json")).expect("saved session"),
    )
    .expect("valid session json");
    assert_eq!(session["workspaces"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        session["workspaces"][0]["tabs"][0]["panes"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );

    cleanup_test_base(&base);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn live_handoff_carries_more_panes_than_one_scm_rights_message() {
    const PANES: usize = 70;

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let server_pid = spawned
        .child
        .process_id()
        .expect("test server should expose pid");

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    // One pane per tab keeps the layout shallow, so this exercises the fd
    // transfer rather than the depth of a single split tree.
    for index in 1..PANES {
        assert_ok(request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:tab:create-{index}"),
                "method": "tab.create",
                "params": {"workspace_id": workspace_id, "focus": false}
            }),
        ));
    }
    wait_for_server_ptmx_fd_count(server_pid, PANES, Duration::from_secs(60));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let replacement_pid =
        wait_for_replacement_server_pid(&runtime_dir, server_pid, Duration::from_secs(30));
    wait_for_api(&api_socket, Duration::from_secs(30));
    wait_for_server_ptmx_fd_count(replacement_pid, PANES, Duration::from_secs(30));

    let panes = request(
        &api_socket,
        serde_json::json!({"id":"test:pane:list","method":"pane.list","params":{}}),
    );
    assert_eq!(
        panes["result"]["panes"].as_array().map(Vec::len),
        Some(PANES),
        "replacement server should report every pane after handoff"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_named_session_socket_paths() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let session_dir = config_home.join("herdr-dev/sessions/work");
    let api_socket = session_dir.join("herdr.sock");
    let client_socket = session_dir.join("herdr-client.sock");

    let spawned = spawn_named_session_server(&config_home, &runtime_dir, "work");
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    assert!(
        !config_home.join("herdr-dev/herdr.sock").exists(),
        "named handoff unexpectedly bound the default session API socket"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

/// Whether `pid` is still running. A replacement server is not this test's
/// child, so after it exits it can linger as a zombie of the source server,
/// which `kill(pid, 0)` still reports as present.
fn process_running(pid: libc::pid_t) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    let stat = String::from_utf8_lossy(&output.stdout);
    let stat = stat.trim();
    // Z: zombie; E (macOS): exiting.
    !stat.is_empty() && !stat.contains('Z') && !stat.contains('E')
}

#[test]
fn live_handoff_replacement_takes_the_shutdown_path_for_a_stop_during_its_startup() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    // Debug builds hold each server at this barrier just before its event loop
    // takes over stop signals; the replacement inherits it from the source.
    let barrier = base.join("startup-barrier");
    fs::create_dir_all(&barrier).unwrap();
    let timeout = Duration::from_secs(60);

    let spawned = spawn_server_with_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &[("HERDR_TEST_STARTUP_BARRIER", barrier.to_str().unwrap())],
    );
    let old_pid = spawned.child.process_id().expect("source server pid");
    fs::write(barrier.join(format!("{old_pid}.release")), []).unwrap();
    wait_for_api(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let _stop_replacement = StopTestServerOnDrop(api_socket.clone());

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let deadline = Instant::now() + timeout;
    let new_pid = loop {
        let arrived = fs::read_dir(&barrier)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".entered")?.parse::<u32>().ok()
            })
            .find(|pid| *pid != old_pid);
        if let Some(pid) = arrived {
            break pid as libc::pid_t;
        }
        assert!(
            Instant::now() < deadline,
            "replacement server did not reach the startup barrier within {timeout:?}"
        );
        thread::sleep(Duration::from_millis(25));
    };

    assert_eq!(unsafe { libc::kill(new_pid, libc::SIGTERM) }, 0);
    thread::sleep(Duration::from_millis(300));
    assert!(
        process_running(new_pid),
        "a stop during startup must wait for the shutdown path, not end the replacement"
    );
    fs::write(barrier.join(format!("{new_pid}.release")), []).unwrap();

    let deadline = Instant::now() + timeout;
    while process_running(new_pid) {
        assert!(
            Instant::now() < deadline,
            "replacement server must stop within {timeout:?} of startup"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let log_path = config_home.join("herdr-dev/herdr-server.log");
    let log = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log.contains("stop signal arrived during startup"),
        "{}:\n{log}",
        log_path.display()
    );
    assert!(
        log.lines()
            .any(|line| line.contains("server shutdown initiated")
                && line.contains("reason=SIGTERM")),
        "{}:\n{log}",
        log_path.display()
    );
    assert!(!api_socket.exists(), "API socket must be removed");
    assert!(!client_socket.exists(), "client socket must be removed");

    drop(spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_ignores_leaked_default_socket_env_for_named_session() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let default_session_dir = config_home.join("herdr-dev");
    let default_api_socket = default_session_dir.join("herdr.sock");
    let default_client_socket = default_session_dir.join("herdr-client.sock");
    let work_session_dir = config_home.join("herdr-dev/sessions/work");
    let work_api_socket = work_session_dir.join("herdr.sock");
    let work_client_socket = work_session_dir.join("herdr-client.sock");

    let default_spawned = spawn_default_session_server(&config_home, &runtime_dir);
    wait_for_socket(&default_api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let work_spawned = spawn_server_with_args_and_socket_env(
        &config_home,
        &runtime_dir,
        Some("work"),
        Some(&default_api_socket),
        Some(&default_client_socket),
    );
    wait_for_socket(&work_api_socket, Duration::from_secs(10));

    assert_ok(request(
        &work_api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(work_spawned);
    wait_for_api(&default_api_socket, Duration::from_secs(10));
    wait_for_api(&work_api_socket, Duration::from_secs(10));
    wait_for_socket(&work_client_socket, Duration::from_secs(5));

    let _ = request(
        &work_api_socket,
        serde_json::json!({"id":"test:stop-work","method":"server.stop","params":{}}),
    );
    let _ = request(
        &default_api_socket,
        serde_json::json!({"id":"test:stop-default","method":"server.stop","params":{}}),
    );
    drop(default_spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_client_socket_env_without_api_socket_env() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = config_home.join("herdr-dev/herdr.sock");
    let client_socket = runtime_dir.join("custom-client.sock");

    let spawned = spawn_server_with_args_and_socket_env(
        &config_home,
        &runtime_dir,
        None,
        None,
        Some(&client_socket),
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_installed_plugins() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = config_home.join("herdr-dev/herdr.sock");
    let registry_path = config_home.join("herdr-dev/plugins.json");
    let existing_plugin = base.join("plugins/existing");
    let added_plugin = base.join("plugins/added");
    write_plugin_manifest(&existing_plugin, "test.live-handoff-existing");
    write_plugin_manifest(&added_plugin, "test.live-handoff-added");

    let spawned = spawn_default_session_server(&config_home, &runtime_dir);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    link_plugin(&api_socket, &existing_plugin);
    assert_eq!(
        listed_plugin_ids(&api_socket),
        ["test.live-handoff-existing"]
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    assert_eq!(
        listed_plugin_ids(&api_socket),
        ["test.live-handoff-existing"]
    );
    link_plugin(&api_socket, &added_plugin);
    assert_eq!(
        saved_plugin_ids(&registry_path),
        ["test.live-handoff-added", "test.live-handoff-existing"]
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_the_flag_and_its_next_write_date() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "create", "method": "workspace.create", "params": {"cwd": base, "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let due_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let flagged = request(
        &api_socket,
        serde_json::json!({
            "id": "flag", "method": "pane.set_flag",
            "params": {"pane_id": pane_id, "note": "review", "due_at": due_at}
        }),
    );
    let before = flagged["result"]["pane"]["flag"].clone();
    assert_eq!(before["note"], "review", "{flagged}");
    assert_eq!(before["announced_at"], serde_json::Value::Null);
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "handoff", "method": "server.live_handoff", "params": {}
        }),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    let restored = request(
        &api_socket,
        serde_json::json!({
            "id": "get", "method": "pane.get", "params": {"pane_id": pane_id}
        }),
    );
    assert_eq!(restored["result"]["pane"]["flag"], before, "{restored}");
    let edited = request(
        &api_socket,
        serde_json::json!({
            "id": "edit", "method": "pane.set_flag",
            "params": {"pane_id": pane_id, "note": "recheck", "due_at": due_at}
        }),
    );
    assert!(
        edited["result"]["pane"]["flag"]["set_at"].as_u64().unwrap()
            > before["set_at"].as_u64().unwrap()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "stop", "method": "server.stop", "params": {}
        }),
    ));
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_rearms_a_pending_flag_and_preserves_its_announcement() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "create", "method": "workspace.create", "params": {"cwd": base, "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let due_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 10;
    let flagged = request(
        &api_socket,
        serde_json::json!({
            "id": "flag", "method": "pane.set_flag",
            "params": {"pane_id": pane_id, "note": "review", "due_at": due_at}
        }),
    );
    assert_eq!(flagged["result"]["pane"]["flag"]["due_at"], due_at);
    let get_flag = || {
        request(
            &api_socket,
            serde_json::json!({
                "id": "get", "method": "pane.get", "params": {"pane_id": pane_id}
            }),
        )["result"]["pane"]["flag"]
            .clone()
    };
    let handoff = || {
        assert_ok(request(
            &api_socket,
            serde_json::json!({
                "id": "handoff", "method": "server.live_handoff", "params": {}
            }),
        ));
    };
    handoff();
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    let pending = get_flag();
    // Require the handoff to finish while still pending, so this tests the replacement's timer.
    assert_eq!(
        pending["announced_at"],
        serde_json::Value::Null,
        "{pending}"
    );
    assert_eq!(pending, flagged["result"]["pane"]["flag"]);
    let timeout = Instant::now() + Duration::from_secs(15);
    let announced = loop {
        let flag = get_flag();
        if flag["announced_at"].as_u64().is_some() {
            break flag;
        }
        assert!(
            Instant::now() < timeout,
            "replacement never announced the due flag: {flag}"
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert!(announced["announced_at"].as_u64().unwrap() >= due_at);
    assert_eq!(announced["set_at"], pending["set_at"]);

    handoff();
    wait_for_api(&api_socket, Duration::from_secs(10));
    assert_eq!(get_flag(), announced);
    let edited = request(
        &api_socket,
        serde_json::json!({
            "id": "edit", "method": "pane.set_flag",
            "params": {"pane_id": pane_id, "note": "recheck", "due_at": due_at}
        }),
    );
    assert_eq!(
        edited["result"]["pane"]["flag"]["announced_at"],
        announced["announced_at"]
    );
    thread::sleep(Duration::from_millis(100));
    assert_eq!(get_flag()["announced_at"], announced["announced_at"]);
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "stop", "method": "server.stop", "params": {}
        }),
    ));
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_pane_process_io() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    let marker = base.join("child.pid");
    let second_marker = base.join("second-child.pid");
    let hup_marker = base.join("hup");
    let second_hup_marker = base.join("second-hup");
    let received_marker = base.join("received");
    let second_received_marker = base.join("second-received");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": false
            }
        }),
    );
    assert_ok(split.clone());
    let second_pane_id = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let command = format!(
        "sh -c 'echo READY $$ > {}; trap \"echo HUP >> {}\" HUP; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        hup_marker.display(),
        received_marker.display()
    );
    let second_command = format!(
        "sh -c 'echo SECOND_READY $$ > {}; trap \"echo HUP >> {}\" HUP; while read line; do echo second:$line; echo second:$line >> {}; done'",
        second_marker.display(),
        second_hup_marker.display(),
        second_received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:second-pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": second_pane_id, "text": second_command, "keys": ["Enter"]}
        }),
    ));
    let child_pid = wait_for_pid_marker(&marker, Duration::from_secs(5));
    let second_child_pid = wait_for_pid_marker(&second_marker, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);
    assert_eq!(unsafe { libc::kill(second_child_pid as libc::pid_t, 0) }, 0);

    let endpoint_generation = support::CURRENT_ENDPOINT_PROTOCOL_GENERATION;
    let mut client_stream = UnixStream::connect(&client_socket).unwrap();
    let (server_generation, error) =
        client_shell_handshake(&mut client_stream, endpoint_generation, 54, 23).unwrap();
    assert_eq!(server_generation, endpoint_generation);
    assert!(error.is_none(), "client shell handshake failed: {error:?}");
    assert!(
        wait_for_message_variant(
            &mut client_stream,
            Duration::from_secs(5),
            SERVER_MESSAGE_ENDPOINT_CONTROL,
        )
        .unwrap(),
        "client shell should receive a complete snapshot before handoff"
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:before-log",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "before_replay", "keys": ["Enter"]}
        }),
    ));
    wait_for_output(&api_socket, &pane_id, "got:before_replay");

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    // Generous: a loaded machine can be many times slower than an idle one,
    // and the wait returns as soon as the notice arrives.
    assert!(
        wait_for_message_variant(
            &mut client_stream,
            Duration::from_secs(60),
            SERVER_MESSAGE_SERVER_SHUTDOWN,
        )
        .unwrap(),
        "connected client shell should receive live-handoff shutdown within 60s"
    );
    drop(spawned);
    thread::sleep(Duration::from_millis(300));
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);
    assert_eq!(unsafe { libc::kill(second_child_pid as libc::pid_t, 0) }, 0);
    assert!(
        !hup_marker.exists(),
        "pane process received HUP during handoff"
    );
    assert!(
        !second_hup_marker.exists(),
        "second pane process received HUP during handoff"
    );
    wait_for_output(&api_socket, &pane_id, "got:before_replay");

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "after-handoff", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        "got:after-handoff",
        Duration::from_secs(5),
    );
    wait_for_output(&api_socket, &pane_id, "got:after-handoff");
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:second-pane:send",
            "method": "pane.send_input",
            "params": {"pane_id": second_pane_id, "text": "after-handoff-second", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &second_received_marker,
        "second:after-handoff-second",
        Duration::from_secs(5),
    );
    wait_for_output(&api_socket, &second_pane_id, "second:after-handoff-sec");

    let mut reattached_shell = UnixStream::connect(&client_socket).unwrap();
    let (server_generation, error) = client_shell_handshake(
        &mut reattached_shell,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION,
        54,
        23,
    )
    .unwrap();
    assert_eq!(
        server_generation,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION
    );
    assert!(error.is_none(), "reattached client shell failed: {error:?}");
    wait_for_client_shell_bootstrap(&mut reattached_shell, Duration::from_secs(5))
        .expect("fresh client shell should receive restored snapshot before pane content");

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    let _ = client_socket;
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_ten_times_in_a_row_keeps_the_pane() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let (ready, hup, received) = (base.join("ready"), base.join("hup"), base.join("received"));

    let spawned = spawn_server(&base.join("config"), &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let _stop = StopTestServerOnDrop(api_socket.clone());
    let ask = |method: &str, params: serde_json::Value| {
        let reply = request(
            &api_socket,
            serde_json::json!({"id":"test:ten","method":method,"params":params}),
        );
        assert!(reply["result"].is_object(), "{method}: {reply}");
        reply["result"].clone()
    };
    let created = ask(
        "workspace.create",
        serde_json::json!({"cwd":"/tmp","focus":true}),
    );
    let pane = created["root_pane"]["pane_id"].as_str().unwrap().to_owned();
    let enter = |text: &str| {
        ask(
            "pane.send_input",
            serde_json::json!({"pane_id":pane,"text":text,"keys":["Enter"]}),
        );
    };
    enter(&format!(
        "sh -c 'echo READY $$ > {}; trap \"echo HUP >> {}\" HUP; while read line; do echo got:$line; echo got:$line >> {}; done'",
        ready.display(),
        hup.display(),
        received.display()
    ));
    let child = wait_for_pid_marker(&ready, Duration::from_secs(5));
    let shown = || {
        let text = ask(
            "pane.read",
            serde_json::json!({
                "pane_id":pane,"source":"recent","lines":200,"format":"text","strip_ansi":true
            }),
        )["read"]["text"]
            .clone();
        let process = ask("pane.process_info", serde_json::json!({"pane_id":pane}));
        (text, process["process_info"]["shell_pid"].clone())
    };

    let mut server = spawned.child.process_id().unwrap();
    let mut spawned = Some(spawned);
    let mut expected = String::new();
    for round in 1..=10 {
        enter(&format!("round-{round}"));
        wait_for_output(&api_socket, &pane, &format!("got:round-{round}"));
        expected.push_str(&format!("got:round-{round}\n"));
        let before = shown();
        assert!(before.1.is_u64(), "no process of the pane: {before:?}");

        ask("server.live_handoff", serde_json::json!({}));
        let replacement =
            wait_for_replacement_server_pid(&runtime_dir, server, Duration::from_secs(10));
        // The first server is this test's child and is reaped here.
        drop(spawned.take());
        let deadline = Instant::now() + Duration::from_secs(20);
        while process_running(server as libc::pid_t) {
            assert!(Instant::now() < deadline, "server {round} did not exit");
            thread::sleep(Duration::from_millis(25));
        }
        wait_for_api(&api_socket, Duration::from_secs(10));
        server = replacement;

        assert_eq!(shown(), before, "after handoff {round}");
        assert_eq!(unsafe { libc::kill(child as libc::pid_t, 0) }, 0);
    }
    // One process read every line, and no handoff hung up on it.
    enter("last");
    wait_for_output(&api_socket, &pane, "got:last");
    expected.push_str("got:last\n");
    assert_eq!(fs::read_to_string(&received).unwrap(), expected);
    assert!(!hup.exists(), "the pane's process received HUP");

    drop(_stop);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_repaints_realistic_alt_screen_tui() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let ready_marker = base.join("alt-ready");
    let script = base.join("alt-tui.py");
    let redraw_marker = "HANDOFF-ALT-CONTENT-RESTORED";

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os, signal, time, pathlib
signal.signal(signal.SIGWINCH, signal.SIG_IGN)
os.write(1, b"\x1b[?1049h\x1b[2J\x1b[H" + {redraw_marker:?}.encode() + b"\r\n")
pathlib.Path({ready:?}).write_text("ready")
while True:
    time.sleep(60)
"#,
            redraw_marker = redraw_marker,
            ready = ready_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split-focus-other",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": true
            }
        }),
    ));
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-alt",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));
    wait_for_output(&api_socket, &pane_id, redraw_marker);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_output(&api_socket, &pane_id, redraw_marker);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

/// Regression: agent TUIs like claude live on the
/// PRIMARY screen — their transcript is the pane's scrollback. A handoff
/// must carry that scrollback and leave the pane accumulating more, not
/// classify the pane "alternate screen" by agent identity, which destroyed
/// the history at export and marooned the emulator on the alt screen where
/// scrollback never grows again.
#[test]
fn live_handoff_preserves_agent_pane_scrollback_and_accumulation() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let ready_marker = base.join("agent-history-ready");
    let more_trigger = base.join("agent-history-more");
    let done_marker = base.join("agent-history-done");
    let script = base.join("agent-history.py");
    let first_marker = "AGENT-HANDOFF-HISTORY-001";
    let last_marker = "AGENT-HANDOFF-HISTORY-080";
    let post_marker = "AGENT-POST-HANDOFF-020";

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import pathlib
import time

for i in range(1, 81):
    print(f"AGENT-HANDOFF-HISTORY-{{i:03d}}", flush=True)
pathlib.Path({ready:?}).write_text("ready")
while not pathlib.Path({more:?}).exists():
    time.sleep(0.05)
for i in range(1, 21):
    print(f"AGENT-POST-HANDOFF-{{i:03d}}", flush=True)
pathlib.Path({done:?}).write_text("done")
while True:
    time.sleep(60)
"#,
            ready = ready_marker.display().to_string(),
            more = more_trigger.display().to_string(),
            done = done_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-agent-history",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));
    wait_for_output(&api_socket, &pane_id, last_marker);
    // A lifecycle-hook report (non-reserved source, so it establishes hook
    // authority and a known agent) is what used to trip the agent-identity
    // alternate-screen heuristic at export.
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:report-agent",
            "method": "pane.report_agent",
            "params": {
                "pane_id": pane_id,
                "source": "claude-hooks",
                "agent": "claude",
                "state": "working"
            }
        }),
    ));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let history = wait_for_read_source_contains(
        &api_socket,
        &pane_id,
        "recent_unwrapped",
        1000,
        first_marker,
    );
    assert!(
        history.contains(last_marker),
        "handoff preserved deep agent history but lost bottom history: {history:?}"
    );

    // The pane must keep accumulating scrollback after the import: new app
    // output may not overwrite-in-place (the marooned-on-alt failure mode).
    fs::write(&more_trigger, "more").unwrap();
    support::wait_for_file(&done_marker, Duration::from_secs(5));
    let after =
        wait_for_read_source_contains(&api_socket, &pane_id, "recent_unwrapped", 1000, post_marker);
    assert!(
        after.contains(first_marker),
        "post-handoff output displaced the imported history instead of scrolling above it: {after:?}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_repaints_nonfocused_alternate_screen_pane() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let ready_marker = base.join("alt-ready");
    let script = base.join("alt-redraw.py");
    let redraw_marker = "HANDOFF-ALT-REDRAW";

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os
import pathlib
import signal
import time

redraw = b"\x1b[H" + {redraw_marker:?}.encode() + b"\r\n"

def handle_winch(signum, frame):
    os.write(1, redraw)

signal.signal(signal.SIGWINCH, handle_winch)
os.write(1, b"\x1b[?1049h\x1b[2J" + redraw)
pathlib.Path({ready:?}).write_text("ready")
while True:
    time.sleep(60)
"#,
            redraw_marker = redraw_marker,
            ready = ready_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split-focus-other",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": true
            }
        }),
    ));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-alt",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));
    wait_for_output(&api_socket, &pane_id, redraw_marker);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_output(&api_socket, &pane_id, redraw_marker);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_primary_screen_scrollback_history() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let ready_marker = base.join("primary-history-ready");
    let script = base.join("primary-history.py");
    let first_marker = "PRIMARY-HANDOFF-HISTORY-001";
    let last_marker = "PRIMARY-HANDOFF-HISTORY-080";

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import pathlib
import time

for i in range(1, 81):
    print(f"PRIMARY-HANDOFF-HISTORY-{{i:03d}}", flush=True)
pathlib.Path({ready:?}).write_text("ready")
while True:
    time.sleep(60)
"#,
            ready = ready_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-primary-history",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));
    wait_for_output(&api_socket, &pane_id, last_marker);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    let history = wait_for_read_source_contains(
        &api_socket,
        &pane_id,
        "recent_unwrapped",
        1000,
        first_marker,
    );
    assert!(
        history.contains(last_marker),
        "handoff preserved off-screen history but lost bottom history: {history:?}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_keyboard_protocol_for_client_input() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    let script = base.join("read-raw.py");
    let ready_marker = base.join("keyboard-ready");
    let received_marker = base.join("keyboard-received");

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os
import pathlib
import select
import sys
import tty

sys.stdout.buffer.write(b"\x1b[>5u")
sys.stdout.flush()
pathlib.Path({ready:?}).write_text("ready")
tty.setraw(sys.stdin.fileno())
ready_fds, _, _ = select.select([sys.stdin.fileno()], [], [], 5)
data = os.read(sys.stdin.fileno(), 32) if ready_fds else b""
pathlib.Path({received:?}).write_text(data.hex())
"#,
            ready = ready_marker.display().to_string(),
            received = received_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let mut client_stream = UnixStream::connect(&client_socket).unwrap();
    let (server_generation, error) = client_shell_handshake(
        &mut client_stream,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION,
        54,
        23,
    )
    .unwrap();
    assert_eq!(
        server_generation,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION
    );
    assert!(error.is_none(), "client shell handshake failed: {error:?}");
    wait_for_client_shell_bootstrap(&mut client_stream, Duration::from_secs(5))
        .expect("client shell should receive restored state before sending input");
    send_client_shell_shift_enter(&mut client_stream, &pane_id).unwrap();

    wait_for_file_contains(&received_marker, "1b5b31333b3275", Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

/// Regression (fleet verification 2026-07-13): handoff-imported panes kept
/// mouse mode bits but lost the encoder's derived event/format state.
#[test]
fn live_handoff_restores_mouse_encoder_state_for_api_input() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let script = base.join("read-mouse.py");
    let ready_marker = base.join("mouse-ready");
    let received_marker = base.join("mouse-received");
    let ready_text = "MOUSE-HANDOFF-READY";

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os
import pathlib
import select
import sys
import tty

sys.stdout.buffer.write(b"\x1b[?1049h\x1b[2J\x1b[H\x1b[?1003h\x1b[?1006h" + {ready_text:?}.encode() + b"\r\n")
sys.stdout.flush()
pathlib.Path({ready:?}).write_text("ready")
tty.setraw(sys.stdin.fileno())
ready_fds, _, _ = select.select([sys.stdin.fileno()], [], [], 15)
data = os.read(sys.stdin.fileno(), 64) if ready_fds else b""
pathlib.Path({received:?}).write_text(data.hex())
"#,
            ready_text = ready_text,
            ready = ready_marker.display().to_string(),
            received = received_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));
    wait_for_output(&api_socket, &pane_id, ready_text);

    let before = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:get-before-handoff",
            "method": "pane.get",
            "params": {"pane_id": pane_id}
        }),
    );
    assert_eq!(before["result"]["pane"]["mouse_tracking"], true);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let imported = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:get-after-handoff",
            "method": "pane.get",
            "params": {"pane_id": pane_id}
        }),
    );
    assert_eq!(imported["result"]["pane"]["mouse_tracking"], true);

    let click = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send-mouse-after-handoff",
            "method": "pane.send_mouse",
            "params": {"pane_id": pane_id, "action": "click", "row": 2, "col": 1}
        }),
    );
    assert_eq!(
        click["result"]["delivered"], true,
        "handoff-imported mouse-tracking pane refused API mouse input: {click}"
    );
    assert_eq!(click["result"]["routing"], "mouse_report");
    wait_for_file_contains(
        &received_marker,
        "1b5b3c303b323b334d1b5b3c303b323b336d",
        Duration::from_secs(5),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_modify_other_keys_for_client_input() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    let script = base.join("read-raw.py");
    let ready_marker = base.join("modify-ready");
    let received_marker = base.join("modify-received");

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os
import pathlib
import select
import sys
import tty

sys.stdout.buffer.write(b"\x1b[>4;2m")
sys.stdout.flush()
pathlib.Path({ready:?}).write_text("ready")
tty.setraw(sys.stdin.fileno())
ready_fds, _, _ = select.select([sys.stdin.fileno()], [], [], 5)
data = os.read(sys.stdin.fileno(), 32) if ready_fds else b""
pathlib.Path({received:?}).write_text(data.hex())
"#,
            ready = ready_marker.display().to_string(),
            received = received_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let mut client_stream = UnixStream::connect(&client_socket).unwrap();
    let (server_generation, error) = client_shell_handshake(
        &mut client_stream,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION,
        54,
        23,
    )
    .unwrap();
    assert_eq!(
        server_generation,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION
    );
    assert!(error.is_none(), "client shell handshake failed: {error:?}");
    wait_for_client_shell_bootstrap(&mut client_stream, Duration::from_secs(5))
        .expect("client shell should receive restored state before sending input");
    send_client_shell_shift_enter(&mut client_stream, &pane_id).unwrap();

    wait_for_file_contains(
        &received_marker,
        "1b5b32373b323b31337e",
        Duration::from_secs(5),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_accepts_canonical_pane_id_from_child_env() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let pane_id_marker = base.join("pane-id");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:print-id",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("printf '%s' \"$HERDR_PANE_ID\" > {}", pane_id_marker.display()), "keys": ["Enter"]}
        }),
    ));
    let old_pane_id = wait_for_file_contains(&pane_id_marker, &pane_id, Duration::from_secs(5));
    assert!(
        old_pane_id == pane_id,
        "unexpected pane id from env: {old_pane_id:?}"
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:old-pane-report",
            "method": "pane.report_agent",
            "params": {
                "pane_id": old_pane_id,
                "source": "handoff-test",
                "agent": "pi",
                "state": "working"
            }
        }),
    ));
    let agents = request(
        &api_socket,
        serde_json::json!({"id":"test:agent-list","method":"agent.list","params":{}}),
    );
    let found = agents["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|agent| {
            agent["agent"].as_str() == Some("pi")
                && agent["agent_status"].as_str() == Some("working")
        });
    assert!(
        found,
        "old pane id report did not update restored pane: {agents}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_keeps_unmanaged_agent_name_bound_to_saved_session() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let old_session = base.join("old-session.jsonl");
    let new_session = base.join("new-session.jsonl");
    fs::create_dir_all(&base).unwrap();
    let pi = support::InPaneReporter::write(&base, "pi", &api_socket);

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-agent",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": pi.command(), "keys": ["Enter"]}
        }),
    ));
    pi.wait_until_started(Duration::from_secs(5));
    pi.ok(&[
        "pane",
        "report-agent-session",
        &pane_id,
        "--source",
        "herdr:pi",
        "--agent",
        "pi",
        "--seq",
        "1",
        "--agent-session-path",
        &old_session.display().to_string(),
        "--session-start-source",
        "startup",
    ]);
    pi.ok(&[
        "pane",
        "report-agent",
        &pane_id,
        "--source",
        "herdr:pi",
        "--agent",
        "pi",
        "--state",
        "idle",
        "--seq",
        "2",
        "--agent-session-path",
        &old_session.display().to_string(),
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = request(
            &api_socket,
            serde_json::json!({
                "id": "test:agent:wait-for-process",
                "method": "agent.get",
                "params": {"target": pane_id}
            }),
        );
        if response.get("result").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "agent process was not detected: {response}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:agent:rename",
            "method": "agent.rename",
            "params": {"target": pane_id, "name": "reviewer"}
        }),
    ));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    pi.ok(&[
        "pane",
        "report-agent-session",
        &pane_id,
        "--source",
        "herdr:pi",
        "--agent",
        "pi",
        "--seq",
        "3",
        "--agent-session-path",
        &new_session.display().to_string(),
        "--session-start-source",
        "new",
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let old_name = request(
            &api_socket,
            serde_json::json!({
                "id": "test:agent:get-old-name",
                "method": "agent.get",
                "params": {"target": "reviewer"}
            }),
        );
        if old_name["error"]["code"] == "agent_not_found" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "old session alias was not cleared: {old_name}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

fn pane_status_and_date(socket_path: &Path, pane_id: &str) -> (String, u64) {
    let response = request(
        socket_path,
        serde_json::json!({
            "id": "test:pane:get-status",
            "method": "pane.get",
            "params": {"pane_id": pane_id}
        }),
    );
    let pane = &response["result"]["pane"];
    let status = pane["agent_status"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let changed_at = pane["agent_status_changed_at"]
        .as_u64()
        .unwrap_or_else(|| panic!("pane carries agent_status_changed_at: {response}"));
    (status, changed_at)
}

fn wait_for_pane_status(socket_path: &Path, pane_id: &str, status: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (current, changed_at) = pane_status_and_date(socket_path, pane_id);
        if current == status {
            return changed_at;
        }
        assert!(
            Instant::now() < deadline,
            "pane never reported {status}; last {current}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn live_handoff_preserves_osc_detection_evidence() {
    live_handoff_with_title_only_working("working", Duration::from_secs(22));
}

#[test]
fn live_handoff_keeps_the_title_only_grace_for_an_idle_agent() {
    live_handoff_with_title_only_working("idle", Duration::from_secs(8));
}

#[test]
fn live_handoff_drops_osc_evidence_when_the_agent_exits_before_import() {
    live_handoff_does_not_revive_previous_agent_osc(false);
}

#[test]
fn live_handoff_drops_osc_evidence_on_a_replacement_of_the_same_agent_kind() {
    live_handoff_does_not_revive_previous_agent_osc(true);
}

fn live_handoff_does_not_revive_previous_agent_osc(replacement_before_import: bool) {
    use std::os::unix::fs::PermissionsExt;

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let agent = bin.join("pi");
    fs::write(
        &agent,
        "#!/bin/sh\n[ \"$#\" -eq 0 ] || exit 0\n\
         if [ ! -f \"$FIXTURE_STOP\" ]; then\n\
             printf '\\033]2;previous-title\\007\\033]9;4;3;\\007'\n\
             while [ ! -f \"$FIXTURE_STOP\" ]; do sleep 0.05; done\n\
         else\n\
             : > \"$FIXTURE_RETURNED\"\n\
             IFS= read -r line\n\
         fi\n",
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let importer = base.join("import");
    // The exporter has taken its snapshot by the time it runs the import
    // executable. Let the old agent exit before the replacement can probe.
    fs::write(
        &importer,
        "#!/bin/sh\n: > \"$FIXTURE_STOP\"\n\
         for attempt in $(seq 100); do\n\
             if [ -f \"$FIXTURE_RETURNED\" ]; then exec \"$FIXTURE_IMPORTER\" \"$@\"; fi\n\
             sleep 0.05\n\
         done\n\
         exit 1\n",
    )
    .unwrap();
    fs::set_permissions(&importer, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = r#"
id = "pi"

[[rules]]
id = "previous_title"
region = "osc_title"
state = "blocked"
visible_blocker = true
contains = ["previous-title"]

[[rules]]
id = "previous_progress"
region = "osc_progress"
state = "blocked"
visible_blocker = true
contains = ["4;3;"]
"#;
    for dir in ["herdr", "herdr-dev"] {
        let overrides = config_home.join(dir).join("agent-detection");
        fs::create_dir_all(&overrides).unwrap();
        fs::write(overrides.join("pi.toml"), manifest).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let stop = base.join("stop");
    let returned = base.join("returned");
    let spawned = spawn_server_with_config_and_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        "onboarding = false\n[terminal]\nshell_mode = \"non_login\"\n",
        &[
            ("PATH", &path),
            ("HOME", base.to_str().unwrap()),
            ("FIXTURE_STOP", stop.to_str().unwrap()),
            ("FIXTURE_RETURNED", returned.to_str().unwrap()),
            ("FIXTURE_IMPORTER", env!("CARGO_BIN_EXE_herdr")),
        ],
    );
    let _stop_import_on_failure = StopTestServerOnDrop(api_socket.clone());
    register_runtime_dir(&runtime_dir);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    let created = request(
        &api_socket,
        serde_json::json!({
            "id":"create", "method":"workspace.create", "params":{"cwd":base,"focus":true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let enter = |text: &str| {
        assert_ok(request(
            &api_socket,
            serde_json::json!({
                "id":"input", "method":"pane.send_input",
                "params":{"pane_id":pane_id,"text":text,"keys":["Enter"]}
            }),
        ));
    };
    if replacement_before_import {
        enter("pi; pi");
    } else {
        enter(r#"pi; : > "$FIXTURE_RETURNED""#);
    }
    wait_for_pane_status(&api_socket, pane_id, "blocked");
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id":"handoff","method":"server.live_handoff","params":{"import_exe":importer}
        }),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    if !replacement_before_import {
        // Leave the shell in the foreground over the first probe.
        thread::sleep(Duration::from_millis(750));
        enter("pi");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let response = request(
            &api_socket,
            serde_json::json!({
                "id":"explain", "method":"agent.explain", "params":{"target":pane_id}
            }),
        );
        let explain = &response["result"]["explain"];
        if explain["agent"] == "pi" {
            assert_eq!(explain["state"], "idle", "{response}");
            assert_eq!(
                explain["matched_rule"],
                serde_json::Value::Null,
                "{response}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "replacement agent not detected: {response}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    wait_for_pane_status(&api_socket, pane_id, "idle");
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"stop","method":"server.stop","params":{}}),
    ));
    cleanup_test_base(&base);
}

fn live_handoff_with_title_only_working(captured_status: &str, observation: Duration) {
    use std::os::unix::fs::PermissionsExt;

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let agent = bin.join("pi");
    // An established turn gets a neutral screen update. For the idle claim,
    // the title changes over an identical screen, including no echoed input.
    fs::write(
        &agent,
        "#!/bin/sh\n[ \"$#\" -eq 0 ] || exit 0\nstty -echo\nIFS= read -r line\n\
         printf '\\033]2;busy-marker\\007\\033]9;4;3;\\007'\n\
         if [ \"$line\" = working ]; then printf 'turn started\\n'; fi\n\
         IFS= read -r line\n",
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = r#"
id = "pi"

[[rules]]
id = "test_title_busy"
region = "osc_title"
state = "working"
visible_working = true
priority = 10
contains = ["busy-marker"]

[[rules]]
id = "test_progress"
region = "osc_progress"
state = "idle"
contains = ["4;3;"]
"#;
    for dir in ["herdr", "herdr-dev"] {
        let overrides = config_home.join(dir).join("agent-detection");
        fs::create_dir_all(&overrides).unwrap();
        fs::write(overrides.join("pi.toml"), manifest).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let spawned = spawn_server_with_config_and_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        "onboarding = false\n[terminal]\nshell_mode = \"non_login\"\n",
        &[("PATH", &path), ("HOME", base.to_str().unwrap())],
    );
    let _stop_import_on_failure = StopTestServerOnDrop(api_socket.clone());
    register_runtime_dir(&runtime_dir);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "create", "method": "workspace.create", "params": {"cwd": base, "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "start",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "pi", "keys": ["Enter"]}
        }),
    ));
    let explain = || {
        request(
            &api_socket,
            serde_json::json!({
                "id": "explain", "method": "agent.explain", "params": {"target": pane_id}
            }),
        )
    };
    let assert_evidence = || {
        // The replacement starts accepting requests before its independent
        // process probe has identified the still-running agent.
        let deadline = Instant::now() + Duration::from_secs(10);
        let response = loop {
            let response = explain();
            if response["result"]["explain"]["matched_rule"]["id"] == "test_title_busy"
                || (response["result"]["explain"]["agent"] == "pi" && captured_status == "working")
            {
                break response;
            }
            assert!(
                Instant::now() < deadline,
                "agent not identified: {response}"
            );
            thread::sleep(Duration::from_millis(50));
        };
        let result = &response["result"]["explain"];
        assert_eq!(result["working_from_title_only"], true, "{response}");
        assert!(
            result["evaluated_rules"]
                .as_array()
                .unwrap()
                .iter()
                .any(|rule| { rule["id"] == "test_progress" && rule["matched"] == true }),
            "{response}"
        );
    };
    wait_for_pane_status(&api_socket, pane_id, "idle");
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "turn",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": captured_status, "keys": ["Enter"]}
        }),
    ));
    let changed_at = wait_for_pane_status(&api_socket, pane_id, captured_status);
    assert_evidence();

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    assert_evidence();
    let deadline = Instant::now() + observation;
    loop {
        assert_eq!(
            pane_status_and_date(&api_socket, pane_id),
            (captured_status.to_owned(), changed_at),
        );
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"stop","method":"server.stop","params":{}}),
    ));
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_keeps_stale_terminal_history_across_generations() {
    use serde_json::json;

    let _lock = test_lock();
    let base = unique_test_dir();
    let runtime = base.join("runtime");
    let socket = runtime.join("herdr.sock");
    let spawned = spawn_server_with_config_and_env(
        &base.join("config"),
        &runtime,
        &socket,
        "onboarding = false\n[websocket_api]\nreach = \"handoff-host\"\n",
        &[],
    );
    register_runtime_dir(&runtime);
    wait_for_socket(&socket, Duration::from_secs(10));
    let stop = StopTestServerOnDrop(socket.clone());
    let ask = |method: &str, params| {
        request(
            &socket,
            json!({"id":method,"method":method,"params":params}),
        )
    };
    let created = ask("workspace.create", json!({"cwd":base,"focus":true}));
    let pane = &created["result"]["root_pane"];
    let pane_id = pane["pane_id"].as_str().unwrap();
    let pane_ref = pane["pane_ref"].as_str().unwrap();
    assert_eq!(pane_ref, format!("handoff-host/{pane_id}"));
    let first = pane["terminal_id"].as_str().unwrap();
    let reporter = support::InPaneReporter::write(&base, "claude", &socket);
    assert_ok(ask(
        "pane.send_input",
        json!({"pane_id":pane_id,"text":reporter.command(),"keys":["Enter"]}),
    ));
    reporter.wait_until_started(Duration::from_secs(10));
    reporter.ok(&[
        "pane",
        "report-agent-session",
        pane_id,
        "--source",
        "herdr:claude",
        "--agent",
        "claude",
        "--seq",
        "1",
        "--agent-session-id",
        "handoff-history-session",
        "--session-start-source",
        "startup",
    ]);

    let stale = |terminal: &str| {
        let reply = ask("pane.read", json!({"pane_id":terminal,"source":"visible"}));
        assert_eq!(reply["error"]["code"], "pane_not_found", "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains(pane_ref), "{message}");
    };
    let live_terminal = || {
        ask("pane.get", json!({"pane_id":pane_ref}))["result"]["pane"]["terminal_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let original_pid = spawned.child.process_id().unwrap();
    assert_ok(ask("server.live_handoff", json!({})));
    let replacement_pid =
        wait_for_replacement_server_pid(&runtime, original_pid, Duration::from_secs(10));
    drop(spawned);
    wait_for_api(&socket, Duration::from_secs(10));
    let second = live_terminal();
    assert_ne!(second, first);
    stale(first);

    assert_ok(ask("server.live_handoff", json!({})));
    wait_for_replacement_server_pid(&runtime, replacement_pid, Duration::from_secs(10));
    wait_for_api(&socket, Duration::from_secs(10));
    let third = live_terminal();
    assert_ne!(third, second);
    stale(first);
    stale(&second);

    drop(stop);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_keeps_the_date_of_a_working_agent_with_a_resumable_session() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let fake_claude = base.join("claude");
    fs::create_dir_all(&base).unwrap();
    let claude = support::PaneCommandInbox::new(&base.join("claude-inbox"), &api_socket);
    // Named like the agent so process detection finds it, drawing what the
    // screen detector reads as a turn in progress, and running the reports
    // the test hands it from inside the pane.
    fs::write(
        &fake_claude,
        concat!(
            "#!/usr/bin/env python3\n",
            "import os, subprocess, sys, time\n",
            "inbox = sys.argv[1]\n",
            "n = 0\n",
            "k = 0\n",
            "while True:\n",
            "    n += 1\n",
            "    sys.stdout.write('\\x1b]0;\\u280b Working\\x07')\n",
            "    sys.stdout.write('\\u273b Thinking\\u2026 (%ds \\u00b7 esc to interrupt)\\r\\n' % n)\n",
            "    sys.stdout.flush()\n",
            "    for _ in range(20):\n",
            "        cmd = os.path.join(inbox, '%d.cmd' % k)\n",
            "        if os.path.exists(cmd):\n",
            "            with open(os.path.join(inbox, '%d.out' % k), 'w') as out:\n",
            "                code = subprocess.call(['/bin/sh', cmd], stdout=out, stderr=subprocess.STDOUT)\n",
            "            tmp = os.path.join(inbox, '%d.tmp' % k)\n",
            "            with open(tmp, 'w') as status:\n",
            "                status.write('%d\\n' % code)\n",
            "            os.rename(tmp, os.path.join(inbox, '%d.status' % k))\n",
            "            k += 1\n",
            "        time.sleep(0.05)\n",
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-agent",
            "method": "pane.send_input",
            "params": {
                "pane_id": pane_id,
                "text": format!("{} {}", fake_claude.display(), claude.dir().display()),
                "keys": ["Enter"]
            }
        }),
    ));
    wait_for_pane_status(&api_socket, &pane_id, "working");
    // A session the new process could resume is what separates this pane
    // from one that carries nothing but its screen across the handoff.
    claude.ok(&[
        "pane",
        "report-agent-session",
        &pane_id,
        "--source",
        "herdr:claude",
        "--agent",
        "claude",
        "--seq",
        "1",
        "--agent-session-id",
        "claude-session",
        "--session-start-source",
        "startup",
    ]);
    let working_since = wait_for_pane_status(&api_socket, &pane_id, "working");
    // Let the clock move past the date being carried, so a date minted by the
    // new process cannot coincide with it.
    thread::sleep(Duration::from_millis(2_100));
    assert_eq!(
        pane_status_and_date(&api_socket, &pane_id),
        ("working".to_string(), working_since)
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let after = wait_for_pane_status(&api_socket, &pane_id, "working");
    // Give detection time to have classified the pane rather than reading
    // the claim the restore carried.
    thread::sleep(Duration::from_millis(3_000));
    let settled = pane_status_and_date(&api_socket, &pane_id);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);

    assert_eq!(
        after, working_since,
        "working since the same moment after the handoff"
    );
    assert_eq!(
        settled,
        ("working".to_string(), working_since),
        "detection confirming working keeps the carried date"
    );
}

#[test]
fn live_handoff_preserves_completion_sequences_and_the_allocation_floor() {
    let _lock = test_lock();
    struct Session {
        base: PathBuf,
        socket: PathBuf,
        server: Option<SpawnedHerdr>,
    }
    impl Drop for Session {
        fn drop(&mut self) {
            let _ = try_request(
                &self.socket,
                serde_json::json!({
                    "id": "stop", "method": "server.stop", "params": {}
                }),
            );
            drop(self.server.take());
            cleanup_test_base(&self.base);
        }
    }
    let base = unique_test_dir();
    let runtime_dir = base.join("runtime");
    let socket = runtime_dir.join("herdr.sock");
    register_runtime_dir(&runtime_dir);
    let server = spawn_server(&base.join("config"), &runtime_dir, &socket);
    let mut session = Session {
        base,
        socket,
        server: Some(server),
    };
    wait_for_socket(&session.socket, Duration::from_secs(10));
    let created = request(
        &session.socket,
        serde_json::json!({
            "id": "create", "method": "workspace.create", "params": {"cwd": session.base}
        }),
    );
    let workspace = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap();
    let completed = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let new_pane = || {
        let response = request(
            &session.socket,
            serde_json::json!({
                "id": "tab", "method": "tab.create", "params": {"workspace_id": workspace, "focus": false}
            }),
        );
        response["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let idle = new_pane();
    let retired = new_pane();
    let report = |pane: &str, state: &str, seq: u64| {
        assert_ok(request(
            &session.socket,
            serde_json::json!({
                "id": "report", "method": "pane.report_agent", "params": {
                    "pane_id": pane, "agent": "pi", "source": "custom:sequence-test",
                    "state": state, "seq": seq
                }
            }),
        ));
    };
    let pane = |pane_id: &str| {
        request(
            &session.socket,
            serde_json::json!({
                "id": "get", "method": "pane.get", "params": {"pane_id": pane_id}
            }),
        )["result"]["pane"]
            .clone()
    };
    report(completed, "working", 1);
    report(completed, "idle", 2);
    let original = pane(completed)["completion_seq"]
        .as_u64()
        .expect("completed work");
    report(&idle, "idle", 1);
    assert!(pane(&idle)["completion_seq"].is_null());
    report(&retired, "working", 1);
    report(&retired, "idle", 2);
    let floor = pane(&retired)["completion_seq"].as_u64().unwrap();
    assert!(floor > original);
    assert_ok(request(
        &session.socket,
        serde_json::json!({
            "id": "close", "method": "pane.close", "params": {"pane_id": retired}
        }),
    ));

    for expected in [original, floor + 2] {
        assert_ok(request(
            &session.socket,
            serde_json::json!({
                "id": "handoff", "method": "server.live_handoff", "params": {}
            }),
        ));
        drop(session.server.take());
        wait_for_api(&session.socket, Duration::from_secs(10));
        assert_eq!(pane(completed)["completion_seq"], expected);
        assert!(pane(&idle)["completion_seq"].is_null());

        for (method, collection) in [("pane.list", "panes"), ("session.snapshot", "snapshot")] {
            let response = request(
                &session.socket,
                serde_json::json!({
                    "id": "read", "method": method, "params": {}
                }),
            );
            let rows = if collection == "snapshot" {
                &response["result"][collection]["panes"]
            } else {
                &response["result"][collection]
            };
            let rows = rows.as_array().expect("pane collection");
            for (id, sequence) in [(completed, Some(expected)), (idle.as_str(), None)] {
                let row = rows.iter().find(|row| row["pane_id"] == id).unwrap();
                assert_eq!(
                    row["completion_seq"],
                    serde_json::json!(sequence),
                    "{method}"
                );
            }
        }

        for id in [completed, idle.as_str()] {
            let mut stream = UnixStream::connect(&session.socket).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            writeln!(
                stream,
                "{}",
                serde_json::json!({
                    "id": "subscribe", "method": "events.subscribe", "params": {
                        "subscriptions": [{"type": "pane.agent_status_changed", "pane_id": id,
                            "agent_status": pane(id)["agent_status"]}]
                    }
                })
            )
            .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let ack: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(ack["result"]["type"], "subscription_started");
            line.clear();
            reader.read_line(&mut line).unwrap();
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["data"]["completion_seq"], pane(id)["completion_seq"]);
        }
        if expected == original {
            report(completed, "working", 3);
            report(completed, "idle", 4);
            assert_eq!(pane(completed)["completion_seq"], floor + 2);
        }
    }
}

#[test]
fn live_handoff_keeps_an_unseen_completion_done() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    fs::create_dir_all(&base).unwrap();
    let pi = support::InPaneReporter::write(&base, "pi", &api_socket);

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    // Move focus to another tab, so the agent's completion lands where nobody
    // is looking and is reported as done rather than idle.
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:tab:create",
            "method": "tab.create",
            "params": {"workspace_id": workspace_id, "focus": true}
        }),
    ));
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-agent",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": pi.command(), "keys": ["Enter"]}
        }),
    ));
    pi.wait_until_started(Duration::from_secs(5));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = request(
            &api_socket,
            serde_json::json!({
                "id": "test:agent:wait-for-process",
                "method": "agent.get",
                "params": {"target": pane_id}
            }),
        );
        if response.get("result").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "agent process was not detected: {response}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let agent_session = base.join("session.jsonl").display().to_string();
    pi.ok(&[
        "pane",
        "report-agent-session",
        &pane_id,
        "--source",
        "herdr:pi",
        "--agent",
        "pi",
        "--seq",
        "1",
        "--agent-session-path",
        &agent_session,
        "--session-start-source",
        "startup",
    ]);
    for (seq, state) in [("2", "working"), ("3", "idle")] {
        pi.ok(&[
            "pane",
            "report-agent",
            &pane_id,
            "--source",
            "herdr:pi",
            "--agent",
            "pi",
            "--state",
            state,
            "--seq",
            seq,
            "--agent-session-path",
            &agent_session,
        ]);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let response = request(
                &api_socket,
                serde_json::json!({
                    "id": "test:pane:get:report",
                    "method": "pane.get",
                    "params": {"pane_id": pane_id}
                }),
            );
            let status = response["result"]["pane"]["agent_status"].as_str();
            // An unseen idle reads as done, which is what the control below
            // waits for; here it is enough that the report was applied.
            if status.is_some_and(|status| status == state || (state == "idle" && status == "done"))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the {state} report was not applied: {response}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
    let pane_status = |id: &str| {
        let response = request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:pane:get:{id}"),
                "method": "pane.get",
                "params": {"pane_id": pane_id}
            }),
        );
        let pane = &response["result"]["pane"];
        (
            pane["agent_status"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            pane["agent_status_changed_at"].as_u64(),
            response.clone(),
        )
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let done_since = loop {
        let (status, changed_at, response) = pane_status("before");
        if status == "done" {
            break changed_at.expect("a done pane is dated");
        }
        assert!(
            Instant::now() < deadline,
            "the completion was not reported as done before the handoff: {response}"
        );
        thread::sleep(Duration::from_millis(25));
    };
    // Dates are whole seconds; let one pass so a date taken at the handoff
    // cannot equal the completion's by coincidence.
    thread::sleep(Duration::from_millis(1_100));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let (status, _, response) = pane_status("after");
    assert_eq!(
        status, "done",
        "a completion nobody saw must survive the handoff unread: {response}"
    );
    // The agent confirming it is still idle settles the restored pane: it is
    // the same unread completion, so it keeps that completion's age.
    pi.ok(&[
        "pane",
        "report-agent",
        &pane_id,
        "--source",
        "herdr:pi",
        "--agent",
        "pi",
        "--state",
        "idle",
        "--seq",
        "4",
        "--agent-session-path",
        &agent_session,
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let (status, changed_at, response) = loop {
        let observed = pane_status("settled");
        if observed.1 == Some(done_since) || Instant::now() >= deadline {
            break observed;
        }
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        status, "done",
        "the agent confirming its idle is not someone reading the pane: {response}"
    );
    assert_eq!(
        changed_at,
        Some(done_since),
        "the completion keeps the age it had before the handoff: {response}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_keeps_a_screen_detected_unseen_completion_done() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let bin = base.join("bin");
    let stop_file = base.join("pi-stop");
    fs::create_dir_all(&bin).unwrap();
    // No hooks: the agent is recognised by its process and classified from
    // its screen alone. The captured pair must stand while the new server
    // finds it idle again.
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf 'starting\\n'\nsleep 4\nprintf 'Working...\\n'\nsleep 1\nprintf '\\033[2J\\033[Hdone\\n'\nwhile [ ! -f '{}' ]; do sleep 0.05; done\n",
            stop_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/bin:/usr/bin", bin.display());

    let spawned = spawn_server_with_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &[("PATH", path.as_str())],
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    let _stop_import_on_failure = StopTestServerOnDrop(api_socket.clone());
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    // Completions on the active tab count as seen; move focus off this one.
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:tab:create",
            "method": "tab.create",
            "params": {"workspace_id": workspace_id, "focus": true}
        }),
    ));
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:start-agent",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "pi", "keys": ["Enter"]}
        }),
    ));
    let pane_status = |id: &str| {
        let response = request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:pane:get:{id}"),
                "method": "pane.get",
                "params": {"pane_id": pane_id}
            }),
        );
        let pane = &response["result"]["pane"];
        (
            pane["agent_status"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            pane["agent_status_changed_at"].as_u64(),
            response.clone(),
        )
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let done_since = loop {
        let (status, changed_at, response) = pane_status("before");
        if status == "done" {
            break changed_at.expect("a done pane is dated");
        }
        assert!(
            Instant::now() < deadline,
            "the completion was not reported as done before the handoff: {response}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let completion_seq = pane_status("completed").2["result"]["pane"]["completion_seq"]
        .as_u64()
        .expect("the screen-detected completion has a sequence");
    // Dates are whole seconds; let one pass so a date taken at the handoff
    // cannot equal the completion's by coincidence.
    thread::sleep(Duration::from_millis(1_100));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    // Poll throughout startup and reclassification, not just until the first
    // captured Done. Every successful pane.get must carry the identical pair.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut samples = 0;
    loop {
        let (status, changed_at, response) = pane_status("after");
        assert_eq!(
            status, "done",
            "handoff published a placeholder: {response}"
        );
        assert_eq!(
            changed_at,
            Some(done_since),
            "handoff re-dated the captured completion: {response}"
        );
        assert_eq!(
            response["result"]["pane"]["completion_seq"], completion_seq,
            "reacquiring the same idle must retain its completion"
        );
        samples += 1;
        if Instant::now() >= deadline {
            assert_eq!(response["result"]["pane"]["agent"], "pi");
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        samples > 20,
        "must observe the interval, not just its endpoints"
    );

    fs::write(&stop_file, "stop").unwrap();
    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_keeps_agent_started_pane_after_agent_exits() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let started_marker = base.join("agent-started");
    let exited_marker = base.join("agent-exited");
    let ready_marker = base.join("shell-ready");
    let shell_marker = base.join("shell-after-agent");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let delayed_shell = bin.join("delayed-shell");
    fs::write(&delayed_shell, "#!/bin/sh\n/bin/sleep 0.4\nexec /bin/sh\n").unwrap();
    fs::set_permissions(&delayed_shell, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport HERDR_AGENT=pi\necho started > {}\n/bin/sleep 1\necho exited > {}\n",
            started_marker.display(),
            exited_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/bin:/usr/bin", bin.display());

    let spawned = spawn_server_with_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &[
            ("PATH", path.as_str()),
            ("SHELL", delayed_shell.to_str().unwrap()),
        ],
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let workspace = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace-create",
            "method": "workspace.create",
            "params": { "cwd": "/tmp", "focus": false }
        }),
    );
    assert_ok(workspace.clone());
    let pane_id = workspace["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:shell-ready",
            "method": "pane.send_input",
            "params": {
                "pane_id": pane_id,
                "text": format!("printf ready > {}", ready_marker.display()),
                "keys": ["Enter"]
            }
        }),
    ));
    // Creation acknowledges the PTY, not an idle interactive shell. A real
    // shell command must execute before this raw agent.start request.
    support::wait_for_file(&ready_marker, Duration::from_secs(5));

    let started = request(
        &api_socket,
        serde_json::json!({
            "id": "test:agent-start",
            "method": "agent.start",
            "params": {
                "name": "handoff-agent",
                "kind": "pi",
                "pane_id": pane_id,
                "timeout_ms": 5000
            }
        }),
    );
    assert_ok(started);
    support::wait_for_file(&started_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    support::wait_for_file(&exited_marker, Duration::from_secs(5));
    thread::sleep(Duration::from_millis(300));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:shell-after-agent",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("echo alive > {}", shell_marker.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&shell_marker, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_keeps_shell_pane_after_foreground_process_exits() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let started_marker = base.join("foreground-started");
    let exited_marker = base.join("foreground-exited");
    let shell_marker = base.join("shell-after-foreground");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo started > {}; sleep 1; echo exited > {}'",
        started_marker.display(),
        exited_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run-foreground",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&started_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    support::wait_for_file(&exited_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:shell-after-foreground",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("echo alive > {}", shell_marker.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&shell_marker, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_python_http_server() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    let web_root = base.join("web");
    fs::create_dir_all(&web_root).unwrap();
    fs::write(
        web_root.join("index.html"),
        "hello-from-python-before-and-after",
    )
    .unwrap();
    let port = unused_local_port();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": web_root, "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run-python",
            "method": "pane.send_input",
            "params": {
                "pane_id": pane_id,
                "text": format!("python3 -m http.server {port} --bind 127.0.0.1"),
                "keys": ["Enter"]
            }
        }),
    ));
    wait_for_http_contains(
        port,
        "hello-from-python-before-and-after",
        Duration::from_secs(10),
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_http_contains(
        port,
        "hello-from-python-before-and-after",
        Duration::from_secs(10),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    let _ = client_socket;
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_http_servers_across_multiple_sessions() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let sessions = [
        (None, config_home.join("herdr-dev/herdr.sock")),
        (
            Some("work"),
            config_home.join("herdr-dev/sessions/work/herdr.sock"),
        ),
    ];
    let mut spawned = Vec::new();
    let mut ports = Vec::new();

    for (session_name, api_socket) in &sessions {
        let web_root = base.join(format!("web-{}", session_name.unwrap_or("default")));
        fs::create_dir_all(&web_root).unwrap();
        fs::write(
            web_root.join("index.html"),
            format!("hello-from-{}", session_name.unwrap_or("default")),
        )
        .unwrap();
        let port = unused_local_port();
        let server = if let Some(session_name) = session_name {
            spawn_named_session_server(&config_home, &runtime_dir, session_name)
        } else {
            spawn_default_session_server(&config_home, &runtime_dir)
        };
        wait_for_socket(api_socket, Duration::from_secs(10));
        let created = request(
            api_socket,
            serde_json::json!({
                "id": "test:workspace:create",
                "method": "workspace.create",
                "params": {"cwd": web_root, "focus": true}
            }),
        );
        let pane_id = created["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ok(request(
            api_socket,
            serde_json::json!({
                "id": "test:pane:run-python",
                "method": "pane.send_input",
                "params": {
                    "pane_id": pane_id,
                    "text": format!("python3 -m http.server {port} --bind 127.0.0.1"),
                    "keys": ["Enter"]
                }
            }),
        ));
        wait_for_http_contains(
            port,
            &format!("hello-from-{}", session_name.unwrap_or("default")),
            Duration::from_secs(10),
        );
        spawned.push(server);
        ports.push((port, session_name.unwrap_or("default").to_string()));
    }
    register_runtime_dir(&runtime_dir);

    for (_session_name, api_socket) in &sessions {
        assert_ok(request(
            api_socket,
            serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
        ));
    }
    drop(spawned);

    for (_session_name, api_socket) in &sessions {
        wait_for_api(api_socket, Duration::from_secs(10));
    }
    for (port, label) in ports {
        wait_for_http_contains(
            port,
            &format!("hello-from-{label}"),
            Duration::from_secs(10),
        );
    }

    for (_session_name, api_socket) in &sessions {
        let _ = request(
            api_socket,
            serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
        );
    }
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_bad_expected_protocol_rolls_back_old_server() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let marker = base.join("child.pid");
    let received_marker = base.join("received");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo READY $$ > {}; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    let child_pid = wait_for_pid_marker(&marker, Duration::from_secs(5));

    let failed = request(
        &api_socket,
        serde_json::json!({
            "id": "test:bad-handoff",
            "method": "server.live_handoff",
            "params": {"expected_protocol": 999999}
        }),
    );
    assert!(
        failed.get("error").is_some(),
        "bad protocol handoff should fail: {failed}"
    );
    wait_for_api(&api_socket, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send-after-failed-handoff",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "after-failed-handoff", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        "got:after-failed-handoff",
        Duration::from_secs(5),
    );
    wait_for_output(&api_socket, &pane_id, "got:after-failed-handoff");

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

fn live_handoff_import_failure_rolls_back_old_server_at(failure_point: &str) {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    let marker = base.join("child.pid");
    let received_marker = base.join("received");

    let spawned = spawn_server_with_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &[("HERDR_TEST_HANDOFF_IMPORT_FAIL", failure_point)],
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo READY $$ > {}; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    let child_pid = wait_for_pid_marker(&marker, Duration::from_secs(5));

    let mut handoff_params = serde_json::json!({});
    if failure_point == "aggregate_replay" {
        handoff_params["import_exe"] = serde_json::json!(oversized_replay_importer(&base));
    }
    let failed = request(
        &api_socket,
        serde_json::json!({"id":"test:handoff-fail","method":"server.live_handoff","params":handoff_params}),
    );
    assert!(
        failed.get("error").is_some(),
        "{failure_point} handoff should fail: {failed}"
    );
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);
    if failure_point == "aggregate_replay" {
        let verdict = fs::read_to_string(base.join("aggregate-refused")).unwrap();
        assert!(
            verdict.contains("handoff aggregate replay exceeds limit"),
            "real importer must reject the budget, not EOF: {verdict}"
        );
    }

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send-after-import-failure",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": failure_point, "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        &format!("got:{failure_point}"),
        Duration::from_secs(5),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_after_restored_failure_rolls_back_old_server() {
    live_handoff_import_failure_rolls_back_old_server_at("after_restored");
}

#[test]
fn live_handoff_over_aggregate_replay_keeps_old_server_and_pane_running() {
    live_handoff_import_failure_rolls_back_old_server_at("aggregate_replay");
}

/// Interpose at the socket boundary, corrupting one length prefix while the
/// real replacement binary runs its normal receiver. No descriptors reach it.
fn oversized_replay_importer(base: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = base.join("oversized-importer.py");
    fs::write(&script, format!(r#"#!/usr/bin/env python3
import errno
import pathlib
import socket
import struct
import subprocess
import sys

def line(sock):
    result = bytearray()
    while not result.endswith(b"\n"):
        chunk = sock.recv(1)
        assert chunk, "unexpected EOF"
        result += chunk
    return bytes(result)

source = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
source.settimeout(10)
source.connect(sys.argv[3])
token = sys.argv[4]
source.sendall(token.encode() + b"\n")
manifest = line(source)
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.settimeout(10)
listener.bind({relay:?})
listener.listen(1)
child = subprocess.Popen([{binary:?}, "server", "--handoff-import", {relay:?}, token], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
try:
    replacement, _ = listener.accept()
    replacement.settimeout(10)
    assert line(replacement) == token.encode() + b"\n"
    replacement.sendall(manifest)
    ack = line(replacement)
    assert ack == b"validated replay-frames\n"
    source.sendall(ack)
    replacement.sendall(struct.pack("<8sIQ", b"HRD-RPL1", 0, 32 * 1024 * 1024 + 1))
    # The importer can refuse the header and close before this runs; macOS
    # then reports the socket as not connected.
    try:
        replacement.shutdown(socket.SHUT_WR)
    except OSError as err:
        if err.errno != errno.ENOTCONN:
            raise
    _, error = child.communicate(timeout=10)
    assert child.returncode != 0
    assert b"handoff aggregate replay exceeds limit" in error, error
    pathlib.Path({verdict:?}).write_bytes(error)
finally:
    if child.poll() is None:
        child.kill()
        child.wait()
    source.close()
"#,
        relay = base.join("replay-relay.sock").display().to_string(),
        binary = env!("CARGO_BIN_EXE_herdr"),
        verdict = base.join("aggregate-refused").display().to_string(),
    )).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn websocket_config(port: u16, token: &str) -> String {
    format!(
        "onboarding = false\n[websocket_api]\nbind = \"127.0.0.1:{port}\"\ntoken = \"{token}\"\n"
    )
}

fn websocket_request(addr: SocketAddr, token: &str) -> tungstenite::handshake::client::Request {
    let mut request = format!("ws://{addr}").into_client_request().unwrap();
    request.headers_mut().insert(
        tungstenite::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    request
}

fn websocket_connect(addr: SocketAddr, token: &str) -> WebSocket<TcpStream> {
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    match tungstenite::client::client(websocket_request(addr, token), stream) {
        Ok((websocket, _response)) => websocket,
        Err(err) => panic!("websocket handshake with token {token:?} failed: {err}"),
    }
}

fn wait_for_websocket_listener(addr: SocketAddr, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("websocket listener did not appear at {addr}");
}

fn websocket_ping(websocket: &mut WebSocket<TcpStream>) -> serde_json::Value {
    websocket
        .send(Message::text(
            r#"{"id":"test:ws:ping","method":"ping","params":{}}"#,
        ))
        .unwrap();
    loop {
        match websocket.read() {
            Ok(Message::Text(text)) => return serde_json::from_str(text.as_str()).unwrap(),
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
            other => panic!("unexpected websocket read while waiting for pong: {other:?}"),
        }
    }
}

fn assert_websocket_pong(addr: SocketAddr, token: &str) {
    let mut websocket = websocket_connect(addr, token);
    let pong = websocket_ping(&mut websocket);
    assert_eq!(pong["result"]["type"], "pong", "token {token:?}: {pong}");
}

fn assert_websocket_rejected(addr: SocketAddr, token: &str) {
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    match tungstenite::client::client(websocket_request(addr, token), stream) {
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
            assert_eq!(
                response.status().as_u16(),
                401,
                "token {token:?} should be rejected"
            )
        }
        Err(tungstenite::HandshakeError::Failure(other)) => {
            panic!("expected http 401 for token {token:?}, got: {other:?}")
        }
        Err(tungstenite::HandshakeError::Interrupted(_)) => {
            panic!("handshake with token {token:?} timed out instead of being rejected")
        }
        Ok(_) => panic!("token {token:?} should be rejected, but the handshake succeeded"),
    }
}

#[test]
fn live_handoff_failure_keeps_reloaded_websocket_token() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let client_socket = runtime_dir.join("herdr-client.sock");
    let port = unused_local_port();
    let ws_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let startup_token = "startup-token-a";
    let rotated_token = "rotated-token-b";

    let spawned = spawn_server_with_config_and_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &websocket_config(port, startup_token),
        &[("HERDR_TEST_HANDOFF_IMPORT_FAIL", "after_restored")],
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    wait_for_websocket_listener(ws_addr, Duration::from_secs(10));
    assert_websocket_pong(ws_addr, startup_token);

    write_config_everywhere(&config_home, &websocket_config(port, rotated_token));
    let reloaded = request(
        &api_socket,
        serde_json::json!({"id":"test:reload","method":"server.reload_config","params":{}}),
    );
    assert_eq!(reloaded["result"]["type"], "config_reload", "{reloaded}");
    assert_websocket_pong(ws_addr, rotated_token);
    assert_websocket_rejected(ws_addr, startup_token);

    // The replacement fails after the old server released its public
    // sockets, so the old server rebinds the websocket listener.
    let failed = request(
        &api_socket,
        serde_json::json!({"id":"test:handoff-fail","method":"server.live_handoff","params":{}}),
    );
    assert!(
        failed.get("error").is_some(),
        "after_restored handoff should fail: {failed}"
    );
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    wait_for_websocket_listener(ws_addr, Duration::from_secs(10));

    assert_websocket_pong(ws_addr, rotated_token);
    assert_websocket_rejected(ws_addr, startup_token);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_moves_websocket_listener_to_replacement_server() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    let port = unused_local_port();
    let ws_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let token = "handoff-token";

    let spawned = spawn_server_with_config_and_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &websocket_config(port, token),
        &[],
    );
    let old_pid = spawned.child.process_id().expect("old server pid");
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    wait_for_websocket_listener(ws_addr, Duration::from_secs(10));

    let mut old_websocket = websocket_connect(ws_addr, token);
    let pong = websocket_ping(&mut old_websocket);
    assert_eq!(pong["result"]["type"], "pong", "{pong}");

    // The replacement can bind the port only if the old server released it.
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let replacement_pid =
        wait_for_replacement_server_pid(&runtime_dir, old_pid, Duration::from_secs(10));
    assert_ne!(replacement_pid, old_pid);
    wait_for_api(&api_socket, Duration::from_secs(10));

    // The old server's websocket connection ends with the old listener.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match old_websocket.read() {
            Ok(Message::Close(_)) => continue,
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
            Ok(other) => panic!("unexpected message on the old websocket: {other:?}"),
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(
                    Instant::now() < deadline,
                    "the old websocket stayed open after the handoff"
                );
            }
            Err(_) => break,
        }
    }

    wait_for_websocket_listener(ws_addr, Duration::from_secs(10));
    assert_websocket_pong(ws_addr, token);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

/// The legacy replay contract a pre-frames importer enforces: replay rides
/// inline in the one-line manifest under a shared total and a per-pane cap,
/// and the manifest line itself is frame-capped. These numbers are the
/// frozen legacy contract — they must not follow the modern limits upward.
const LEGACY_MAX_REPLAY_BYTES_PER_PANE: usize = 256 * 1024;
const LEGACY_MAX_REPLAY_BYTES_TOTAL: usize = 6 * 1024 * 1024;
const LEGACY_MAX_MANIFEST_LINE_BYTES: usize = 16 * 1024 * 1024;

fn pane_fill_script(base: &Path) -> PathBuf {
    let script = base.join("fill-scrollback.py");
    fs::write(
        &script,
        r##"import pathlib
import sys
import time

tag = sys.argv[1]
done = sys.argv[2]
rows = int(sys.argv[3])
for n in range(1, rows + 1):
    line = f"FH-{tag}-ROW-{n:05}-"
    line += "#" * max(0, 76 - len(line))
    print(line)
sys.stdout.flush()
pathlib.Path(done).write_text("done")
while True:
    time.sleep(60)
"##,
    )
    .unwrap();
    script
}

fn pane_fill_row(tag: &str, row: usize) -> String {
    format!("FH-{tag}-ROW-{row:05}")
}

/// A handoff of many panes must carry every pane's full scrollback to the
/// replacement server, far beyond the legacy shared budget (~100 KiB per
/// pane at this pane count), and report what it moved.
#[test]
fn live_handoff_carries_full_scrollback_across_many_panes() {
    measure_many_pane_handoff(60, 2_500, 0);
}

#[test]
fn live_handoff_shares_aggregate_budget_and_keeps_small_panes_whole() {
    measure_many_pane_handoff(90, 6_000, 10);
}

fn measure_many_pane_handoff(panes_count: usize, rows: usize, small_panes: usize) {
    let row_counts: Vec<usize> = (0..panes_count)
        .map(|index| if index < small_panes { 100 } else { rows })
        .collect();

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    fs::create_dir_all(&base).unwrap();
    let fill = pane_fill_script(&base);

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let server_pid = spawned
        .child
        .process_id()
        .expect("test server should expose pid");

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    for index in 1..panes_count {
        assert_ok(request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:tab:create-{index}"),
                "method": "tab.create",
                "params": {"workspace_id": workspace_id, "focus": false}
            }),
        ));
    }
    wait_for_server_ptmx_fd_count(server_pid, panes_count, Duration::from_secs(60));

    let panes = request(
        &api_socket,
        serde_json::json!({"id":"test:pane:list","method":"pane.list","params":{}}),
    );
    let pane_ids: Vec<String> = panes["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["pane_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(pane_ids.len(), panes_count);

    for (index, pane_id) in pane_ids.iter().enumerate() {
        let tag = format!("{index:02}");
        assert_ok(request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:pane:fill-{index}"),
                "method": "pane.send_input",
                "params": {
                    "pane_id": pane_id,
                    "text": format!(
                        "python3 {} {} {} {}",
                        fill.display(),
                        tag,
                        base.join(format!("fill-done-{tag}")).display(),
                        row_counts[index]
                    ),
                    "keys": ["Enter"]
                }
            }),
        ));
    }
    for index in 0..panes_count {
        support::wait_for_file(
            &base.join(format!("fill-done-{index:02}")),
            Duration::from_secs(60),
        );
    }
    // The done file only proves the child flushed; wait until the terminal
    // actually shows the last row before snapshotting for handoff.
    for (index, pane_id) in pane_ids.iter().enumerate() {
        wait_for_output(
            &api_socket,
            pane_id,
            &pane_fill_row(&format!("{index:02}"), row_counts[index]),
        );
    }

    let (memory_stop, memory_receiver) = std::sync::mpsc::channel::<()>();
    let log_paths = [
        config_home.join("herdr-dev/herdr-server.log"),
        config_home.join("herdr/herdr-server.log"),
    ];
    let memory_sampler = thread::spawn(move || {
        let mut importer_pid = None;
        let mut peak_rss_bytes = 0u64;
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            memory_receiver.recv_timeout(Duration::from_millis(20))
        {
            if importer_pid.is_none() {
                importer_pid = log_paths
                    .iter()
                    .filter_map(|path| fs::read_to_string(path).ok())
                    .flat_map(|text| {
                        text.lines()
                            .filter(|line| line.contains("spawned handoff import server"))
                            .filter_map(|line| {
                                line.split_whitespace().find_map(|field| {
                                    field
                                        .strip_prefix("pid=")
                                        .and_then(|pid| pid.parse::<u32>().ok())
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .next();
            }
            if let Some(pid) = importer_pid {
                if let Ok(output) = std::process::Command::new("ps")
                    .args(["-o", "rss=", "-p", &pid.to_string()])
                    .output()
                {
                    if let Ok(kib) = String::from_utf8_lossy(&output.stdout)
                        .trim()
                        .parse::<u64>()
                    {
                        peak_rss_bytes = peak_rss_bytes.max(kib * 1024);
                    }
                }
            }
        }
        peak_rss_bytes
    });
    let started = Instant::now();
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let handoff_elapsed = started.elapsed();
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(30));
    drop(memory_stop);
    let peak_importer_rss_bytes = memory_sampler.join().unwrap();

    for (index, pane_id) in pane_ids.iter().enumerate() {
        let tag = format!("{index:02}");
        // pane.read caps a window at 1,000 rows, so page: a far offset clamps
        // to the oldest window, the zero-offset read anchors at the newest.
        let oldest = if small_panes == 0 || index < small_panes {
            wait_for_read_offset_contains(&api_socket, pane_id, 1_000_000, &pane_fill_row(&tag, 1))
        } else {
            let oldest = wait_for_read_offset_contains(
                &api_socket,
                pane_id,
                1_000_000,
                &format!("FH-{tag}-ROW-"),
            );
            assert!(
                !oldest.contains(&pane_fill_row(&tag, 1)),
                "large pane {tag} should drop oldest rows"
            );
            oldest
        };
        let newest = wait_for_read_source_contains(
            &api_socket,
            pane_id,
            "recent_unwrapped",
            1000,
            &pane_fill_row(&tag, row_counts[index]),
        );
        assert!(
            !oldest.is_empty() && !newest.is_empty(),
            "pane {tag} should hold its first and last fill rows after the handoff"
        );
    }

    let mut replay_report = String::new();
    let mut received_report = String::new();
    for log in [
        config_home.join("herdr-dev/herdr-server.log"),
        config_home.join("herdr/herdr-server.log"),
    ] {
        let Ok(text) = fs::read_to_string(&log) else {
            continue;
        };
        if let Some(line) = text
            .lines()
            .rev()
            .find(|line| line.contains("live handoff replay exported"))
        {
            replay_report = line.to_string();
            received_report = text
                .lines()
                .rev()
                .find(|line| line.contains("live handoff replay received"))
                .unwrap_or_default()
                .to_string();
            break;
        }
    }
    assert!(
        !replay_report.is_empty(),
        "the exporting server should log the replay it carried"
    );
    let field = |line: &str, name: &str| -> usize {
        line.split_whitespace()
            .find_map(|part| {
                part.strip_prefix(&format!("{name}="))
                    .and_then(|value| value.parse().ok())
            })
            .unwrap_or_else(|| panic!("missing {name}: {line}"))
    };
    assert!(
        field(&replay_report, "replay_bytes") <= 32 * 1024 * 1024,
        "{replay_report}"
    );
    assert!(
        field(&received_report, "replay_bytes") <= 32 * 1024 * 1024,
        "{received_report}"
    );
    if small_panes > 0 {
        assert_eq!(
            field(&replay_report, "panes_cut"),
            panes_count - small_panes
        );
        assert!(field(&replay_report, "bytes_dropped") > 0);
        assert!(
            field(&received_report, "replay_bytes") > 31 * 1024 * 1024,
            "water filling should use the available budget: {received_report}"
        );
    } else {
        assert_eq!(field(&replay_report, "panes_cut"), 0);
        assert_eq!(field(&replay_report, "bytes_dropped"), 0);
    }
    eprintln!(
        "handoff measurement: panes={panes_count} rows_per_pane={rows} elapsed={handoff_elapsed:?} small_panes={small_panes} peak_importer_rss_bytes={peak_importer_rss_bytes} report={replay_report} received={received_report}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

/// Rollback safety: an export toward an importer that predates replay frames
/// must look exactly like a legacy export — one manifest line within the
/// legacy frame cap, replay inline within the legacy per-pane and total
/// budgets, and no replay frames on the wire. This mock plays the legacy
/// importer end to end: it never acknowledges frame support, enforces every
/// legacy limit, and fails if any byte besides the commit line follows the
/// descriptor transfer.
#[test]
fn live_handoff_export_to_a_legacy_importer_stays_within_legacy_limits() {
    const PANES: usize = 3;
    const ROWS: usize = 4_000;

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("herdr.sock");
    fs::create_dir_all(&base).unwrap();
    let fill = pane_fill_script(&base);
    let verdict = base.join("legacy-importer-verdict.json");
    let importer = base.join("legacy-importer.py");

    fs::write(
        &importer,
        format!(
            r#"#!/usr/bin/env python3
import json
import socket
import struct
import sys

VERDICT = {verdict:?}
LEGACY_PER_PANE = {legacy_per_pane}
LEGACY_TOTAL = {legacy_total}
LEGACY_LINE = {legacy_line}


def fail(message):
    with open(VERDICT, "w") as handle:
        json.dump({{"ok": False, "error": message}}, handle)
    sys.exit(1)


def read_line_capped(sock, cap):
    line = bytearray()
    while True:
        chunk = sock.recv(1)
        if not chunk:
            fail("handoff stream closed while reading a line")
        line += chunk
        if chunk == b"\n":
            return bytes(line)
        if len(line) > cap:
            fail(f"manifest line exceeded the legacy cap: {{len(line)}} bytes")


try:
    socket_path = sys.argv[3]
    token = sys.argv[4]
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(socket_path)
    sock.sendall(token.encode() + b"\n")

    raw_line = read_line_capped(sock, LEGACY_LINE)
    if len(raw_line) > LEGACY_LINE:
        fail(f"manifest line exceeded the legacy cap: {{len(raw_line)}} bytes")
    manifest = json.loads(raw_line.decode())
    if manifest["version"] != 1:
        fail(f"legacy importers only accept manifest version 1, got {{manifest['version']}}")
    if "replay-frames" not in manifest.get("extensions", []):
        fail("the exporter did not advertise replay-frames in the manifest")
    panes = manifest["panes"]
    pane_bytes = []
    total = 0
    per_pane_cap = min(LEGACY_PER_PANE, LEGACY_TOTAL // max(len(panes), 1))
    for pane in panes:
        history = pane.get("initial_history_ansi") or ""
        pane_bytes.append(len(history))
        total += len(history)
        if len(history) > per_pane_cap:
            fail(
                f"pane {{pane['pane_id']}} carried {{len(history)}} inline replay bytes, "
                f"over the legacy per-pane budget {{per_pane_cap}}"
            )
    if total > LEGACY_TOTAL:
        fail(f"inline replay total {{total}} over the legacy budget {{LEGACY_TOTAL}}")

    sock.sendall(b"validated\n")

    fds = []
    while len(fds) < len(panes):
        _, ancdata, _, _ = sock.recvmsg(1, socket.CMSG_SPACE(64 * 4))
        batch = []
        for level, ctype, cdata in ancdata:
            if level == socket.SOL_SOCKET and ctype == socket.SCM_RIGHTS:
                for offset in range(0, len(cdata) - len(cdata) % 4, 4):
                    batch.append(struct.unpack("i", cdata[offset:offset + 4])[0])
        if not batch:
            fail("descriptor batch missing SCM_RIGHTS")
        fds.extend(batch)

    sock.sendall(b"restored\n")
    sock.sendall(b"ready\n")
    committed = read_line_capped(sock, 4096)
    if committed != b"committed\n":
        fail(f"expected the commit line right after the descriptors, got {{committed[:64]!r}}")
    with open(VERDICT + ".tmp", "w") as handle:
        json.dump({{"ok": True, "line_bytes": len(raw_line), "pane_bytes": pane_bytes}}, handle)
        handle.flush()
    # Publish a complete verdict before the exporter can finish the API call.
    import os
    os.replace(VERDICT + ".tmp", VERDICT)
    sock.sendall(b"owned\n")
except SystemExit:
    raise
except Exception as error:
    fail(str(error))
"#,
            verdict = verdict.display().to_string(),
            legacy_per_pane = LEGACY_MAX_REPLAY_BYTES_PER_PANE,
            legacy_total = LEGACY_MAX_REPLAY_BYTES_TOTAL,
            legacy_line = LEGACY_MAX_MANIFEST_LINE_BYTES,
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&importer, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let first_pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut pane_ids = vec![first_pane_id.clone()];
    for index in 1..PANES {
        let split = request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:pane:split-{index}"),
                "method": "pane.split",
                "params": {
                    "target_pane_id": pane_ids.last().unwrap(),
                    "direction": "right",
                    "focus": false
                }
            }),
        );
        assert_ok(split.clone());
        pane_ids.push(
            split["result"]["pane"]["pane_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }

    // Each pane ends up with more scrollback than the legacy per-pane budget,
    // so the export must cut at the budget instead of waving everything
    // through.
    for (index, pane_id) in pane_ids.iter().enumerate() {
        let tag = format!("{index:02}");
        assert_ok(request(
            &api_socket,
            serde_json::json!({
                "id": format!("test:pane:fill-{index}"),
                "method": "pane.send_input",
                "params": {
                    "pane_id": pane_id,
                    "text": format!(
                        "python3 {} {} {} {}",
                        fill.display(),
                        tag,
                        base.join(format!("fill-done-{tag}")).display(),
                        ROWS
                    ),
                    "keys": ["Enter"]
                }
            }),
        ));
    }
    for (index, pane_id) in pane_ids.iter().enumerate() {
        support::wait_for_file(
            &base.join(format!("fill-done-{index:02}")),
            Duration::from_secs(30),
        );
        wait_for_output(
            &api_socket,
            pane_id,
            &pane_fill_row(&format!("{index:02}"), ROWS),
        );
    }

    let importer_string = importer.display().to_string();
    let handoff = request(
        &api_socket,
        serde_json::json!({
            "id": "test:handoff-legacy",
            "method": "server.live_handoff",
            "params": {
                "import_exe": importer_string,
                "expected_version": "0.9.4"
            }
        }),
    );
    assert_ok(handoff);

    let verdict: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&verdict).expect("the legacy importer should record a verdict"),
    )
    .expect("verdict should be json");
    assert_eq!(verdict["ok"], true, "legacy importer verdict: {verdict}");
    let pane_bytes: Vec<usize> = verdict["pane_bytes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap() as usize)
        .collect();
    for bytes in &pane_bytes {
        assert!(
            *bytes >= LEGACY_MAX_REPLAY_BYTES_PER_PANE / 2,
            "a pane with more history than the legacy budget should fill the budget, not undercut it: {pane_bytes:?}"
        );
    }
    eprintln!("legacy handoff measurement: {verdict}");

    drop(spawned);
    cleanup_test_base(&base);
}
