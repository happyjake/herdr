use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest as _, Sha256};
use std::io;
use std::os::fd::AsRawFd;
use tungstenite::protocol::Role;

use super::*;

const CHUNK_BYTES: usize = 783_360;
const FIVE_MIB: usize = 5 * 1024 * 1024;
const MOBILE_BYTES_PER_SECOND: u64 = 64 * 1024;

struct MobileReader {
    stream: TcpStream,
    next_read: Instant,
}

impl Read for MobileReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        thread::sleep(self.next_read.saturating_duration_since(Instant::now()));
        let started = Instant::now();
        let limit = buffer.len().min(8 * 1024);
        let bytes = self.stream.read(&mut buffer[..limit])?;
        self.next_read =
            started + Duration::from_nanos(bytes as u64 * 1_000_000_000 / MOBILE_BYTES_PER_SECOND);
        Ok(bytes)
    }
}

impl Write for MobileReader {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn constrain_receive_buffer(stream: &TcpStream) {
    // Make the transport encounter backpressure on localhost as it would on
    // a slow link. The socket otherwise buffers ahead of the reader.
    let bytes: libc::c_int = 64 * 1024;
    let result = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const bytes).cast(),
            std::mem::size_of_val(&bytes) as libc::socklen_t,
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
}

fn params(pane: &str, id: &str, version: &str, offset: usize) -> Value {
    json!({"pane_id":pane, "file_id":id, "version":version,"offset":offset})
}

fn request_chunk(params: Value) -> String {
    request("pane.file.chunk", params)
}

fn chunk_bytes(reply: &Value, offset: usize, size: usize) -> Vec<u8> {
    let result = &reply["result"];
    assert_eq!(result["type"], "pane_file_chunk", "{reply}");
    assert_eq!(result["offset"], offset);
    let bytes = STANDARD
        .decode(result["bytes_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes.len(), (size - offset).min(CHUNK_BYTES));
    assert_eq!(result["eof"], offset + bytes.len() == size);
    bytes
}

fn open_socket(fixture: &NamedFileServer, message: &str) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(&fixture.server.as_ref().unwrap().socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(format!("{message}\n").as_bytes()).unwrap();
    BufReader::new(stream)
}

fn server_trace(fixture: &NamedFileServer) -> Vec<Value> {
    let file = server_log_path(&fixture.server.as_ref().unwrap().config_home)
        .with_file_name("named-files.log");
    fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn assert_actor(event: &Value, client: &Client<'_>, local: bool) {
    if local {
        assert_eq!(event["local"], true);
        assert!(event.get("credential_id").is_none());
    } else {
        assert_eq!(event["credential_id"], client.credential_id);
        assert_eq!(event["label"], "Fixture browser");
        assert!(event.get("local").is_none());
    }
}

fn pipeline_full_chunks(fixture: &NamedFileServer, ws: &mut WsClient) -> Vec<u8> {
    let pane = fixture.pane();
    let bytes: Vec<_> = (0..4 * CHUNK_BYTES)
        .map(|index| ((index / 251) ^ index) as u8)
        .collect();
    fs::write(fixture.home.join("export.bin"), &bytes).unwrap();
    let marks = listed(fixture, &pane, &["export.bin"]);
    let id = &marks["export.bin"];
    let opened = ws.request(&request(
        "pane.file.open",
        json!({"pane_id": pane, "file_id": id}),
    ));
    let version = result(&opened)["file"]["version"].as_str().unwrap();
    constrain_receive_buffer(ws.websocket.get_ref());
    for offset in (0..bytes.len()).step_by(CHUNK_BYTES) {
        ws.send(&request_chunk(params(&pane, id, version, offset)));
    }
    bytes
}

#[test]
fn named_file_chunks_complete_on_a_websocket_reading_at_mobile_rate() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let mut client = Client::new(&fixture);
    let expected = pipeline_full_chunks(&fixture, &mut client.ws);
    let stream = client.ws.websocket.into_inner();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut websocket = WebSocket::from_raw_socket(
        MobileReader {
            stream,
            next_read: Instant::now(),
        },
        Role::Client,
        None,
    );
    for offset in (0..expected.len()).step_by(CHUNK_BYTES) {
        let frame = websocket.read().unwrap_or_else(|err| {
            panic!("WebSocket closed before receiving chunk at {offset}: {err}")
        });
        let Message::Text(payload) = frame else {
            panic!("expected a chunk text frame at {offset}, got {frame:?}");
        };
        let reply = serde_json::from_str(payload.as_str()).unwrap();
        assert_eq!(
            chunk_bytes(&reply, offset, expected.len()),
            expected[offset..offset + CHUNK_BYTES]
        );
    }
}

fn wait_for_write_timeout(fixture: &NamedFileServer, within: Duration) -> bool {
    let log = server_log_path(&fixture.server.as_ref().unwrap().config_home);
    let found = wait_for_log_contains(&log, "timed out writing websocket api message", within);
    if !found {
        let text = fs::read_to_string(&log).unwrap_or_default();
        eprintln!(
            "server log tail: {}",
            &text[text.ceil_char_boundary(text.len().saturating_sub(2048))..]
        );
    }
    found
}

fn drain_disconnected_peer(mut stream: &TcpStream) -> usize {
    let mut buffered = Vec::new();
    match stream.read_to_end(&mut buffered) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
        Err(err) => panic!("expected a disconnected WebSocket peer: {err}"),
    }
    buffered.len()
}

#[test]
fn named_file_chunks_drop_a_websocket_that_stops_reading() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let mut client = Client::new(&fixture);
    let expected = pipeline_full_chunks(&fixture, &mut client.ws);
    let mut stream = client.ws.websocket.get_ref();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut first = vec![0_u8; 100 * 1024];
    stream.read_exact(&mut first).unwrap();
    let stopped = Instant::now();
    assert!(wait_for_write_timeout(&fixture, Duration::from_secs(23)));
    assert!(first.len() + drain_disconnected_peer(stream) < expected.len() / 3 * 4);
    eprintln!(
        "stalled chunk connection closed after {:?}",
        stopped.elapsed()
    );
}

#[test]
fn websocket_small_messages_keep_the_five_second_write_timeout() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let mut client = Client::new(&fixture);
    let ping = request("ping", json!({}));
    let baseline = client.ws.request(&ping);
    assert_eq!(baseline["result"]["type"], "pong");
    assert!(baseline.to_string().len() < 4096);
    let stream = client.ws.websocket.get_ref();
    constrain_receive_buffer(stream);
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_millis(250)))
        .unwrap();

    // Queue ordinary pings without reading their replies. A single pong
    // fits into an empty kernel send buffer even if the client never reads.
    let started = Instant::now();
    let mut sent = 0;
    for _ in 0..12_000 {
        match client.ws.websocket.send(Message::text(ping.as_str())) {
            Ok(()) => sent += 1,
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                break;
            }
            Err(err) => panic!("failed to queue ping: {err}"),
        }
    }
    assert!(
        wait_for_write_timeout(
            &fixture,
            Duration::from_secs(8).saturating_sub(started.elapsed())
        ),
        "queued {sent} pings in {:?}",
        started.elapsed()
    );
    assert!(started.elapsed() >= Duration::from_secs(4));
    drain_disconnected_peer(client.ws.websocket.get_ref());
    eprintln!(
        "stalled ping connection closed after {:?}",
        started.elapsed()
    );
}

#[test]
fn named_file_chunks_are_stateless_ordered_or_pipelined_over_both_transports() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let bytes: Vec<u8> = (0..FIVE_MIB)
        .map(|index| ((index / 251) ^ index) as u8)
        .collect();
    fs::write(fixture.home.join("export.bin"), &bytes).unwrap();
    let marks = listed(&fixture, &pane, &["export.bin"]);
    let id = &marks["export.bin"];
    let mut client = Client::new(&fixture);
    let caps = fixture.request("ping", json!({}));
    assert_eq!(
        caps["result"]["capabilities"]["named_files"],
        json!({"chunk_bytes":CHUNK_BYTES,"max_bytes":64*1024*1024})
    );
    let opened = client.open(&pane, id, Value::Null);
    let version = result(&opened)["file"]["version"].as_str().unwrap();
    let offsets: Vec<_> = (0..bytes.len()).step_by(CHUNK_BYTES).collect();
    let going_back: Vec<_> = offsets.iter().copied().rev().collect();
    let reordered: Vec<_> = [3, 0, 5, 1, 6, 4, 2].map(|index| offsets[index]).into();
    let digest = Sha256::digest(&bytes);

    for (order, batch_len) in [(&offsets, 1), (&going_back, 1), (&reordered, 4)] {
        let mut received = [vec![0; bytes.len()], vec![0; bytes.len()]];
        for batch in order.chunks(batch_len) {
            for &offset in batch {
                client
                    .ws
                    .send(&request_chunk(params(&pane, id, version, offset)));
            }
            let websocket: Vec<_> = batch
                .iter()
                .map(|_| client.ws.read_raw(Duration::from_secs(10)))
                .collect();
            // The four-file budget is server-wide. Exercise each transport's
            // pipeline on its own, without a fifth simultaneous request.
            let sockets: Vec<_> = batch
                .iter()
                .map(|&offset| {
                    open_socket(&fixture, &request_chunk(params(&pane, id, version, offset)))
                })
                .collect();
            for ((&offset, raw), mut socket) in batch.iter().zip(websocket).zip(sockets) {
                let mut local = String::new();
                socket.read_line(&mut local).unwrap();
                assert!(raw.len() < 1024 * 1024 && local.len() <= 1024 * 1024);
                let local = local.strip_suffix('\n').unwrap();
                assert!(
                    raw == local,
                    "socket mismatch at offset {offset} ({} vs {} bytes)",
                    raw.len(),
                    local.len()
                );
                for (reply, output) in [raw.as_str(), local].into_iter().zip(&mut received) {
                    let chunk =
                        chunk_bytes(&serde_json::from_str(reply).unwrap(), offset, bytes.len());
                    output[offset..offset + chunk.len()].copy_from_slice(&chunk);
                }
            }
        }
        assert_eq!(Sha256::digest(&received[0]), digest);
        assert_eq!(Sha256::digest(&received[1]), digest);
    }

    // Reconnect and prove the version works without server-side export state.
    let mut reconnected = Client::new(&fixture);
    let last = *offsets.last().unwrap();
    let reply = reconnected.both("pane.file.chunk", params(&pane, id, version, last));
    assert_eq!(chunk_bytes(&reply, last, bytes.len()), bytes[last..]);
    let eof = reconnected.both("pane.file.chunk", params(&pane, id, version, bytes.len()));
    assert!(chunk_bytes(&eof, bytes.len(), bytes.len()).is_empty());
    for offset in [1, bytes.len() + 1] {
        let reply = client.both("pane.file.chunk", params(&pane, id, version, offset));
        assert_eq!(reply["error"]["code"], "invalid_params");
    }

    let events: Vec<_> = server_trace(&fixture)
        .into_iter()
        .filter(|event| event["event"] == "export")
        .collect();
    assert_eq!(events.len(), 10);
    for (outcome, expected) in [("ok", 3), ("invalid_params", 2)] {
        for local in [false, true] {
            let group: Vec<_> = events
                .iter()
                .filter(|event| event["outcome"] == outcome && (event["local"] == true) == local)
                .collect();
            assert_eq!(group.len(), expected);
            for event in group {
                assert_actor(event, &client, local);
                assert_eq!(event["size"], bytes.len());
                assert_eq!(
                    event["path"],
                    fixture
                        .home
                        .join("export.bin")
                        .canonicalize()
                        .unwrap()
                        .to_str()
                        .unwrap()
                );
            }
        }
    }
}

#[test]
fn named_file_chunks_rejudge_policy_and_version_on_every_request() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names = [
        "rewrite.dat",
        "redirect.dat",
        "gone.dat",
        "policy.dat",
        "turned-off.dat",
    ];
    for name in names {
        fs::write(fixture.home.join(name), vec![b'x'; CHUNK_BYTES + 200]).unwrap();
    }
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);
    let versions: std::collections::HashMap<_, _> = names
        .into_iter()
        .map(|name| {
            let response = client.open(&pane, &marks[name], Value::Null);
            let version = result(&response)["file"]["version"]
                .as_str()
                .unwrap()
                .to_owned();
            let first = client.both("pane.file.chunk", params(&pane, &marks[name], &version, 0));
            assert_eq!(chunk_bytes(&first, 0, CHUNK_BYTES + 200).len(), CHUNK_BYTES);
            (name, version)
        })
        .collect();

    let later = |client: &mut Client<'_>, name| {
        client.both(
            "pane.file.chunk",
            params(&pane, &marks[name], &versions[name], CHUNK_BYTES),
        )
    };
    fs::write(
        fixture.home.join("rewrite.dat"),
        vec![b'y'; CHUNK_BYTES + 201],
    )
    .unwrap();
    assert_eq!(
        later(&mut client, "rewrite.dat")["error"]["code"],
        "file_changed"
    );
    fs::create_dir(fixture.home.join(".ssh")).unwrap();
    fs::write(fixture.home.join(".ssh/report.dat"), b"fixture").unwrap();
    fs::remove_file(fixture.home.join("redirect.dat")).unwrap();
    std::os::unix::fs::symlink(
        fixture.home.join(".ssh/report.dat"),
        fixture.home.join("redirect.dat"),
    )
    .unwrap();
    assert_eq!(
        later(&mut client, "redirect.dat")["error"]["code"],
        "file_refused"
    );
    fs::remove_file(fixture.home.join("gone.dat")).unwrap();
    assert_eq!(later(&mut client, "gone.dat")["error"]["code"], "file_gone");

    fixture.reload("extra_secrets = ['policy.dat']\n");
    assert_eq!(
        later(&mut client, "policy.dat")["error"]["code"],
        "file_refused"
    );
    let unknown = client.both(
        "pane.file.chunk",
        params(&pane, "f_unlisted", &versions["policy.dat"], 0),
    );
    assert_eq!(unknown["error"]["code"], "file_unknown");
    fixture.reload("enabled = false\n");
    assert_eq!(
        later(&mut client, "turned-off.dat")["error"]["code"],
        "named_files_off"
    );

    let events: Vec<_> = server_trace(&fixture)
        .into_iter()
        .filter(|event| event["event"] == "export")
        .collect();
    let outcomes: Vec<_> = events
        .iter()
        .step_by(2)
        .map(|event| event["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(
        outcomes,
        [
            "ok",
            "ok",
            "ok",
            "ok",
            "ok",
            "file_changed",
            "file_refused",
            "file_gone",
            "file_refused",
            "file_unknown",
            "named_files_off"
        ]
    );
    assert_eq!(events.len(), outcomes.len() * 2);
    for pair in events.chunks_exact(2) {
        assert_actor(&pair[0], &client, false);
        assert_actor(&pair[1], &client, true);
        assert_eq!(pair[0]["outcome"], pair[1]["outcome"]);
        if pair[0]["outcome"] == "file_unknown" {
            assert_eq!(pair[0]["file_id"], "f_unlisted");
            assert!(pair[0].get("path").is_none());
        }
    }
}

#[cfg(debug_assertions)]
#[test]
fn named_file_chunks_share_the_injected_export_ceiling_with_open() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_MAX_BYTES", "1048576")],
    );
    let pane = fixture.pane();
    fs::write(fixture.home.join("over.bin"), vec![1; 1_048_577]).unwrap();
    let marks = listed(&fixture, &pane, &["over.bin"]);
    let mut client = Client::new(&fixture);
    let ping = fixture.request("ping", json!({}));
    assert_eq!(
        ping["result"]["capabilities"]["named_files"]["max_bytes"],
        1_048_576
    );
    let response = client.open(&pane, &marks["over.bin"], Value::Null);
    let opened = result(&response);
    assert_eq!(opened["file"]["exportable"], false);
    let reply = client.both(
        "pane.file.chunk",
        params(
            &pane,
            &marks["over.bin"],
            opened["file"]["version"].as_str().unwrap(),
            0,
        ),
    );
    assert_eq!(reply["error"]["code"], "file_too_large");
    let events = server_trace(&fixture);
    let exports: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "export")
        .collect();
    assert_eq!(exports.len(), 2);
    assert!(exports
        .iter()
        .all(|event| event["outcome"] == "file_too_large"));
}

#[cfg(debug_assertions)]
#[test]
fn named_file_chunks_report_a_version_change_when_the_file_grows_past_the_ceiling() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_MAX_BYTES", "1048576")],
    );
    let pane = fixture.pane();
    let size = 1024 * 1024;
    let file = fs::File::create(fixture.home.join("growing.bin")).unwrap();
    file.set_len(size as u64).unwrap();
    let marks = listed(&fixture, &pane, &["growing.bin"]);
    let id = &marks["growing.bin"];
    let mut client = Client::new(&fixture);
    let response = client.open(&pane, id, Value::Null);
    let opened = result(&response);
    assert_eq!(opened["file"]["exportable"], true);
    let version = opened["file"]["version"].as_str().unwrap();
    let first = client.both("pane.file.chunk", params(&pane, id, version, 0));
    assert_eq!(chunk_bytes(&first, 0, size), vec![0; CHUNK_BYTES]);

    file.set_len((size + 1) as u64).unwrap();
    let reply = client.both("pane.file.chunk", params(&pane, id, version, CHUNK_BYTES));
    assert_eq!(reply["error"]["code"], "file_changed");
}

#[cfg(debug_assertions)]
#[test]
#[ignore = "manual transfer timing at the injected ceiling"]
fn named_file_chunks_measure_the_test_ceiling() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_MAX_BYTES", "5242880")],
    );
    let pane = fixture.pane();
    let bytes: Vec<u8> = (0..FIVE_MIB)
        .map(|index| ((index / 251) ^ index) as u8)
        .collect();
    fs::write(fixture.home.join("limit.bin"), &bytes).unwrap();
    let marks = listed(&fixture, &pane, &["limit.bin"]);
    let mut client = Client::new(&fixture);
    let opened = client.open(&pane, &marks["limit.bin"], Value::Null);
    let opened = result(&opened);
    assert_eq!(opened["file"]["exportable"], true);
    let version = opened["file"]["version"].as_str().unwrap();
    let started = Instant::now();
    let mut received = Vec::new();
    for offset in (0..FIVE_MIB).step_by(CHUNK_BYTES) {
        let reply = client.ws.request(&request_chunk(params(
            &pane,
            &marks["limit.bin"],
            version,
            offset,
        )));
        received.extend(chunk_bytes(&reply, offset, FIVE_MIB));
    }
    let elapsed = started.elapsed();
    assert_eq!(Sha256::digest(&received), Sha256::digest(&bytes));
    println!(
        "{} bytes at injected ceiling: {:.1} ms over WebSocket",
        bytes.len(),
        elapsed.as_secs_f64() * 1000.0
    );
}
