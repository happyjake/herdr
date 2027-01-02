use serde_json::{json, Value};
use std::io::BufRead;
use std::os::fd::AsRawFd;

use drain_result::{PeerDrain, PeerEnd};

use super::*;

#[path = "named_files/changes.rs"]
mod changes;
#[path = "named_files/files.rs"]
mod files;
#[path = "named_files/links.rs"]
mod links;
#[path = "named_files/open.rs"]
mod open;
#[path = "named_files/prompt_pictures.rs"]
mod prompt_pictures;

const PEER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn set_receive_buffer(socket: &impl AsRawFd, bytes: libc::c_int) {
    // SAFETY: The socket is open and the option points to an initialized integer.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const bytes).cast(),
            std::mem::size_of_val(&bytes) as libc::socklen_t,
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}

mod drain_result {
    use std::io;

    pub(super) enum PeerEnd {
        Eof,
        Reset,
        TimedOut,
    }

    #[must_use = "check how the peer ended the stream"]
    pub(super) struct PeerDrain {
        bytes: u64,
        end: PeerEnd,
    }

    impl PeerDrain {
        pub(super) fn new(bytes: u64, end: PeerEnd) -> Self {
            Self { bytes, end }
        }

        pub(super) fn closed(self, message: &str) -> u64 {
            assert!(
                !matches!(self.end, PeerEnd::TimedOut),
                "{message}: socket stayed open"
            );
            self.bytes
        }

        pub(super) fn closed_after_probe(
            self,
            message: &str,
            probe_and_drain: impl FnOnce() -> io::Result<Self>,
        ) -> u64 {
            if !matches!(self.end, PeerEnd::TimedOut) {
                return self.closed(message);
            }
            match probe_and_drain() {
                Ok(after_probe) => self.bytes + after_probe.closed(message),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    self.bytes
                }
                Err(error) => panic!("{message}: close probe failed: {error}"),
            }
        }

        pub(super) fn ended(self, message: &str) -> u64 {
            assert!(
                !matches!(self.end, PeerEnd::Reset),
                "{message}: connection reset"
            );
            self.closed(message)
        }
    }
}

// Charge queued reads, socket waits and EINTR to one deadline.
struct PeerReader<'a> {
    peer: &'a mut std::io::BufReader<TcpStream>,
    deadline: Instant,
}

impl<'a> PeerReader<'a> {
    fn new(peer: &'a mut std::io::BufReader<TcpStream>, deadline: Instant) -> Self {
        Self { peer, deadline }
    }

    fn set_read_timeout(&self) -> io::Result<()> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.peer.get_ref().set_read_timeout(Some(remaining))
    }

    fn drain(mut self, mut output: impl Write) -> PeerDrain {
        let mut buffer = [0; 8192];
        let mut bytes = 0;
        let end = loop {
            match self.read(&mut buffer) {
                Ok(0) => break PeerEnd::Eof,
                Ok(count) => {
                    output
                        .write_all(&buffer[..count])
                        .expect("copying peer bytes");
                    bytes += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {
                    break PeerEnd::Reset
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => break PeerEnd::TimedOut,
                Err(error) => panic!("reading from peer: {error}"),
            }
        };
        PeerDrain::new(bytes, end)
    }
}

impl Read for PeerReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            self.set_read_timeout()?;
            match self.peer.read(buffer) {
                Err(error) if retryable_socket_read(&error) => continue,
                result => return result,
            }
        }
    }
}

impl BufRead for PeerReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        loop {
            self.set_read_timeout()?;
            match self.peer.fill_buf() {
                Ok(_) => return Ok(self.peer.buffer()),
                Err(error) if retryable_socket_read(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn consume(&mut self, count: usize) {
        self.peer.consume(count);
    }
}

// Keep every named-file fixture on the same server build while the shared
// Cargo target directory is in use.
fn named_file_server_executable() -> PathBuf {
    std::env::var_os("HERDR_TEST_NAMED_FILES_EXECUTABLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_herdr")))
}

struct NamedFileServer {
    server: Option<WsTestServer>,
    home: PathBuf,
}

impl NamedFileServer {
    fn start() -> Self {
        Self::start_with(unique_test_dir(), "", &[])
    }

    fn start_with(base: PathBuf, config_tail: &str, extra_env: &[(&str, &str)]) -> Self {
        Self::start_with_listener(base, config_tail, extra_env, true)
    }

    fn start_with_listener(
        base: PathBuf,
        config_tail: &str,
        extra_env: &[(&str, &str)],
        listen: bool,
    ) -> Self {
        Self::start_program(
            &named_file_server_executable(),
            base,
            config_tail,
            extra_env,
            listen,
        )
    }

    fn start_program(
        program: &Path,
        base: PathBuf,
        config_tail: &str,
        extra_env: &[(&str, &str)],
        listen: bool,
    ) -> Self {
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        let socket_path = runtime_dir.join("herdr.sock");
        let port = pick_free_port();
        let ws_addr = SocketAddr::from(([127, 0, 0, 1], port));
        // Siblings of the fixture's home simulate independent mounts.
        let mounts = base.canonicalize().unwrap();
        let mut env = vec![
            ("HOME", home.to_str().unwrap()),
            ("PATH", "/usr/bin:/bin"),
            ("HERDR_TEST_FILE_MOUNTS", mounts.to_str().unwrap()),
        ];
        env.extend_from_slice(extra_env);
        let child = spawn_herdr_with_launch(
            program,
            &config_home,
            &runtime_dir,
            Some(&socket_path),
            None,
            &format!(
                "{}\n{config_tail}",
                if listen {
                    websocket_section(port)
                } else {
                    String::new()
                }
            ),
            &env,
        );
        wait_for_socket(&socket_path, PATIENCE);
        if listen {
            wait_for_ws_listener(ws_addr, PATIENCE);
        }
        Self {
            server: Some(WsTestServer {
                base,
                config_home,
                socket_path,
                ws_addr,
                child,
            }),
            home,
        }
    }

    /// Stops the server and starts it again on the same home, configuration
    /// and saved state.
    fn restart(mut self) -> Self {
        let server = self.server.take().unwrap();
        unix_request(&server.socket_path, &request("server.stop", json!({})));
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.socket_path.exists() {
            assert!(Instant::now() < deadline, "the server did not stop");
            thread::sleep(Duration::from_millis(25));
        }
        drop(server.child);
        Self::start_with(server.base, "", &[])
    }

    fn request(&self, method: &str, params: Value) -> Value {
        unix_request(
            &self.server.as_ref().unwrap().socket_path,
            &request(method, params),
        )
    }

    fn pane(&self) -> String {
        self.pane_at(&self.home)
    }

    fn pane_at(&self, cwd: &Path) -> String {
        self.request("workspace.create", json!({"cwd": cwd, "focus": true}))["result"]["root_pane"]
            ["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn print(&self, pane: &str, bytes: &str) {
        fs::write(self.home.join("rows.pty"), bytes).unwrap();
        let sent = self.request(
            "pane.send_text",
            json!({
                "pane_id": pane, "text": "stty -echo; cat \"$HOME/rows.pty\"; read ignored"
            }),
        );
        assert_eq!(sent["result"]["type"], "ok", "{sent}");
        let entered = self.request("pane.send_keys", json!({"pane_id":pane,"keys":["Enter"]}));
        assert_eq!(entered["result"]["type"], "ok", "{entered}");
        let waited = self.request(
            "pane.wait_for_output",
            json!({
                "pane_id": pane, "source":"recent", "lines": 24,
                "match":{"type":"substring","value":"rows ready"},"timeout_ms":4000
            }),
        );
        assert_eq!(waited["result"]["type"], "output_matched", "{waited}");
    }

    fn reload(&self, named_files: &str) {
        let result = self.reload_section(named_files);
        assert_eq!(result["diagnostics"], json!([]), "{result}");
    }

    fn reload_section(&self, named_files: &str) -> Value {
        let server = self.server.as_ref().unwrap();
        rewrite_herdr_config(
            &server.config_home,
            &format!(
                "{}\n[named_files]\n{named_files}",
                websocket_section(server.ws_addr.port())
            ),
        );
        let result = self.request("server.reload_config", json!({}));
        assert_eq!(result["result"]["type"], "config_reload", "{result}");
        result["result"].clone()
    }
}

impl Drop for NamedFileServer {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            cleanup_spawned_herdr(server.child, server.base);
        }
    }
}

fn request(method: &str, params: Value) -> String {
    json!({"id":"named-file-test","method":method,"params":params}).to_string()
}

fn raw_reply(ws: &mut WsClient, method: &str, params: Value) -> String {
    ws.send(&request(method, params));
    ws.read_raw(PATIENCE)
}

#[test]
fn named_files_marks_the_full_ansi_window_by_pane() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("report.md"), b"fixture").unwrap();
    fs::write(fixture.home.join("notes with spaces.md"), b"fixture").unwrap();
    fs::create_dir(fixture.home.join("directory.md")).unwrap();
    fs::write(fixture.home.join("credentials.json"), b"fixture").unwrap();
    std::os::unix::fs::symlink("credentials.json", fixture.home.join("alias.md")).unwrap();
    let first = fixture.pane();
    let second = fixture.pane();
    let rows = format!(
        "\x1b[31m😀 看 \x1b[32m./report.md:42:7\x1b[0m。\n\
        Again ~/report.md:5-12, and \"notes with spaces.md\".\n\
        Missing missing.md or directory.md or alias.md.\n{}rows ready\n",
        "Filler to keep the read window eligible for a continuity token.\n".repeat(5)
    );
    fixture.print(&first, &rows);
    fixture.print(&second, &rows);

    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut params = json!({"pane_id": first, "format":"ansi", "source":"recent", "lines":20, "continuity":true});
    let raw_baseline = raw_reply(&mut ws, "pane.read", params.clone());
    let baseline = serde_json::from_str::<Value>(&raw_baseline).unwrap()["result"]["read"].clone();
    assert!(baseline.get("files").is_none());
    params["named_files"] = false.into();
    assert_eq!(
        raw_reply(&mut ws, "pane.read", params.clone()),
        raw_baseline
    );
    params["named_files"] = true.into();
    let mut full = ws.request(&request("pane.read", params.clone()))["result"]["read"].clone();
    let files = full
        .as_object_mut()
        .unwrap()
        .remove("files")
        .expect("opt-in file list");
    assert_eq!(full, baseline);
    let marks = files.as_array().unwrap();
    assert_eq!(marks.len(), 3, "{marks:?}");
    let text = baseline["text"].as_str().unwrap();
    let first_line = text
        .split('\n')
        .position(|line| line.contains("./report.md"))
        .unwrap();
    assert_eq!(
        marks[0]["parts"],
        json!([{"line":first_line,"start":5,"end":21,"text":"./report.md:42:7"}])
    );
    assert_eq!(marks[0]["at"], json!({"line":42,"col":7}));
    assert_eq!(marks[1]["parts"][0]["text"], "~/report.md:5-12");
    assert_eq!(marks[1]["at"], json!({"line":5,"end_line":12}));
    assert_eq!(marks[2]["parts"][0]["text"], "notes with spaces.md");
    assert!(marks[2].get("at").is_none());
    assert_eq!(marks[0]["id"], marks[1]["id"]);
    let id = marks[0]["id"].as_str().unwrap();
    assert!(!id.is_empty() && id.len() <= 64);
    assert!(id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)));
    assert_ne!(marks[0]["id"], marks[2]["id"]);

    params["continue_from"] = baseline["continuity"]["token"].clone();
    let continued = ws.request(&request("pane.read", params.clone()))["result"]["read"].clone();
    assert!(continued["continued"].is_object(), "{continued}");
    assert_eq!(continued["text"], "");
    assert_eq!(continued["files"], files);

    params["pane_id"] = second.into();
    params.as_object_mut().unwrap().remove("continue_from");
    let other = fixture.request("pane.read", params);
    assert_ne!(other["result"]["read"]["files"][0]["id"], marks[0]["id"]);
    assert_eq!(
        other["result"]["read"]["files"][0]["parts"][0]["text"],
        "./report.md:42:7"
    );

    let reported = ws.request(&request(
        "pane.report_agent",
        json!({"pane_id":first,"source":"fixture","agent":"claude","state":"idle"}),
    ));
    assert_eq!(reported["result"]["type"], "ok", "{reported}");
    let mut agent = json!({"target":first,"format":"text","source":"recent"});
    let raw_agent = raw_reply(&mut ws, "agent.read", agent.clone());
    let plain_agent: Value = serde_json::from_str(&raw_agent).unwrap();
    assert_eq!(plain_agent["result"]["type"], "pane_read", "{plain_agent}");
    agent["named_files"] = true.into();
    assert_eq!(raw_reply(&mut ws, "agent.read", agent), raw_agent);
}

#[test]
fn named_files_marks_a_soft_wrapped_path_in_utf16() {
    let _lock = test_lock();
    let fixture =
        NamedFileServer::start_with(unique_test_dir(), "[server]\nheadless_cols = 25\n", &[]);
    fs::create_dir(fixture.home.join("docs")).unwrap();
    fs::write(fixture.home.join("docs/quarterly-report.md"), b"fixture").unwrap();
    let pane = fixture.pane();
    fixture.print(
        &pane,
        "\x1b[2J\x1b[H😀界 \x1b[32mdocs/quarterly-report.md:42:7\x1b[0m\nrows ready\n",
    );

    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let reply = ws.request(&request(
        "pane.read",
        json!({"pane_id":pane, "source":"recent", "format":"ansi", "named_files":true}),
    ));
    let read = &reply["result"]["read"];
    assert_eq!(read["cols"], 24, "{read}");
    let rows: Vec<_> = read["text"].as_str().unwrap().split('\n').collect();
    let line = rows
        .iter()
        .position(|row| row.contains("docs/quarterly-repo"))
        .unwrap();
    assert!(rows[line + 1].contains("rt.md:42:7"), "{rows:?}");
    let marks = read["files"].as_array().unwrap();
    assert_eq!(marks.len(), 1, "{marks:?}");
    assert!(marks[0]["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(
        marks[0]["parts"],
        json!([
            {"line":line,"start":4,"end":23,"text":"docs/quarterly-repo"},
            {"line":line + 1,"start":0,"end":10,"text":"rt.md:42:7"}
        ])
    );
    assert_eq!(marks[0]["at"], json!({"line":42,"col":7}));

    let unwrapped = ws.request(&request(
        "pane.read",
        json!({"pane_id":pane, "source":"recent_unwrapped", "format":"ansi", "named_files":true}),
    ));
    let logical = &unwrapped["result"]["read"];
    let line = logical["text"]
        .as_str()
        .unwrap()
        .split('\n')
        .position(|row| row.contains("docs/quarterly-report.md"))
        .unwrap();
    let logical_marks = logical["files"].as_array().unwrap();
    assert_eq!(logical_marks.len(), 1);
    assert_eq!(
        logical_marks[0],
        json!({
            "id": marks[0]["id"],
            "parts": [{"line":line,"start":4,"end":33,"text":"docs/quarterly-report.md:42:7"}],
            "at": {"line":42,"col":7}
        })
    );
}

#[cfg(unix)]
#[test]
fn named_files_marks_an_unquoted_path_with_spaces() {
    let _lock = test_lock();
    let fixture =
        NamedFileServer::start_with(unique_test_dir(), "[server]\nheadless_cols = 61\n", &[]);
    let store = fixture
        .home
        .join("Library/Application Support/dejavu/store");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("a.md"), b"fixture").unwrap();
    let secret = fixture.home.join("Library/Application Support/Signal");
    fs::create_dir_all(&secret).unwrap();
    fs::write(secret.join("a.md"), b"fixture").unwrap();
    let pane = fixture.pane();
    fixture.print(
        &pane,
        concat!(
            "\x1b[2J\x1b[H",
            "See ~/Library/Application Support/dejavu/store/ for it\n\n",
            "ls ~/Library/Application\\ Support/dejavu/store/a.md\n\n",
            "The note is in this file: ~/Library/Application\n",
            "  Support/dejavu/store/a.md\n\n",
            "~/Library/Application Support/Signal/a.md\n",
            "~/Library/Application Support/dejavu/store/gone.md\n",
            "rows ready\n",
        ),
    );
    let result = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "named_files":true, "named_folders":true
        }),
    );
    let read = &result["result"]["read"];
    let texts = |kind: &str| {
        read[kind]
            .as_array()
            .unwrap()
            .iter()
            .map(|mark| {
                mark["parts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|part| part["text"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        texts("files"),
        [
            vec!["~/Library/Application\\ Support/dejavu/store/a.md"],
            vec!["~/Library/Application", "Support/dejavu/store/a.md"],
        ],
        "{read}"
    );
    assert_eq!(
        texts("folders"),
        [["~/Library/Application Support/dejavu/store/"]],
        "{read}"
    );
    assert_eq!(read["files"][0]["id"], read["files"][1]["id"]);
}

#[test]
fn named_files_uses_wrap_evidence_on_logical_rows() {
    let _lock = test_lock();
    let fixture =
        NamedFileServer::start_with(unique_test_dir(), "[server]\nheadless_cols = 61\n", &[]);
    fs::create_dir(fixture.home.join("docs")).unwrap();
    for path in ["README.md", "docs/README.md", "docs/report.md"] {
        fs::write(fixture.home.join(path), b"fixture").unwrap();
    }
    let pane = fixture.pane();
    fixture.print(&pane, &format!(
        "\x1b[2J\x1b[H{} ls docs/\nREADME.md\n\n{:<59}│\n{:<59}│\n\n{:>60}\n  └─ ort.md\nrows ready\n",
        "x".repeat(62), "│ ls docs/", "│ README.md", "docs/rep",
    ));

    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let reply = ws.request(&request(
        "pane.read",
        json!({"pane_id":pane, "source":"recent_unwrapped", "format":"ansi", "named_files":true}),
    ));
    let read = &reply["result"]["read"];
    assert_eq!(read["cols"], 60, "{read}");
    let rows = read["text"]
        .as_str()
        .unwrap()
        .split('\n')
        .collect::<Vec<_>>();
    assert!(rows.iter().any(|row| row.starts_with(&"x".repeat(62))));
    let marks = read["files"].as_array().unwrap();
    assert_eq!(marks.len(), 3, "{marks:?}");
    let texts = marks
        .iter()
        .map(|mark| {
            mark["parts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part["text"].as_str().unwrap())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        [
            vec!["README.md"],
            vec!["README.md"],
            vec!["docs/rep", "ort.md"]
        ]
    );
    assert_eq!(marks[0]["id"], marks[1]["id"]);
    assert_eq!(marks[2]["parts"][1]["start"], 5);
}

#[test]
fn named_files_limits_marks_in_reading_order() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("report.md"), b"fixture").unwrap();
    let pane = fixture.pane();
    let mut rows = (1..=520)
        .map(|line| format!("See report.md:{line}.\n"))
        .collect::<String>();
    rows.push_str("rows ready\n");
    fixture.print(&pane, &rows);
    let result = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "lines":600, "named_files":true
        }),
    );
    let marks = result["result"]["read"]["files"].as_array().unwrap();
    assert_eq!(marks.len(), 512);
    for (index, mark) in marks.iter().enumerate() {
        assert_eq!(mark["at"]["line"], index + 9);
        assert_eq!(mark["id"], marks[0]["id"]);
    }
}

#[test]
fn named_files_repeated_misses_leave_room_for_an_older_file() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("report.md"), b"fixture").unwrap();
    let pane = fixture.pane();
    let rows = format!(
        "See report.md.\n{}rows ready\n",
        "missing.md missing.md missing.md\n".repeat(520)
    );
    fixture.print(&pane, &rows);
    let result = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "lines":600, "named_files":true
        }),
    );
    let marks = result["result"]["read"]["files"].as_array().unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0]["parts"][0]["text"], "report.md");
}

#[test]
fn named_files_confirms_extensionless_and_balanced_paths_and_quoted_alternatives() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    for path in [
        "bin/tool",
        "scripts/deploy",
        "build tools/Makefile",
        "feature/README",
        "report.md",
        "src/lib.rs",
        "draft.md",
        "read draft.md",
        "app/[id]/page.tsx",
        "app/(auth)/login.ts",
        "fallback.md",
    ] {
        let path = fixture.home.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    let pane = fixture.pane();
    fixture.print(
        &pane,
        concat!(
            "bin/tool and scripts/deploy\n",
            "\"build tools/Makefile\" and feature/README\n",
            "\"read report.md and src/lib.rs now\"\n",
            "\"please read report.md\" and \"read draft.md\"\n",
            "https://example.invalid/(report.md)\n",
            "[link](preview://example.invalid/(report.md))\n",
            "app/[id]/page.tsx and app/(auth)/login.ts\n",
            "\"please see app/[id]/page.tsx\" and Read(app/(auth)/login.ts)\n",
            "Read(fallback.md) and [fallback.md]\n",
            "rows ready\n",
        ),
    );
    let result = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "lines":20, "named_files":true
        }),
    );
    let marks = result["result"]["read"]["files"].as_array().unwrap();
    let parts = marks
        .iter()
        .map(|mark| mark["parts"][0]["text"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        parts,
        [
            "bin/tool",
            "scripts/deploy",
            "build tools/Makefile",
            "feature/README",
            "report.md",
            "src/lib.rs",
            "report.md",
            "read draft.md",
            "app/[id]/page.tsx",
            "app/(auth)/login.ts",
            "app/[id]/page.tsx",
            "app/(auth)/login.ts",
            "fallback.md",
            "fallback.md",
        ]
    );
}

#[test]
fn named_files_refuses_settings_inside_nondefault_agent_directories() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let home = base.join("home");
    let claude = home.join("claude-custom");
    let codex = home.join("codex-custom.2026");
    let agy = home.join("agy-custom");
    let fixture = NamedFileServer::start_with(
        base,
        "",
        &[
            ("CLAUDE_CONFIG_DIR", claude.to_str().unwrap()),
            ("CODEX_HOME", codex.to_str().unwrap()),
            ("PI_CODING_AGENT_DIR", "~/pi-custom"),
            ("ANTIGRAVITY_CLI_CONFIG_DIR", agy.to_str().unwrap()),
        ],
    );
    let blocked = [
        "claude-custom/settings.local.json",
        "claude-custom/.claude.json",
        "codex-custom.2026/config.toml",
        "codex-custom.2026/auth.json",
        "pi-custom/models.json",
        "pi-custom/auth.json",
        "agy-custom/mcp_config.json",
        "agy-custom/settings.json",
    ];
    let allowed = [
        "claude-custom/plans/plan.md",
        "codex-custom.2026/sessions/transcript.jsonl",
        "pi-custom/skills/example/SKILL.md",
        "agy-custom/docs/overview.md",
        "project/settings.json",
    ];
    for path in blocked.into_iter().chain(allowed) {
        let path = home.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    let rows = format!(
        "{}\nrows ready\n",
        blocked
            .into_iter()
            .chain(allowed)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let pane = fixture.pane();
    fixture.print(&pane, &rows);
    let result = fixture.request(
        "pane.read",
        json!({
            "pane_id":pane, "source":"recent", "lines":30, "named_files":true
        }),
    );
    let parts = result["result"]["read"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| mark["parts"][0]["text"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(parts, allowed);
}

#[test]
fn named_files_bad_glob_disables_startup_and_preserves_valid_rules_on_reload() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "[named_files]\nextra_secrets = [\"[abc\"]\n",
        &[],
    );
    let server = fixture.server.as_ref().unwrap();
    let pane = fixture.pane();
    fs::write(fixture.home.join("blocked.md"), b"fixture").unwrap();
    fs::write(fixture.home.join("allowed.md"), b"fixture").unwrap();
    fixture.print(&pane, "blocked.md allowed.md\nrows ready\n");
    let read = || {
        fixture.request(
            "pane.read",
            json!({
                "pane_id":pane, "source":"recent", "lines":20, "named_files":true
            }),
        )
    };
    assert!(fixture.request("ping", json!({}))["result"]["capabilities"]
        .get("named_files")
        .is_none());
    assert!(read()["result"]["read"].get("files").is_none());
    assert!(wait_for_log_contains(
        &server_log_path(&server.config_home),
        "invalid named files config",
        Duration::from_secs(4)
    ));
    fixture.reload("extra_secrets = [\"blocked.md\"]\n");
    let assert_rules = || {
        assert!(
            fixture.request("ping", json!({}))["result"]["capabilities"]["named_files"].is_object()
        );
        let response = read();
        let marks = response["result"]["read"]["files"].as_array().unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0]["parts"][0]["text"], "allowed.md");
    };
    assert_rules();
    let result = fixture.reload_section("enabled = false\nextra_secrets = [\"[abc\"]\n");
    assert!(
        result["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message
                .as_str()
                .unwrap()
                .contains("invalid named files config")),
        "{result}"
    );
    assert_rules();
}

#[test]
fn named_files_refreshes_positive_and_negative_disk_answers() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let old = fixture.home.join("old.md");
    fs::write(&old, b"fixture").unwrap();
    let pane = fixture.pane();
    fixture.print(&pane, "Saw old.md and new.md.\nrows ready\n");
    let listed = || {
        let response = fixture.request(
            "pane.read",
            json!({
                "pane_id":pane,"source":"recent","named_files":true,"lines":12
            }),
        );
        response["result"]["read"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|mark| mark["parts"][0]["text"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(), ["old.md"]);
    fs::remove_file(old).unwrap();
    fs::write(fixture.home.join("new.md"), b"fixture").unwrap();
    assert_eq!(listed(), ["old.md"]);
    thread::sleep(Duration::from_millis(2050));
    assert_eq!(listed(), ["new.md"]);
}

#[test]
fn named_files_capability_and_listing_follow_live_config() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("report.md"), b"fixture").unwrap();
    let pane = fixture.pane();
    fixture.print(&pane, "Wrote report.md.\nrows ready\n");
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let ping = request("ping", json!({}));
    let read = request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","named_files":true,"lines":12}),
    );
    let limits = json!({
        "chunk_bytes":783360,"max_bytes":67108864,"files":true,"changes":true,"change_marks":true,"file_search":true,"checkouts":true,"work":true,"reach":true,"work_search":true,"named_commits":true,"prompt_pictures":true,"written":true,"tree":true,"history":true,"find_name":true,"preview":2,
        "ticket_ttl_ms":600000,"stat":true,"byte_places":true,"file_links":true,"bytes":65536,"info":true,"info_tree_text":true,
        "entries":{"folder":500,"max_bytes":33554432,"depth":3}
    });
    assert_eq!(
        ws.request(&ping)["result"]["capabilities"]["named_files"],
        limits
    );
    let listed = ws.request(&read);
    let marks = listed["result"]["read"]["files"].as_array().unwrap();
    assert_eq!(marks.len(), 1, "{listed}");
    let files = request("pane.files", json!({"pane_id":pane}));
    let before = ws.request(&files);
    assert_eq!(before["result"]["files"][0]["id"], marks[0]["id"]);
    fixture.reload("extra_secrets = [\"*.md\"]\n");
    let after = ws.request(&files);
    assert_eq!(after["result"]["files"], json!([]), "{after}");
    assert_eq!(after["result"]["more"], true);
    assert_eq!(ws.request(&read)["result"]["read"]["files"], json!([]));

    fixture.reload("enabled = false\n");
    assert!(ws.request(&ping)["result"]["capabilities"]
        .get("named_files")
        .is_none());
    assert!(ws.request(&read)["result"]["read"].get("files").is_none());

    fixture.reload("enabled = true\n");
    assert_eq!(
        ws.request(&ping)["result"]["capabilities"]["named_files"],
        limits
    );
    assert_eq!(
        fixture.request("ping", json!({}))["result"]["capabilities"]["named_files"],
        limits
    );
    assert_eq!(
        ws.request(&read)["result"]["read"]["files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

struct ExternalDir(PathBuf);

impl Drop for ExternalDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn named_files_extra_roots_apply_to_an_existing_pane() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1")],
    );
    // Keep the target outside the live folder so only the configured
    // root can grant it to the pane.
    let outside = fixture
        .home
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("external.md"), b"fixture").unwrap();
    std::os::unix::fs::symlink(
        outside.join("external.md"),
        fixture.home.join("external.md"),
    )
    .unwrap();
    let pane = fixture.pane();
    fixture.print(&pane, "Wrote external.md.\nrows ready\n");
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let read = request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","named_files":true,"lines":12}),
    );
    assert_eq!(ws.request(&read)["result"]["read"]["files"], json!([]));
    let root = serde_json::to_string(&outside).unwrap();
    fixture.reload(&format!("extra_roots = [{root}]\n"));
    let marked = ws.request(&read);
    assert_eq!(
        marked["result"]["read"]["files"][0]["parts"][0]["text"],
        "external.md"
    );
    let files = request("pane.files", json!({"pane_id":pane}));
    assert_eq!(
        ws.request(&files)["result"]["files"][0]["id"],
        marked["result"]["read"]["files"][0]["id"]
    );
    fixture.reload("extra_roots = []\n");
    let refused = ws.request(&files);
    assert_eq!(refused["result"]["files"], json!([]), "{refused}");
    assert_eq!(refused["result"]["more"], true);
    assert_eq!(ws.request(&read)["result"]["read"]["files"], json!([]));
}

#[test]
#[ignore = "manual timing sample"]
fn named_files_warm_thousand_line_read_cost() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut rows = String::new();
    for row in 0..999 {
        if row < 300 {
            let name = format!("report-{row}.md");
            fs::write(fixture.home.join(&name), b"fixture").unwrap();
            rows.push_str(&format!("Wrote {name}.\n"));
        } else {
            rows.push_str("Checked the output and recorded the result.\n");
        }
    }
    rows.push_str("rows ready");
    fixture.print(&pane, &rows);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let plain = request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","format":"ansi","lines":1000}),
    );
    let listed = request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","format":"ansi","lines":1000,"named_files":true}),
    );
    let verify = |result: &Value| {
        let read = &result["result"]["read"];
        assert_eq!(read["text"].as_str().unwrap().split('\n').count(), 1000);
        assert_eq!(read["files"].as_array().unwrap().len(), 300, "{result}");
    };
    let sample = |ws: &mut WsClient, request: &str| {
        let start = Instant::now();
        let result = ws.request(request);
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(result["result"]["type"], "pane_read", "{result}");
        elapsed
    };
    let mut baseline = Vec::new();
    let mut opt_in = Vec::new();
    let mut delta = Vec::new();
    for batch in 0..4 {
        // Start each batch from fresh disk confirmations, then stay within
        // the two-second answer lifetime throughout its timing samples.
        if batch > 0 {
            thread::sleep(Duration::from_millis(2050));
        }
        verify(&ws.request(&listed));
        let started = Instant::now();
        for pair in 0..8 {
            let (a, b) = if pair % 2 == 0 {
                (sample(&mut ws, &plain), sample(&mut ws, &listed))
            } else {
                let b = sample(&mut ws, &listed);
                (sample(&mut ws, &plain), b)
            };
            baseline.push(a);
            opt_in.push(b);
            delta.push(b - a);
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cache expired during sample"
        );
    }
    fn median_ms(samples: &mut [f64]) -> f64 {
        samples.sort_by(f64::total_cmp);
        (samples[samples.len() / 2 - 1] + samples[samples.len() / 2]) / 2.0
    }
    println!(
        "1000 rows, 300 marks, {} warm pairs: plain {:.3} ms, named files {:.3} ms, paired delta {:.3} ms (median)",
        delta.len(), median_ms(&mut baseline), median_ms(&mut opt_in), median_ms(&mut delta)
    );
}

#[test]
fn named_files_resolves_the_original_configured_agent_directory() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let home = base.join("home");
    for dir in [
        "left/share",
        "right/share",
        "right/deep",
        "right/share/sessions",
    ] {
        fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::os::unix::fs::symlink(home.join("right/deep"), home.join("left/link")).unwrap();
    let configured = home.join("left/link/../share");
    let allowed = [
        "left/share/auth.json",
        "right/share/sessions/transcript.jsonl",
    ];
    for file in allowed.into_iter().chain(["right/share/auth.json"]) {
        fs::write(home.join(file), b"fixture").unwrap();
    }
    let fixture =
        NamedFileServer::start_with(base, "", &[("CODEX_HOME", configured.to_str().unwrap())]);
    let pane = fixture.pane();
    fixture.print(&pane, "left/share/auth.json\nright/share/auth.json\nright/share/sessions/transcript.jsonl\nrows ready\n");
    let read = fixture.request(
        "pane.read",
        json!({"pane_id":pane, "source":"recent", "named_files":true, "lines":16}),
    );
    let parts = read["result"]["read"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| mark["parts"][0]["text"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(parts, allowed);
}

#[test]
fn named_files_starts_off_after_an_unreadable_config_and_recovers_on_reload() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let home = base.join("home");
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("herdr.sock");
    fs::create_dir_all(&home).unwrap();
    let child = spawn_herdr_with_launch(
        &named_file_server_executable(),
        &config_home,
        &runtime_dir,
        Some(&socket_path),
        None,
        "theme = 7\n[named_files]\nextra_secrets = ['[z-a]']\n",
        &[("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin")],
    );
    wait_for_socket(&socket_path, PATIENCE);
    let call = |method, params| unix_request(&socket_path, &request(method, params));
    let ping = || call("ping", json!({}));
    let open = || {
        call(
            "pane.file.open",
            json!({"pane_id":"w1:p1","file_id":"f_unlisted"}),
        )
    };
    assert!(ping()["result"]["capabilities"]
        .get("named_files")
        .is_none());
    assert_eq!(open()["error"]["code"], "named_files_off");
    assert!(wait_for_log_contains(
        &server_log_path(&config_home),
        "config parse error",
        Duration::from_secs(4)
    ));

    rewrite_herdr_config(
        &config_home,
        "[named_files]\nextra_secrets = ['blocked.md']\n",
    );
    let result = call("server.reload_config", json!({}));
    assert_eq!(result["result"]["diagnostics"], json!([]), "{result}");
    assert!(ping()["result"]["capabilities"]["named_files"].is_object());
    assert_eq!(open()["error"]["code"], "file_unknown");
    cleanup_spawned_herdr(child, base);
}
