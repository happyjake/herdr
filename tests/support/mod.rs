use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;

static PID_REGISTRY: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
static RUNTIME_DIR_REGISTRY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static INIT: Once = Once::new();
static CLEANUP_GUARD: OnceLock<CleanupGuard> = OnceLock::new();
const WATCHDOG_SCAN_INTERVAL: Duration = Duration::from_secs(1);
const RUNTIME_OWNER_MARKER: &str = ".herdr-test-owner-pid";
pub const CURRENT_PROTOCOL: u32 = 22;
pub const CURRENT_ENDPOINT_PROTOCOL_GENERATION: u32 = 1;
pub const SERVER_MESSAGE_SERVER_SHUTDOWN: u32 = 3;
pub const SERVER_MESSAGE_ENDPOINT_CONTROL: u32 = 20;
pub const SERVER_MESSAGE_PANE_SURFACE: u32 = 13;
pub const SERVER_MESSAGE_SEMANTIC_NOTIFICATION: u32 = 14;
pub const SERVER_MESSAGE_PANE_SURFACE_PATCH: u32 = 19;
const CLIENT_MESSAGE_CLIENT_SHELL_PANE_INPUT: u32 = 13;
const CLIENT_MESSAGE_CLIENT_SHELL_FOCUS: u32 = 18;
const CLIENT_MESSAGE_ENDPOINT_CONTROL: u32 = 20;

/// The HERDR_* variables this test process inherited. A test run from inside
/// a herdr pane inherits that pane's session, socket, config and pane ids: a
/// herdr the test starts would read the live server's config and bind its
/// listeners, or name the live pane in the requests it sends.
fn inherited_herdr_env() -> Vec<std::ffi::OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| key.to_str().is_some_and(|key| key.starts_with("HERDR_")))
        .collect()
}

/// Remove every inherited HERDR_* variable. Call it before setting the ones
/// the test means to pass.
pub fn isolate_herdr_test_process(command: &mut CommandBuilder) {
    for key in inherited_herdr_env() {
        command.env_remove(key);
    }
    command.env("HERDR_TEST_WORKSPACE_IDS", "unprefixed");
}

/// The herdr under test as a plain process, with every inherited HERDR_*
/// variable removed, as [`isolate_herdr_test_process`] does for a pty.
#[allow(dead_code)]
pub fn herdr_command() -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_herdr"));
    for key in inherited_herdr_env() {
        command.env_remove(key);
    }
    command.env("HERDR_TEST_WORKSPACE_IDS", "unprefixed");
    command
}

/// The config of a test server. One that runs with a PATH of its own starts plain
/// shells: a login shell on macOS puts the folders of /etc/paths.d first, so a real
/// `pi` from Homebrew would run in place of the test's stand-in.
pub fn server_config(own_path: bool) -> &'static str {
    if own_path {
        "onboarding = false\n[terminal]\nshell_mode = \"non_login\"\n"
    } else {
        "onboarding = false\n"
    }
}

/// Write [`server_config`] where the server looks for it: debug builds read
/// herdr-dev, release builds herdr.
pub fn write_server_config(config_home: &Path, own_path: bool) {
    for dir in ["herdr", "herdr-dev"] {
        fs::create_dir_all(config_home.join(dir)).unwrap();
        fs::write(
            config_home.join(dir).join("config.toml"),
            server_config(own_path),
        )
        .unwrap();
    }
}

pub fn register_spawned_herdr_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };

    ensure_cleanup_hooks();
    let mut registry = pid_registry_lock();
    registry.insert(pid);
}

/// Asks a spawned herdr process to exit. portable-pty's `kill` sends SIGHUP,
/// which the server deliberately ignores.
pub fn stop_spawned_herdr(child: &mut (dyn portable_pty::Child + Send + Sync)) {
    // Diagnostics may already have reaped an exited child. Its PID must no
    // longer be signalled, because the operating system can reuse it.
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    match child.process_id() {
        Some(pid) => unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        },
        None => {
            let _ = child.kill();
        }
    }
}

/// Consume output from a server PTY used only to launch a fixture. On
/// macOS an unread terminal can keep an exited child stuck in tty drain.
#[allow(dead_code)] // Some test binaries use their PTY output for assertions.
pub fn drain_unused_pty_output(master: &dyn portable_pty::MasterPty) {
    let mut reader = master.try_clone_reader().expect("server PTY reader");
    thread::spawn(move || {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
}

/// A bounded diagnostic snapshot taken only when a test is already failing.
pub fn spawned_pty_diagnostics(
    child: &mut (dyn portable_pty::Child + Send + Sync),
    master: &dyn portable_pty::MasterPty,
) -> String {
    let status = match child.try_wait() {
        Ok(Some(status)) => format!("exit code: {} ({status})", status.exit_code()),
        Ok(None) => "still running".into(),
        Err(error) => format!("exit status unavailable: {error}"),
    };
    let mut diagnostic = format!("spawned child: {status}\n");
    let Some(fd) = master.as_raw_fd() else {
        return format!("{diagnostic}PTY descriptor unavailable");
    };
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return format!(
            "{diagnostic}PTY flags unavailable: {}",
            std::io::Error::last_os_error()
        );
    }
    // Duplicated PTY readers share file status flags. Restore them even on
    // an error; successful tests never enter this diagnostic path.
    struct RestoreFlags(libc::c_int, libc::c_int);
    impl Drop for RestoreFlags {
        fn drop(&mut self) {
            unsafe { libc::fcntl(self.0, libc::F_SETFL, self.1) };
        }
    }
    let _restore = RestoreFlags(fd, flags);
    let mut reader = match master.try_clone_reader() {
        Ok(reader) => reader,
        Err(error) => return format!("{diagnostic}PTY reader unavailable: {error}"),
    };
    let mut output = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(50);
    const MAX_OUTPUT: usize = 32 * 1024;
    let mut buffer = [0; 4096];
    while output.len() < MAX_OUTPUT && Instant::now() < deadline {
        let remaining = buffer.len().min(MAX_OUTPUT - output.len());
        match reader.read(&mut buffer[..remaining]) {
            Ok(0) => break,
            Ok(count) => output.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    diagnostic.push_str("PTY output (up to 32768 bytes):\n");
    diagnostic.push_str(&String::from_utf8_lossy(&output));
    diagnostic
}

pub fn unregister_spawned_herdr_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };

    if let Some(registry) = PID_REGISTRY.get() {
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&pid);
    }
}

pub fn register_runtime_dir(path: &Path) {
    ensure_cleanup_hooks();

    let _ = fs::create_dir_all(path);
    let _ = fs::write(
        path.join(RUNTIME_OWNER_MARKER),
        std::process::id().to_string(),
    );

    let mut runtime_dirs = runtime_dir_registry_lock();
    runtime_dirs.insert(path.to_path_buf());
}

pub fn unregister_runtime_dir(path: &Path) {
    if let Some(registry) = RUNTIME_DIR_REGISTRY.get() {
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(path);
    }
}

#[cfg(target_os = "linux")]
pub fn herdr_server_pids_for_runtime_dir(runtime_dir: &Path) -> std::io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for pid in iter_worktree_server_pids()? {
        let Some(process_runtime_dir) = process_runtime_dir(pid)? else {
            continue;
        };
        if process_runtime_dir == runtime_dir {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    Ok(pids)
}

pub fn cleanup_test_base(base: &Path) {
    let runtime_dir = base.join("runtime");
    let runtime_dirs = HashSet::from([runtime_dir.clone()]);

    terminate_servers_for_runtime_dirs(&runtime_dirs);
    unregister_runtime_dir(&runtime_dir);
    let _ = fs::remove_dir_all(base);
}

pub fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear at {}", path.display());
}

pub fn wait_for_socket_with_diagnostics(
    path: &Path,
    timeout: Duration,
    child: &mut (dyn portable_pty::Child + Send + Sync),
    master: &dyn portable_pty::MasterPty,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    // Gather evidence before invoking the panic hook, which reaps children.
    let diagnostic = spawned_pty_diagnostics(child, master);
    panic!("socket did not appear at {}\n{diagnostic}", path.display());
}

pub fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("file did not appear at {}", path.display());
}

/// Commands for a stand-in agent to run from inside its pane, as herdr's own
/// integrations report: the server refuses a built-in integration's report
/// from a process outside the pane. The agent runs `N.cmd` files in order,
/// leaving each one's output in `N.out` and its exit status in `N.status`.
#[allow(dead_code)]
pub struct PaneCommandInbox {
    dir: PathBuf,
    socket: PathBuf,
    next: std::cell::Cell<usize>,
}

#[allow(dead_code)]
impl PaneCommandInbox {
    /// An inbox at `dir` whose `herdr` commands target `socket`.
    pub fn new(dir: &Path, socket: &Path) -> Self {
        fs::create_dir_all(dir).unwrap();
        Self {
            dir: dir.to_path_buf(),
            socket: socket.to_path_buf(),
            next: std::cell::Cell::new(0),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs `herdr <args>` from inside the pane; returns the exit status and
    /// combined output.
    pub fn run(&self, args: &[&str]) -> (i32, String) {
        self.submit(args, "")
    }

    /// Starts `herdr <args>` from inside the pane without waiting for it to
    /// finish; the pane goes on serving later commands meanwhile.
    pub fn start(&self, args: &[&str]) {
        let (code, output) = self.submit(args, " &");
        assert_eq!(
            code, 0,
            "herdr {args:?} did not start in the pane: {output}"
        );
    }

    fn submit(&self, args: &[&str], suffix: &str) -> (i32, String) {
        let n = self.next.get();
        self.next.set(n + 1);
        let mut line = format!(
            "HERDR_SOCKET_PATH={} exec {}",
            shell_quote(&self.socket.display().to_string()),
            shell_quote(env!("CARGO_BIN_EXE_herdr"))
        );
        for arg in args {
            line.push(' ');
            line.push_str(&shell_quote(arg));
        }
        line.push_str(suffix);
        line.push('\n');
        let pending = self.dir.join(format!("{n}.pending"));
        fs::write(&pending, line).unwrap();
        fs::rename(&pending, self.dir.join(format!("{n}.cmd"))).unwrap();
        let status = self.dir.join(format!("{n}.status"));
        wait_for_file(&status, Duration::from_secs(10));
        let code = fs::read_to_string(&status).unwrap().trim().parse().unwrap();
        let output = fs::read_to_string(self.dir.join(format!("{n}.out"))).unwrap_or_default();
        (code, output)
    }

    /// Runs `herdr <args>` from inside the pane and asserts it succeeded.
    pub fn ok(&self, args: &[&str]) -> String {
        let (code, output) = self.run(args);
        assert_eq!(code, 0, "herdr {args:?} failed in the pane: {output}");
        output
    }
}

/// The screen an idle `agent` draws around its empty composer, in the place
/// Auto-close's composer reader looks for it: Claude's `❯` between two rules,
/// pi's blank line between two rules, codex's `›` line ended by a blank one.
/// A Debrief reads the composer before typing, and a stand-in that draws none
/// waits as composer-unreadable and is never debriefed.
#[allow(dead_code)]
pub fn empty_composer(agent: &str) -> String {
    let rule = "─".repeat(40);
    match agent {
        "codex" => "› \n".to_owned(),
        "claude" => format!("{rule}\n❯ \n{rule}"),
        _ => format!("{rule}\n \n{rule}"),
    }
}

/// A stand-in agent that serves a [`PaneCommandInbox`]: started in a pane
/// under the agent's name, so the pane detects that agent.
#[allow(dead_code)]
pub struct InPaneReporter {
    script: PathBuf,
    started: PathBuf,
    stop: PathBuf,
    inbox: PaneCommandInbox,
}

#[allow(dead_code)]
impl InPaneReporter {
    /// Writes the stand-in for `agent` under `dir`, reporting to `socket`.
    pub fn write(dir: &Path, agent: &str, socket: &Path) -> Self {
        Self::write_showing(dir, agent, socket, "")
    }

    /// Like [`Self::write`], showing `agent`'s [`empty_composer`]: a stand-in
    /// that a Debrief can type into.
    pub fn write_with_composer(dir: &Path, agent: &str, socket: &Path) -> Self {
        Self::write_showing(dir, agent, socket, &empty_composer(agent))
    }

    /// Like [`Self::write`], with `screen` printed when the stand-in starts
    /// (what a screen detector would read).
    pub fn write_showing(dir: &Path, agent: &str, socket: &Path, screen: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let inbox = PaneCommandInbox::new(&dir.join(format!("{agent}-inbox")), socket);
        let started = dir.join(format!("{agent}-started"));
        let stop = dir.join(format!("{agent}-stop"));
        let script = dir.join(agent);
        let body = r#"#!/bin/sh
export HERDR_AGENT=@AGENT@
if [ "$HERDR_AGENT" = pi ] && [ "$#" -eq 1 ] && [ "$1" = --list-models ]; then
  exit 0
fi
inbox=@INBOX@
[ -n @SCREEN@ ] && printf '%s\n' @SCREEN@
echo started > @STARTED@
n=0
while [ ! -f @STOP@ ]; do
  if [ -f "$inbox/$n.cmd" ]; then
    /bin/sh "$inbox/$n.cmd" > "$inbox/$n.out" 2>&1
    echo $? > "$inbox/$n.tmp" && mv "$inbox/$n.tmp" "$inbox/$n.status"
    n=$((n + 1))
  else
    /bin/sleep 0.05
  fi
done
"#
        .replace("@AGENT@", agent)
        .replace("@INBOX@", &shell_quote(&inbox.dir().display().to_string()))
        .replace("@STARTED@", &shell_quote(&started.display().to_string()))
        .replace("@STOP@", &shell_quote(&stop.display().to_string()))
        .replace("@SCREEN@", &shell_quote(screen));
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            script,
            started,
            stop,
            inbox,
        }
    }

    /// Ends the stand-in, as the agent exiting.
    pub fn stop(&self) {
        fs::write(&self.stop, "stop").unwrap();
    }

    /// The command line that starts the stand-in in a pane.
    pub fn command(&self) -> String {
        self.script.display().to_string()
    }

    pub fn wait_until_started(&self, timeout: Duration) {
        wait_for_file(&self.started, timeout);
    }

    pub fn run(&self, args: &[&str]) -> (i32, String) {
        self.inbox.run(args)
    }

    pub fn ok(&self, args: &[&str]) -> String {
        self.inbox.ok(args)
    }

    pub fn start(&self, args: &[&str]) {
        self.inbox.start(args)
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn encode_varint_u32(v: u32) -> Vec<u8> {
    if v < 251 {
        vec![v as u8]
    } else if v < 65536 {
        let mut buf = vec![251u8];
        buf.extend_from_slice(&(v as u16).to_le_bytes());
        buf
    } else {
        let mut buf = vec![252u8];
        buf.extend_from_slice(&v.to_le_bytes());
        buf
    }
}

fn encode_varint_u16(v: u16) -> Vec<u8> {
    if v < 251 {
        vec![v as u8]
    } else {
        let mut buf = vec![251u8];
        buf.extend_from_slice(&v.to_le_bytes());
        buf
    }
}

fn frame_message(payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut framed = len.to_le_bytes().to_vec();
    framed.extend_from_slice(payload);
    framed
}

fn decode_varint_u32(payload: &[u8], offset: usize) -> Result<(u32, usize), String> {
    if offset >= payload.len() {
        return Err("payload too short for varint".into());
    }
    let first_byte = payload[offset];
    match first_byte {
        0..=250 => Ok((first_byte as u32, 1)),
        251 => {
            if offset + 3 > payload.len() {
                return Err("payload too short for u16 varint".into());
            }
            let v = u16::from_le_bytes(
                payload[offset + 1..offset + 3]
                    .try_into()
                    .map_err(|e: std::array::TryFromSliceError| e.to_string())?,
            );
            Ok((v as u32, 3))
        }
        252 => {
            if offset + 5 > payload.len() {
                return Err("payload too short for u32 varint".into());
            }
            let v = u32::from_le_bytes(
                payload[offset + 1..offset + 5]
                    .try_into()
                    .map_err(|e: std::array::TryFromSliceError| e.to_string())?,
            );
            Ok((v, 5))
        }
        _ => Err(format!("unsupported varint tag: {first_byte}")),
    }
}

fn encode_varint_enum(variant_idx: u32, fields: &[&[u8]]) -> Vec<u8> {
    let mut buf = encode_varint_u32(variant_idx);
    for field in fields {
        buf.extend_from_slice(field);
    }
    buf
}

fn encode_string(value: &str) -> Vec<u8> {
    let mut encoded = encode_varint_u32(value.len() as u32);
    encoded.extend_from_slice(value.as_bytes());
    encoded
}

fn decode_string(payload: &[u8], offset: &mut usize) -> Result<String, String> {
    let (len, consumed) = decode_varint_u32(payload, *offset)?;
    *offset += consumed;
    let len = len as usize;
    if *offset + len > payload.len() {
        return Err("payload too short for string content".into());
    }
    let value = String::from_utf8(payload[*offset..*offset + len].to_vec())
        .map_err(|err| err.to_string())?;
    *offset += len;
    Ok(value)
}

fn decode_welcome(payload: &[u8]) -> Result<(u32, Option<String>), String> {
    let mut offset = 0;
    let (variant, consumed) = decode_varint_u32(payload, offset)?;
    offset += consumed;
    if variant != 0 {
        return Err(format!(
            "expected Welcome (variant 0), got variant {variant}"
        ));
    }

    let (version, consumed) = decode_varint_u32(payload, offset)?;
    offset += consumed;

    let (_encoding, consumed) = decode_varint_u32(payload, offset)?;
    offset += consumed;

    if offset >= payload.len() {
        return Err("payload too short for Option tag".into());
    }
    let option_tag = payload[offset];
    offset += 1;

    let error = if option_tag == 1 {
        let (str_len, consumed) = decode_varint_u32(payload, offset)?;
        offset += consumed;
        let str_len = str_len as usize;
        if offset + str_len > payload.len() {
            return Err("payload too short for string content".into());
        }
        Some(
            String::from_utf8(payload[offset..offset + str_len].to_vec())
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    Ok((version, error))
}

fn read_handshake_response(
    stream: &mut UnixStream,
    hello_payload: &[u8],
) -> Result<Vec<u8>, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(&frame_message(hello_payload))
        .map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).map_err(|e| e.to_string())?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 2 * 1024 * 1024 {
        return Err(format!("oversized response: {len}"));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).map_err(|e| e.to_string())?;
    Ok(payload)
}

pub fn client_handshake(
    stream: &mut UnixStream,
    version: u32,
    cols: u16,
    rows: u16,
) -> Result<(u32, Option<String>), String> {
    let hello_payload = encode_varint_enum(
        0,
        &[
            &encode_varint_u32(version),
            &encode_varint_u16(cols),
            &encode_varint_u16(rows),
            &encode_varint_u32(8),  // cell_width_px
            &encode_varint_u32(16), // cell_height_px
            &[0],                   // pixel_mouse = false
        ],
    );
    let response = read_handshake_response(stream, &hello_payload)?;
    decode_welcome(&response)
}

pub fn client_shell_handshake(
    stream: &mut UnixStream,
    endpoint_generation: u32,
    surface_cols: u16,
    surface_rows: u16,
) -> Result<(u32, Option<String>), String> {
    let data = serde_json::json!({
        "generation": endpoint_generation,
        "cell_width_px": 8,
        "cell_height_px": 16,
        "surface_size": {"cols": surface_cols, "rows": surface_rows},
        "pixel_mouse": false,
        "direct_graphics": false,
        "endpoint_keybindings": false,
        "mouse_capture": false,
        "snapshot_codecs": ["shell.snapshot.v1"],
        "surface_codecs": ["shell.surface.v1"],
        "input_codecs": ["shell.input.semantic.v1"],
        "blob_codecs": ["shell.blob.v1"]
    })
    .to_string();
    let hello_payload = encode_varint_enum(
        CLIENT_MESSAGE_ENDPOINT_CONTROL,
        &[&encode_string("endpoint.hello.v1"), &encode_string(&data)],
    );
    let response = read_handshake_response(stream, &hello_payload)?;
    let mut offset = 0;
    let (variant, consumed) = decode_varint_u32(&response, offset)?;
    offset += consumed;
    if variant != SERVER_MESSAGE_ENDPOINT_CONTROL {
        return Err(format!(
            "expected EndpointControl (variant {SERVER_MESSAGE_ENDPOINT_CONTROL}), got variant {variant}"
        ));
    }
    let kind = decode_string(&response, &mut offset)?;
    if kind != "endpoint.welcome.v1" {
        return Err(format!("expected endpoint.welcome.v1, got {kind}"));
    }
    let data = decode_string(&response, &mut offset)?;
    let value: serde_json::Value = serde_json::from_str(&data).map_err(|err| err.to_string())?;
    let generation = value["generation"]
        .as_u64()
        .ok_or_else(|| "endpoint welcome omitted generation".to_owned())?
        as u32;
    let error = value["error"]
        .as_object()
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok((generation, error))
}

pub fn read_server_message(stream: &mut UnixStream) -> Result<(u32, Vec<u8>), String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read length prefix: {e}"))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 2 * 1024 * 1024 {
        return Err(format!("oversized frame: {len} bytes"));
    }
    if len == 0 {
        return Err("zero-length frame".into());
    }

    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("read payload: {e}"))?;

    let (variant, consumed) = decode_varint_u32(&payload, 0)?;
    Ok((variant, payload[consumed..].to_vec()))
}

pub fn send_client_shell_shift_enter(stream: &mut UnixStream, pane_id: &str) -> Result<(), String> {
    let mut payload = encode_varint_u32(CLIENT_MESSAGE_CLIENT_SHELL_PANE_INPUT);
    payload.extend_from_slice(&encode_varint_u32(pane_id.len() as u32));
    payload.extend_from_slice(pane_id.as_bytes());
    payload.extend_from_slice(&encode_varint_u32(1)); // one pane input event
    payload.extend_from_slice(&encode_varint_u32(0)); // Key
    payload.extend_from_slice(&encode_varint_u32(1)); // Enter
    payload.push(1); // Shift
    payload.extend_from_slice(&encode_varint_u32(0)); // Press
    payload.extend_from_slice(&encode_varint_u16(1));
    payload.push(0); // no shifted codepoint
    payload.push(0); // no generated text
    payload.push(0); // does not track release
    payload.push(0); // no physical key id
    payload.push(0); // no Windows key record

    stream
        .write_all(&frame_message(&payload))
        .map_err(|e| format!("write client shell key: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush client shell key: {e}"))
}

pub fn send_client_shell_focus(stream: &mut UnixStream, focused: bool) -> Result<(), String> {
    let mut payload = encode_varint_u32(CLIENT_MESSAGE_CLIENT_SHELL_FOCUS);
    payload.push(u8::from(focused));
    stream
        .write_all(&frame_message(&payload))
        .map_err(|e| format!("write client shell focus: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush client shell focus: {e}"))
}

pub fn send_detach(stream: &mut UnixStream) -> Result<(), String> {
    let detach_payload = encode_varint_u32(4);
    let framed = frame_message(&detach_payload);
    stream
        .write_all(&framed)
        .map_err(|e| format!("write detach: {e}"))?;
    stream.flush().map_err(|e| format!("flush detach: {e}"))?;
    Ok(())
}

pub fn drain_messages(stream: &mut UnixStream) {
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    while read_server_message(stream).is_ok() {}
    stream.set_read_timeout(None).unwrap();
}

pub fn wait_until<F>(timeout: Duration, interval: Duration, mut predicate: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(interval);
    }
    predicate()
}

pub fn wait_for_message_variant(
    stream: &mut UnixStream,
    timeout: Duration,
    variant: u32,
) -> Result<bool, String> {
    wait_for_message_variants(stream, timeout, &[variant])
}

pub fn wait_for_message_variants(
    stream: &mut UnixStream,
    timeout: Duration,
    variants: &[u32],
) -> Result<bool, String> {
    let read_timeout = Some(Duration::from_millis(200));
    // Darwin can reject resetting the timeout after peer closure with queued data.
    if stream.read_timeout().map_err(|e| e.to_string())? != read_timeout {
        stream
            .set_read_timeout(read_timeout)
            .map_err(|e| e.to_string())?;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match read_server_message(stream) {
            Ok((got, _)) if variants.contains(&got) => return Ok(true),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    Ok(false)
}

pub fn wait_for_client_shell_bootstrap(
    stream: &mut UnixStream,
    timeout: Duration,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let mut saw_snapshot = false;
    while Instant::now() < deadline {
        match read_server_message(stream) {
            Ok((SERVER_MESSAGE_ENDPOINT_CONTROL, payload)) => {
                let mut offset = 0;
                if decode_string(&payload, &mut offset).as_deref() == Ok("shell.snapshot.v1") {
                    saw_snapshot = true;
                }
            }
            Ok((SERVER_MESSAGE_PANE_SURFACE, _)) if saw_snapshot => return Ok(()),
            Ok((SERVER_MESSAGE_PANE_SURFACE, _)) => {
                return Err("client shell pane surface arrived before its snapshot".into());
            }
            Ok(_) | Err(_) => {}
        }
    }
    Err(format!(
        "timed out waiting for client shell {}",
        if saw_snapshot {
            "pane surface"
        } else {
            "snapshot"
        }
    ))
}

pub fn wait_for_disconnect(stream: &mut UnixStream, timeout: Duration) -> Result<bool, String> {
    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let mut idle_since = None;
    let result = loop {
        match read_server_message(stream) {
            Ok(_) => idle_since = None,
            Err(err)
                if err.to_ascii_lowercase().contains("would block")
                    || err.contains("Resource temporarily unavailable") =>
            {
                let idle_started = *idle_since.get_or_insert_with(Instant::now);
                if idle_started.elapsed() >= Duration::from_millis(200) {
                    break Ok(true);
                }
            }
            Err(_) => break Ok(true),
        }
        if Instant::now() >= deadline {
            break Ok(false);
        }
        thread::sleep(Duration::from_millis(25));
    };
    let _ = stream.set_nonblocking(false);
    result
}

pub fn cleanup_registered_herdr_pids() {
    let pids: Vec<u32> = {
        let mut registry = pid_registry_lock();
        registry.drain().collect()
    };

    for pid in pids {
        terminate_pid(pid);
    }

    let runtime_dirs: HashSet<PathBuf> = {
        let mut runtime_dirs = runtime_dir_registry_lock();
        runtime_dirs.drain().collect()
    };

    terminate_servers_for_runtime_dirs(&runtime_dirs);
    let _ = cleanup_servers_with_missing_runtime_dir();
}

fn ensure_cleanup_hooks() {
    INIT.call_once(|| {
        let _ = cleanup_servers_with_missing_runtime_dir();
        start_global_watchdog();

        let _ = CLEANUP_GUARD.set(CleanupGuard);

        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            cleanup_registered_herdr_pids();
            previous_hook(panic_info);
        }));

        let _ = ctrlc::set_handler(|| {
            cleanup_registered_herdr_pids();
            std::process::exit(130);
        });

        unsafe {
            libc::atexit(run_atexit_cleanup);
        }
    });
}

fn pid_registry_lock() -> std::sync::MutexGuard<'static, HashSet<u32>> {
    PID_REGISTRY
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn runtime_dir_registry_lock() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    RUNTIME_DIR_REGISTRY
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn registered_runtime_dirs_snapshot() -> HashSet<PathBuf> {
    if let Some(runtime_dirs) = RUNTIME_DIR_REGISTRY.get() {
        runtime_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    } else {
        HashSet::new()
    }
}

fn should_terminate_runtime_dir(
    runtime_dir: &Path,
    registered_runtime_dirs: &HashSet<PathBuf>,
) -> bool {
    if !registered_runtime_dirs.contains(runtime_dir) {
        return false;
    }

    if !runtime_dir.exists() {
        return true;
    }

    !runtime_dir_owner_alive(runtime_dir)
}

fn start_global_watchdog() {
    thread::spawn(|| loop {
        thread::sleep(WATCHDOG_SCAN_INTERVAL);

        if let Err(err) = cleanup_servers_with_missing_runtime_dir() {
            eprintln!("herdr test cleanup watchdog error: {err}");
        }
    });
}

fn cleanup_servers_with_missing_runtime_dir() -> std::io::Result<()> {
    let registered_runtime_dirs = registered_runtime_dirs_snapshot();
    if registered_runtime_dirs.is_empty() {
        return Ok(());
    }

    for pid in iter_worktree_server_pids()? {
        let Some(runtime_dir) = process_runtime_dir(pid)? else {
            continue;
        };

        if should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs) {
            terminate_pid(pid);
        }
    }

    Ok(())
}

fn terminate_servers_for_runtime_dirs(runtime_dirs: &HashSet<PathBuf>) {
    if runtime_dirs.is_empty() {
        return;
    }

    let Ok(pids) = iter_worktree_server_pids() else {
        return;
    };

    for pid in pids {
        let Ok(runtime_dir) = process_runtime_dir(pid) else {
            continue;
        };

        let Some(runtime_dir) = runtime_dir else {
            continue;
        };

        if runtime_dirs.contains(&runtime_dir) {
            terminate_pid(pid);
        }
    }
}

fn iter_worktree_server_pids() -> std::io::Result<Vec<u32>> {
    let own_pid = std::process::id();
    Ok(all_pids()?
        .into_iter()
        .filter(|pid| *pid != own_pid && is_test_herdr_server_process(*pid))
        .collect())
}

fn is_test_herdr_server_process(pid: u32) -> bool {
    let Some(exe_path) = process_executable(pid) else {
        return false;
    };

    if !is_test_herdr_binary(&exe_path) {
        return false;
    }

    let Ok(cmdline) = read_cmdline(pid) else {
        return false;
    };

    cmdline.iter().any(|arg| arg == "server")
}

#[cfg(target_os = "linux")]
fn all_pids() -> std::io::Result<Vec<u32>> {
    let proc_entries = match fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut pids = Vec::new();
    for entry in proc_entries {
        let entry = entry?;
        if let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "linux")]
fn read_cmdline(pid: u32) -> std::io::Result<Vec<String>> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline"))?;
    Ok(cmdline
        .split(|byte| *byte == 0)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| String::from_utf8_lossy(chunk).to_string())
        .collect())
}

/// The environment a process started with, as NUL-terminated entries.
#[cfg(target_os = "linux")]
fn read_environ(pid: u32) -> std::io::Result<Vec<u8>> {
    fs::read(format!("/proc/{pid}/environ"))
}

// macOS has no /proc. Without these, every sweep here found nothing, and a
// server that a client started in the background (through launchd, so not a
// child of the test) outlived its test for good.
#[cfg(target_os = "macos")]
fn all_pids() -> std::io::Result<Vec<u32>> {
    let mut capacity = 4096;
    loop {
        let mut pids = vec![0 as libc::pid_t; capacity];
        // SAFETY: the buffer holds `capacity` pids and its size is passed in bytes.
        let count = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if count < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let count = count as usize;
        if count < capacity {
            pids.truncate(count);
            return Ok(pids
                .into_iter()
                .filter(|pid| *pid > 0)
                .map(|pid| pid as u32)
                .collect());
        }
        capacity *= 2;
    }
}

#[cfg(target_os = "macos")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is PROC_PIDPATHINFO_MAXSIZE bytes, as proc_pidpath requires.
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer)))
}

#[cfg(target_os = "macos")]
fn read_cmdline(pid: u32) -> std::io::Result<Vec<String>> {
    process_arguments(pid).map(|(args, _)| args)
}

/// The environment a process started with, as NUL-terminated entries.
#[cfg(target_os = "macos")]
fn read_environ(pid: u32) -> std::io::Result<Vec<u8>> {
    process_arguments(pid).map(|(_, environ)| environ)
}

/// `sysctl(KERN_PROCARGS2)` holds argc, the executable path, NUL padding,
/// argc arguments, then the environment the process started with, ended by
/// an empty string.
#[cfg(target_os = "macos")]
fn process_arguments(pid: u32) -> std::io::Result<(Vec<String>, Vec<u8>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    // SAFETY: a null buffer asks sysctl for the size it needs.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: the buffer is `size` bytes, and sysctl writes back how many it used.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    buffer.truncate(size);

    let malformed = || std::io::Error::new(std::io::ErrorKind::InvalidData, "short KERN_PROCARGS2");
    let argc = buffer.get(..4).ok_or_else(malformed)?;
    let argc = i32::from_ne_bytes([argc[0], argc[1], argc[2], argc[3]]).max(0) as usize;
    let mut strings = buffer[4..].split(|byte| *byte == 0);
    strings.next().ok_or_else(malformed)?;
    let mut strings = strings.skip_while(|string| string.is_empty());
    let args = strings
        .by_ref()
        .take(argc)
        .map(|arg| String::from_utf8_lossy(arg).to_string())
        .collect();
    let mut environ = Vec::new();
    for entry in strings.take_while(|entry| !entry.is_empty()) {
        environ.extend_from_slice(entry);
        environ.push(0);
    }
    Ok((args, environ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn all_pids() -> std::io::Result<Vec<u32>> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_executable(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_cmdline(_pid: u32) -> std::io::Result<Vec<String>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_environ(_pid: u32) -> std::io::Result<Vec<u8>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn process_runtime_dir(pid: u32) -> std::io::Result<Option<PathBuf>> {
    let environ = read_environ(pid)?;

    let mut socket_path: Option<PathBuf> = None;

    for entry in environ.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }

        let kv = String::from_utf8_lossy(entry);
        if let Some(value) = kv.strip_prefix("XDG_RUNTIME_DIR=") {
            return Ok(Some(PathBuf::from(value)));
        }

        if let Some(value) = kv.strip_prefix("HERDR_SOCKET_PATH=") {
            socket_path = Some(PathBuf::from(value));
        }
    }

    Ok(socket_path.and_then(|path| path.parent().map(Path::to_path_buf)))
}

fn runtime_dir_owner_alive(runtime_dir: &Path) -> bool {
    let marker = runtime_dir.join(RUNTIME_OWNER_MARKER);
    let Ok(contents) = fs::read_to_string(marker) else {
        return false;
    };

    let Ok(owner_pid) = contents.trim().parse::<libc::pid_t>() else {
        return false;
    };

    process_exists(owner_pid)
}

fn is_test_herdr_binary(path: &Path) -> bool {
    // /proc resolves executable symlinks. Match only this Cargo build, including
    // custom target directories; binary identity alone never grants ownership.
    static TEST_BINARY: OnceLock<Option<PathBuf>> = OnceLock::new();
    TEST_BINARY
        .get_or_init(|| fs::canonicalize(env!("CARGO_BIN_EXE_herdr")).ok())
        .as_deref()
        .is_some_and(|binary| path == binary)
}

extern "C" fn run_atexit_cleanup() {
    cleanup_registered_herdr_pids();
}

struct CleanupGuard;

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        cleanup_registered_herdr_pids();
    }
}

fn terminate_pid(pid: u32) {
    let pid_t = pid as libc::pid_t;

    if process_exists(pid_t) {
        unsafe {
            libc::kill(pid_t, libc::SIGTERM);
        }
    }

    if wait_for_pid_exit(pid_t, Duration::from_millis(400)) {
        return;
    }

    if process_exists(pid_t) {
        unsafe {
            libc::kill(pid_t, libc::SIGKILL);
        }
    }

    let _ = wait_for_pid_exit(pid_t, Duration::from_secs(2));
}

fn wait_for_pid_exit(pid: libc::pid_t, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }

        let mut status = 0;
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == pid {
            return true;
        }

        if result == -1 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ECHILD) => {
                    // Not our child (or already reaped elsewhere). Poll /proc existence
                    // until the process is truly gone.
                    if !process_exists(pid) {
                        return true;
                    }
                }
                Some(libc::ESRCH) => return true,
                _ => {
                    if !process_exists(pid) {
                        return true;
                    }
                }
            }
        }

        thread::sleep(Duration::from_millis(20));
    }

    !process_exists(pid)
}

fn process_exists(pid: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_missing_runtime_dir(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "herdr-watchdog-scoping-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn watchdog_scoping_does_not_terminate_missing_unregistered_runtime_dir() {
        let runtime_dir = unique_missing_runtime_dir("unregistered");
        let registered_runtime_dirs = HashSet::new();

        assert!(
            !should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs),
            "missing runtime dirs must not be killable until they are proven session-owned"
        );
    }

    #[test]
    fn watchdog_scoping_terminates_missing_registered_runtime_dir() {
        let runtime_dir = unique_missing_runtime_dir("registered");
        let mut registered_runtime_dirs = HashSet::new();
        registered_runtime_dirs.insert(runtime_dir.clone());

        assert!(
            should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs),
            "missing runtime dirs that are session-owned should be considered killable"
        );
    }

    #[test]
    fn watchdog_scoping_preserves_registered_live_owner() {
        let runtime_dir = unique_missing_runtime_dir("live-owner");
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(
            runtime_dir.join(RUNTIME_OWNER_MARKER),
            std::process::id().to_string(),
        )
        .unwrap();
        let registered_runtime_dirs = HashSet::from([runtime_dir.clone()]);
        let should_terminate = should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs);
        fs::remove_dir_all(runtime_dir).unwrap();
        assert!(!should_terminate, "a live test owner must remain protected");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_readers_see_this_process_as_it_started() {
        let pid = std::process::id();
        assert_eq!(
            read_cmdline(pid).unwrap(),
            std::env::args().collect::<Vec<_>>()
        );
        let path = format!("PATH={}", std::env::var("PATH").unwrap());
        assert!(
            read_environ(pid)
                .unwrap()
                .split(|byte| *byte == 0)
                .any(|entry| entry == path.as_bytes()),
            "the starting environment holds this process's PATH"
        );
        assert_eq!(
            process_executable(pid).map(|path| fs::canonicalize(path).unwrap()),
            Some(fs::canonicalize(std::env::current_exe().unwrap()).unwrap())
        );
        assert!(all_pids().unwrap().contains(&pid));
    }

    #[test]
    fn test_binary_matcher_accepts_cargo_test_binary() {
        let binary = std::fs::canonicalize(env!("CARGO_BIN_EXE_herdr"))
            .expect("Cargo-built binary must exist");
        assert!(
            is_test_herdr_binary(&binary),
            "Cargo-built binary should be considered test-owned regardless of target directory"
        );
    }

    #[test]
    fn test_binary_matcher_rejects_other_binaries() {
        let nested_build = Path::new(env!("CARGO_MANIFEST_DIR")).join("other/target/debug/herdr");
        let sibling_build = Path::new(env!("CARGO_BIN_EXE_herdr"))
            .parent()
            .unwrap()
            .join("other-build/herdr");
        for binary in [
            Path::new("/home/can/.local/bin/herdr"),
            Path::new("/tmp/other-checkout/target/debug/herdr"),
            nested_build.as_path(),
            sibling_build.as_path(),
        ] {
            assert!(
                !is_test_herdr_binary(binary),
                "other binaries must not be considered test-owned: {}",
                binary.display()
            );
        }
    }
}
