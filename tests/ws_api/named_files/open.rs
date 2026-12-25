use super::*;
use std::io::{BufRead, BufReader};

#[path = "byte_places.rs"]
mod byte_places;
#[path = "bytes.rs"]
mod bytes;
#[path = "certificates.rs"]
mod certificates;
#[path = "chunks.rs"]
pub(super) mod chunks;
#[path = "entries.rs"]
mod entries;
#[path = "images.rs"]
mod images;
#[path = "info.rs"]
mod info;
#[path = "jpeg_orientation.rs"]
mod jpeg_orientation;
#[path = "models.rs"]
mod models;
#[path = "preview_kinds.rs"]
pub(super) mod preview_kinds;
#[path = "stat.rs"]
mod stat;
#[path = "tickets.rs"]
pub(super) mod tickets;
#[path = "wrapped.rs"]
mod wrapped;

struct Client<'a> {
    fixture: &'a NamedFileServer,
    ws: WsClient,
    credential_id: String,
}

impl<'a> Client<'a> {
    fn new(fixture: &'a NamedFileServer) -> Self {
        let socket = &fixture.server.as_ref().unwrap().socket_path;
        let minted = unix_request(socket, &mint_request("trace-credential", "Fixture browser"));
        let (credential_id, token) = minted_credential(&minted);
        let ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, &token);
        Self {
            fixture,
            ws,
            credential_id,
        }
    }

    fn open(&mut self, pane: &str, id: &str, place: Value) -> Value {
        let mut params = json!({"pane_id":pane, "file_id":id});
        if !place.is_null() {
            params["place"] = place;
        }
        self.both("pane.file.open", params)
    }

    fn both(&mut self, method: &str, params: Value) -> Value {
        let message = request(method, params);
        self.ws.send(&message);
        let websocket = self.ws.read_raw(Duration::from_secs(5));
        let mut socket =
            UnixStream::connect(&self.fixture.server.as_ref().unwrap().socket_path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.write_all(format!("{message}\n").as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(socket).read_line(&mut reply).unwrap();
        assert!(
            websocket == reply.strip_suffix('\n').unwrap(),
            "{method} replies differ ({} WebSocket bytes and {} socket bytes)",
            websocket.len(),
            reply.len().saturating_sub(1)
        );
        assert!(websocket.len() < 1024 * 1024);
        eprintln!("named file reply bytes: {}", websocket.len());
        serde_json::from_str(&websocket).unwrap()
    }

    fn trace(&self) -> Vec<Value> {
        let server = self.fixture.server.as_ref().unwrap();
        let path = server_log_path(&server.config_home).with_file_name("named-files.log");
        let raw = fs::read_to_string(path).unwrap();
        assert!(!raw.contains("never write these content bytes"));
        let events: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len() % 2, 0);
        for pair in events.chunks_exact(2) {
            for event in pair {
                assert_eq!(event["event"], "open");
                let ts = event["ts"].as_str().unwrap();
                assert!(time::OffsetDateTime::parse(
                    ts,
                    &time::format_description::well_known::Rfc3339
                )
                .is_ok());
                assert!(event.get("content").is_none());
            }
            assert_eq!(pair[0]["credential_id"], self.credential_id);
            assert_eq!(pair[0]["label"], "Fixture browser");
            assert!(pair[0].get("local").is_none());
            assert_eq!(pair[1]["local"], true);
            assert!(pair[1].get("credential_id").is_none());
            for field in [
                "event", "outcome", "file_id", "pane_id", "path", "size", "kind",
            ] {
                assert_eq!(pair[0][field], pair[1][field], "{field}");
            }
        }
        events
    }
}

pub(super) fn listed(
    fixture: &NamedFileServer,
    pane: &str,
    names: &[&str],
) -> std::collections::HashMap<String, String> {
    fixture.print(pane, &format!("{}\nrows ready\n", names.join("\n")));
    let result = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent","lines":50,"named_files":true}),
    );
    let files = result["result"]["read"]["files"].as_array().unwrap();
    let by_name: std::collections::HashMap<_, _> = files
        .iter()
        .map(|mark| {
            (
                mark["parts"][0]["text"].as_str().unwrap().to_owned(),
                mark["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for name in names {
        assert!(by_name.contains_key(*name), "{name}: {result}");
    }
    by_name
}

fn result(reply: &Value) -> &Value {
    assert_eq!(reply["result"]["type"], "pane_file", "{reply}");
    &reply["result"]
}

fn late_nul_markdown() -> String {
    let mut source = "x".repeat(20_000);
    source.push('\0');
    source
}

#[test]
fn named_file_open_sniffs_bytes_and_traces_both_transports() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let bad_late = late_nul_markdown();
    let files: &[(&str, &[u8], &str, &str)] = &[
        (
            "notes.md",
            b"never write these content bytes\n",
            "text",
            "text/markdown",
        ),
        ("article.markdown", b"# Heading", "text", "text/markdown"),
        ("index.htm", b"<!doctype html>", "text", "text/html"),
        ("words.png", b"ordinary text", "text", "text/plain"),
        ("diagram.svg", b"<svg/>", "svg", "image/svg+xml"),
        ("empty.txt", b"", "text", "text/plain"),
        (
            "binary.txt",
            b"hello\x00world",
            "other",
            "application/octet-stream",
        ),
        (
            "invalid.md",
            b"broken\xff",
            "other",
            "application/octet-stream",
        ),
        (
            "late.md",
            bad_late.as_bytes(),
            "other",
            "application/octet-stream",
        ),
        ("png.txt", b"\x89PNG\r\n\x1a\n", "other", "image/png"),
        ("jpeg.txt", b"\xff\xd8\xff", "other", "image/jpeg"),
        ("gif.txt", b"GIF89a", "other", "image/gif"),
        (
            "webp.txt",
            b"RIFF\x00\x00\x00\x00WEBP",
            "other",
            "image/webp",
        ),
        ("pdf.txt", b"%PDF-1.7\n", "other", "application/pdf"),
    ];
    for (name, bytes, _, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|row| row.0).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    for (name, bytes, kind, media) in files {
        let response = client.open(&pane, &marks[*name], Value::Null);
        let opened = result(&response);
        assert_eq!(opened["file"]["name"], *name);
        assert_eq!(opened["file"]["path"], format!("~/{name}"));
        assert_eq!(opened["file"]["size"], bytes.len());
        assert_eq!(opened["file"]["kind"], *kind);
        assert_eq!(opened["file"]["media_type"], *media);
        assert_eq!(opened["file"]["exportable"], true);
        assert!(opened["file"]["modified_ms"].as_i64().unwrap() > 0);
        let version = opened["file"]["version"].as_str().unwrap();
        assert!(
            version.len() <= 64
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        );
        if matches!(*kind, "text" | "svg") {
            assert_eq!(
                opened["text"],
                json!({
                    "content": std::str::from_utf8(bytes).unwrap(), "start_byte":0, "end_byte":bytes.len(),
                    "first_line":1, "more_before":false, "more_after":false
                })
            );
        } else {
            assert!(opened.get("text").is_none());
        }
        assert!(opened.get("image").is_none());
    }
    let events = client.trace();
    assert_eq!(events.len(), files.len() * 2);
    for (event, (name, bytes, kind, _)) in events.iter().step_by(2).zip(files) {
        assert_eq!(event["outcome"], "ok");
        assert_eq!(event["pane_id"], pane);
        assert_eq!(
            event["path"],
            fixture
                .home
                .join(name)
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
        );
        assert_eq!(event["size"], bytes.len());
        assert_eq!(event["kind"], *kind);
    }
}

#[test]
fn named_file_open_positions_five_mebibyte_text_and_bounds_escaped_replies() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    const LINE_BYTES: usize = 128;
    const LINES: usize = 5 * 1024 * 1024 / LINE_BYTES;
    let text = (1..=LINES)
        .map(|line| format!("{line:05}{}\n", "x".repeat(LINE_BYTES - 6)))
        .collect::<String>();
    assert_eq!(text.len(), 5 * 1024 * 1024);
    fs::write(fixture.home.join("large.txt"), &text).unwrap();
    let escaped = "\u{1}".repeat(300_000);
    fs::write(fixture.home.join("escaped.txt"), &escaped).unwrap();
    let unicode = "界😀".repeat(240_000);
    fs::write(fixture.home.join("unicode.txt"), &unicode).unwrap();
    let marks = listed(
        &fixture,
        &pane,
        &["large.txt", "escaped.txt", "unicode.txt"],
    );
    let mut client = Client::new(&fixture);
    let mut read = |place| result(&client.open(&pane, &marks["large.txt"], place))["text"].clone();
    let start = read(json!("start"));
    let end = read(json!("end"));
    let middle = read(json!({"line": 21_123}));
    assert_eq!(read(json!({"line": LINES + 1})), end);
    assert_eq!(read(json!({"line": 2})), start);
    assert_eq!(start["first_line"], 1);
    assert_eq!(start["more_before"], false);
    assert_eq!(start["more_after"], true);
    assert_eq!(end["more_before"], true);
    assert_eq!(end["more_after"], false);
    assert_eq!(end["end_byte"], text.len());
    assert_eq!(middle["more_before"], true);
    assert_eq!(middle["more_after"], true);
    assert!((20_923..=21_123).contains(&middle["first_line"].as_u64().unwrap()));
    assert!(middle["content"]
        .as_str()
        .unwrap()
        .lines()
        .any(|line| line.starts_with("21123")));
    for window in [start, end, middle] {
        let start = window["start_byte"].as_u64().unwrap() as usize;
        let end = window["end_byte"].as_u64().unwrap() as usize;
        assert_eq!(start % LINE_BYTES, 0);
        assert_eq!(end % LINE_BYTES, 0);
        assert_eq!(window["first_line"], start / LINE_BYTES + 1);
        assert_eq!(window["content"], &text[start..end]);
    }

    let response = client.open(&pane, &marks["escaped.txt"], json!("start"));
    let wire_bytes = serde_json::to_vec(&response).unwrap().len();
    assert!(
        (1024 * 1024 - 128..1024 * 1024).contains(&wire_bytes),
        "{wire_bytes}"
    );
    let escaped_window = &result(&response)["text"];
    let end = escaped_window["end_byte"].as_u64().unwrap() as usize;
    assert_eq!(escaped_window["content"], &escaped[..end]);
    assert_eq!(escaped_window["more_after"], true);
    for place in [json!("start"), json!("end")] {
        let response = client.open(&pane, &marks["unicode.txt"], place);
        let window = &result(&response)["text"];
        let from = window["start_byte"].as_u64().unwrap() as usize;
        let end = window["end_byte"].as_u64().unwrap() as usize;
        assert!(unicode.is_char_boundary(from) && unicode.is_char_boundary(end));
        assert_eq!(window["first_line"], 1);
        assert_eq!(window["content"], &unicode[from..end]);
    }
}

#[test]
fn named_file_open_preserves_crlf_at_the_end_of_a_window() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let path = fixture.home.join("crlf.txt");
    let size = 1024 * 1024;
    fs::write(&path, "a".repeat(size)).unwrap();
    let marks = listed(&fixture, &pane, &["crlf.txt"]);
    let id = &marks["crlf.txt"];
    let mut client = Client::new(&fixture);

    // Measure the content budget for this reply with an undelimited ASCII
    // file, then keep the same file size and request id for each case.
    let probe = client.open(&pane, id, json!("start"));
    let budget = result(&probe)["text"]["end_byte"].as_u64().unwrap() as usize;
    assert!(budget < size);
    for (delimiter_budget, omitted) in [(4, ""), (2, "\r\n")] {
        let prefix = "a".repeat(budget - delimiter_budget);
        let second = format!("{}\r\n", "b".repeat(size - prefix.len() - 4));
        let source = format!("{prefix}\r\n{second}");
        fs::write(&path, &source).unwrap();
        let first = client.open(&pane, id, json!("start"));
        let next = client.open(&pane, id, json!({"line": 2}));
        let first = &result(&first)["text"];
        let next = &result(&next)["text"];
        let end = first["end_byte"].as_u64().unwrap() as usize;
        let from = next["start_byte"].as_u64().unwrap() as usize;
        assert_eq!(first["start_byte"], 0);
        assert_eq!(first["first_line"], 1);
        assert_eq!(next["first_line"], 2);
        assert_eq!(next["end_byte"], size);
        assert_eq!(&source[end..from], omitted);
        assert_eq!(next["content"], second);
        assert!(
            format!(
                "{}{omitted}{}",
                first["content"].as_str().unwrap(),
                next["content"].as_str().unwrap()
            )
            .as_bytes()
                == source.as_bytes(),
            "windows disagreed with the source at delimiter budget {delimiter_budget}"
        );
    }
}

#[test]
fn named_file_open_checks_pane_ids_and_current_policy_before_reading() {
    let _lock = test_lock();
    let base = std::env::temp_dir().join(format!("audit-{}", std::process::id()));
    let fixture = NamedFileServer::start_with(base, "", &[]);
    let pane = fixture.pane();
    let other = fixture.pane();
    let names = [
        "gone.txt",
        "folder.txt",
        "pipe.txt",
        "alias.txt",
        "outside.txt",
        "rewrite.txt",
        "reloaded.txt",
    ];
    for name in names {
        fs::write(fixture.home.join(name), b"before").unwrap();
    }
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    let unknown_before = client.open(&pane, "f_unlisted", Value::Null);
    fs::write(
        fixture.home.join("f_unlisted"),
        b"never write these content bytes",
    )
    .unwrap();
    assert_eq!(
        client.open(&pane, "f_unlisted", Value::Null),
        unknown_before
    );
    assert_eq!(unknown_before["error"]["code"], "file_unknown");
    let to_close = listed(&fixture, &other, &["rewrite.txt"]);
    assert_ne!(to_close["rewrite.txt"], marks["rewrite.txt"]);
    assert_eq!(
        client.open(&other, &marks["rewrite.txt"], Value::Null)["error"]["code"],
        "file_unknown"
    );
    let closed = fixture.request("pane.close", json!({"pane_id":other}));
    assert_eq!(closed["result"]["type"], "ok", "{closed}");
    assert_eq!(
        client.open(&other, &to_close["rewrite.txt"], Value::Null)["error"]["code"],
        "file_unknown"
    );

    let home = &fixture.home;
    for name in [
        "gone.txt",
        "folder.txt",
        "pipe.txt",
        "alias.txt",
        "outside.txt",
    ] {
        fs::remove_file(home.join(name)).unwrap();
    }
    fs::create_dir(home.join("folder.txt")).unwrap();
    let fifo = std::ffi::CString::new(home.join("pipe.txt").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    fs::create_dir(home.join(".ssh")).unwrap();
    fs::write(home.join(".ssh/key.txt"), b"fixture").unwrap();
    std::os::unix::fs::symlink(home.join(".ssh/key.txt"), home.join("alias.txt")).unwrap();

    // The checkout fixture sits outside the server's fake home and scratch
    // roots on ordinary checkouts, including the real-server test host.
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let can_plant_outside = !["/tmp", "/private/tmp", "/var/tmp"].iter().any(|root| {
        Path::new(root)
            .canonicalize()
            .is_ok_and(|root| checkout.starts_with(root))
    });
    let outside = can_plant_outside.then(|| {
        let dir = checkout.join(format!(
            ".{}",
            unique_test_dir().file_name().unwrap().to_str().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let dir = ExternalDir(dir);
        fs::write(dir.0.join("report.txt"), b"fixture").unwrap();
        std::os::unix::fs::symlink(dir.0.join("report.txt"), home.join("outside.txt")).unwrap();
        dir
    });

    assert_eq!(
        client.open(&pane, &marks["gone.txt"], Value::Null)["error"]["code"],
        "file_gone"
    );
    for name in ["folder.txt", "pipe.txt", "alias.txt"] {
        assert_eq!(
            client.open(&pane, &marks[name], Value::Null)["error"]["code"],
            "file_refused",
            "{name}"
        );
    }
    if outside.is_some() {
        assert_eq!(
            client.open(&pane, &marks["outside.txt"], Value::Null)["error"]["code"],
            "file_refused"
        );
    }
    let response = client.open(&pane, &marks["rewrite.txt"], Value::Null);
    let first = result(&response);
    fs::write(home.join("rewrite.txt"), b"new content").unwrap();
    let terminal = fixture.request("pane.get", json!({"pane_id":pane}))["result"]["pane"]
        ["terminal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = client.open(&terminal, &marks["rewrite.txt"], Value::Null);
    let second = result(&response);
    assert_eq!(second["text"]["content"], "new content");
    assert_ne!(first["file"]["version"], second["file"]["version"]);
    fixture.reload("extra_secrets = [\"reloaded.txt\"]\n");
    assert_eq!(
        client.open(&pane, &marks["reloaded.txt"], Value::Null)["error"]["code"],
        "file_refused"
    );
    fixture.reload("enabled = false\n");
    assert_eq!(
        client.open(&pane, &marks["rewrite.txt"], Value::Null)["error"]["code"],
        "named_files_off"
    );
    assert_eq!(
        client.open(&pane, "f_unlisted", Value::Null)["error"]["code"],
        "named_files_off"
    );

    let events = client.trace();
    let mut outcomes = vec!["file_unknown"; 4];
    outcomes.extend(["file_gone", "file_refused", "file_refused", "file_refused"]);
    if outside.is_some() {
        outcomes.push("file_refused");
    }
    outcomes.extend([
        "ok",
        "ok",
        "file_refused",
        "named_files_off",
        "named_files_off",
    ]);
    assert_eq!(
        events
            .iter()
            .step_by(2)
            .map(|event| event["outcome"].as_str().unwrap())
            .collect::<Vec<_>>(),
        outcomes
    );
    assert_eq!(events[0]["file_id"], "f_unlisted");
    assert!(events[0].get("path").is_none());
    let secret = home.join(".ssh/key.txt").canonicalize().unwrap();
    assert!(events.iter().any(
        |event| event["path"] == secret.to_str().unwrap() && event["outcome"] == "file_refused"
    ));
    assert_eq!(
        events
            .iter()
            .filter(|row| row["pane_id"] == terminal && row["outcome"] == "ok")
            .count(),
        2
    );
}

#[test]
fn named_file_open_and_chunk_refuse_a_parent_redirected_to_a_secret_folder() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let parent = fixture.home.join("notes");
    let replacement = fixture.home.join(".ssh");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    fs::write(parent.join("report.txt"), b"fixture").unwrap();
    fs::write(replacement.join("report.txt"), b"other fixture").unwrap();

    let pane = fixture.pane();
    let marks = listed(&fixture, &pane, &["notes/report.txt"]);
    let id = &marks["notes/report.txt"];
    let mut client = Client::new(&fixture);
    let opened = client.open(&pane, id, Value::Null);
    let file = result(&opened);
    assert_eq!(file["text"]["content"], "fixture");
    let chunk = json!({"pane_id":pane,"file_id":id,"version":file["file"]["version"],"offset":0});

    fs::rename(&parent, fixture.home.join("previous-notes")).unwrap();
    std::os::unix::fs::symlink(replacement, parent).unwrap();
    assert_eq!(
        client.open(&pane, id, Value::Null)["error"]["code"],
        "file_refused"
    );
    assert_eq!(
        client.both("pane.file.chunk", chunk)["error"]["code"],
        "file_refused"
    );
}

#[test]
fn named_file_open_omits_line_numbers_above_export_ceiling() {
    use std::io::{Seek, SeekFrom};
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut big = fs::File::create(fixture.home.join("oversize.txt")).unwrap();
    let bookend = "fixture text\n".repeat(90_000);
    let size = 64 * 1024 * 1024 + 1;
    big.write_all(bookend.as_bytes()).unwrap();
    big.seek(SeekFrom::Start(size - bookend.len() as u64))
        .unwrap();
    big.write_all(bookend.as_bytes()).unwrap();
    drop(big);
    let marks = listed(&fixture, &pane, &["oversize.txt"]);
    let mut client = Client::new(&fixture);
    for place in ["start", "end"] {
        let response = client.open(&pane, &marks["oversize.txt"], json!(place));
        let opened = result(&response);
        assert_eq!(opened["file"]["size"], size);
        assert_eq!(opened["file"]["exportable"], false);
        assert_eq!(opened["file"]["kind"], "text");
        assert!(opened["text"].get("first_line").is_none());
        assert_eq!(opened["text"]["more_before"], place == "end");
        assert_eq!(opened["text"]["more_after"], place == "start");
    }
}

#[test]
fn named_file_open_trace_omits_unknown_tree_file_ids() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut client = Client::new(&fixture);
    for id in ["f_unknown", "g_unknown", "ff_unknown"] {
        let reply = client.open(&pane, id, Value::Null);
        assert_eq!(reply["error"]["code"], "file_unknown");
    }
    let events = client.trace();
    assert_eq!(events.len(), 6);
    assert_eq!(events[0]["file_id"], "f_unknown");
    for event in &events[2..] {
        assert_eq!(event["outcome"], "file_unknown");
        assert!(event.get("file_id").is_none(), "{event}");
    }
}

#[test]
fn named_file_open_survives_trace_failure_and_warns_once() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let server = fixture.server.as_ref().unwrap();
    let server_log = server_log_path(&server.config_home);
    fs::create_dir(server_log.with_file_name("named-files.log")).unwrap();
    let pane = fixture.pane();
    fs::write(fixture.home.join("report.txt"), "fixture").unwrap();
    let marks = listed(&fixture, &pane, &["report.txt"]);
    let mut client = Client::new(&fixture);
    for _ in 0..2 {
        let response = client.open(&pane, &marks["report.txt"], Value::Null);
        assert_eq!(result(&response)["text"]["content"], "fixture");
    }
    assert!(wait_for_log_contains(
        &server_log,
        "could not write named file trace",
        Duration::from_secs(4)
    ));
    assert_eq!(
        fs::read_to_string(server_log)
            .unwrap()
            .matches("could not write named file trace")
            .count(),
        1
    );
}

#[test]
fn named_file_open_and_chunk_accept_the_pane_read_legacy_id() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let legacy = pane.replace(":p", "-");
    fs::write(fixture.home.join("notes.md"), "readable").unwrap();
    let marks = listed(&fixture, &legacy, &["notes.md"]);
    let id = &marks["notes.md"];
    let mut client = Client::new(&fixture);
    let reply = client.open(&legacy, id, Value::Null);
    let opened = result(&reply);
    assert_eq!(opened["text"]["content"], "readable");
    let chunk = client.both(
        "pane.file.chunk",
        json!({
            "pane_id": legacy, "file_id": id, "version": opened["file"]["version"], "offset": 0
        }),
    );
    assert_eq!(
        chunk["result"],
        json!({
            "type":"pane_file_chunk", "offset":0, "bytes_b64":"cmVhZGFibGU=", "eof":true
        })
    );
}
