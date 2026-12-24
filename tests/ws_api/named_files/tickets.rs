use super::*;
use std::io::{Seek, SeekFrom};

pub(super) const MP3: &[u8] = include_bytes!("fixtures/id3.mp3");
const MP4: &[u8] = b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00isommp42";

fn file_version(fixture: &NamedFileServer, pane: &str, id: &str) -> String {
    let reply = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2}),
    );
    result(&reply)["file"]["version"].as_str().unwrap().into()
}

pub(super) fn issue(fixture: &NamedFileServer, pane: &str, id: &str, version: &str) -> Value {
    fixture.request(
        "pane.file.ticket",
        json!({"pane_id":pane,"file_id":id,"version":version}),
    )
}

pub(in super::super) fn ticket(reply: &Value) -> &Value {
    assert_eq!(reply["result"]["type"], "pane_file_ticket", "{reply}");
    let result = &reply["result"];
    let token = result["ticket"].as_str().unwrap();
    assert!((22..=64).contains(&token.len()));
    assert!(token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)));
    assert_eq!(result["path"], format!("/file/{token}"));
    assert!(result["expires_ms"].as_u64().is_some());
    result
}

fn issued_for(fixture: &NamedFileServer, pane: &str, file_id: &str) -> Value {
    let version = file_version(fixture, pane, file_id);
    ticket(&issue(fixture, pane, file_id, &version)).clone()
}

#[test]
fn named_file_stat_matches_the_refusals_of_ticket_issue_and_other_readers() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let control_pane = fixture.pane();
    let parent = fixture.home.join("tracks");
    let secret = fixture.home.join(".ssh");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&secret).unwrap();
    for file in [
        parent.join("track.bin"),
        secret.join("track.bin"),
        fixture.home.join("alias.bin"),
        fixture.home.join("allowed.bin"),
    ] {
        fs::write(file, MP3).unwrap();
    }
    let marks = listed(&fixture, &pane, &["tracks/track.bin", "alias.bin"]);
    let id = &marks["tracks/track.bin"];
    let alias = &marks["alias.bin"];
    let track_version = file_version(&fixture, &pane, id);
    let alias_version = file_version(&fixture, &pane, alias);
    let allowed = listed(&fixture, &control_pane, &["allowed.bin"]);
    let control = issued_for(&fixture, &control_pane, &allowed["allowed.bin"]);
    ticket(&issue(&fixture, &pane, id, &track_version));
    ticket(&issue(&fixture, &pane, alias, &alias_version));

    let refuse = |file_id, version, code| {
        let before = ticket_trace(&fixture).len();
        let target = json!({"pane_id":pane,"file_id":file_id});
        let probed = fixture.request("pane.file.stat", target.clone());
        assert_eq!(probed["error"]["code"], code, "{probed}");
        assert_eq!(issue(&fixture, &pane, file_id, version), probed);
        assert_eq!(fixture.request("pane.file.open", target), probed);
        assert_eq!(chunk(&fixture, &pane, file_id, version), probed);

        let events = ticket_trace(&fixture);
        let events = &events[before..];
        assert_eq!(events.len(), 4);
        let reason = |mut event: Value| {
            let event_fields = event.as_object_mut().unwrap();
            event_fields.remove("ts");
            event_fields.remove("event");
            event
        };
        for (event, kind) in events.iter().zip(["open", "ticket", "open", "export"]) {
            assert_eq!(event["event"], kind);
            assert_eq!(event["outcome"], code);
            assert_eq!(reason(event.clone()), reason(events[0].clone()));
        }
        assert_eq!(http(&fixture, "GET", path(&control), "").body, MP3);
    };

    fs::rename(&parent, fixture.home.join("previous-tracks")).unwrap();
    refuse(id, &track_version, "file_gone");
    let files = fixture.request("pane.files", json!({"pane_id":pane}));
    assert!(files["result"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| { file["id"] == *id && file["gone"] == true }));

    std::os::unix::fs::symlink(&secret, &parent).unwrap();
    refuse(id, &track_version, "file_refused");
    let alias_path = fixture.home.join("alias.bin");
    fs::remove_file(&alias_path).unwrap();
    std::os::unix::fs::symlink(secret.join("track.bin"), &alias_path).unwrap();
    refuse(alias, &alias_version, "file_refused");
    let files = fixture.request("pane.files", json!({"pane_id":pane}));
    assert_eq!(files["result"]["files"], json!([]));

    let closed = fixture.request("pane.close", json!({"pane_id":pane}));
    assert_eq!(closed["result"]["type"], "ok");
    refuse(id, &track_version, "file_unknown");
}

#[test]
fn named_file_stat_open_and_tickets_share_versions_across_in_place_rewrites() {
    use std::os::unix::fs::MetadataExt as _;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let file = fixture.home.join("track.bin");
    fs::write(&file, MP3).unwrap();
    let inode = fs::metadata(&file).unwrap().ino();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let id = &marks["track.bin"];
    let target = json!({"pane_id":pane,"file_id":id});
    let probe_version = || {
        let reply = fixture.request("pane.file.stat", target.clone());
        assert_eq!(reply["result"]["type"], "pane_file_stat");
        reply["result"]["version"].as_str().unwrap().to_owned()
    };

    let first = probe_version();
    assert_eq!(first, file_version(&fixture, &pane, id));
    let old = ticket(&issue(&fixture, &pane, id, &first)).clone();
    assert_eq!(http(&fixture, "GET", path(&old), "").body, MP3);

    let updated = [MP3, b"rewritten"].concat();
    fs::write(&file, &updated).unwrap();
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
    let second = probe_version();
    assert_ne!(first, second);
    assert_eq!(second, file_version(&fixture, &pane, id));
    assert_eq!(
        issue(&fixture, &pane, id, &first)["error"]["code"],
        "file_changed"
    );
    let new = ticket(&issue(&fixture, &pane, id, &second)).clone();
    let stale = http(&fixture, "GET", path(&old), "");
    assert_eq!(stale.status, 404);
    assert!(stale.body.is_empty());
    assert_eq!(http(&fixture, "GET", path(&new), "").body, updated);

    fs::write(&file, "old\nnew text\n").unwrap();
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
    let third = probe_version();
    assert_ne!(third, second);
    let reply = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2,"place":{"from_byte":4}}),
    );
    assert_eq!(result(&reply)["file"]["version"], third);
    assert_eq!(result(&reply)["text"]["content"], "new text\n");
    assert_eq!(
        renew(&fixture, &pane, id, &new)["error"]["code"],
        "file_changed"
    );
}

pub(in super::super) fn path(ticket: &Value) -> &str {
    ticket["path"].as_str().unwrap()
}

pub(super) fn renew(fixture: &NamedFileServer, pane: &str, id: &str, ticket: &Value) -> Value {
    fixture.request(
        "pane.file.ticket",
        json!({"pane_id":pane,"file_id":id,"ticket":ticket["ticket"]}),
    )
}

pub(super) fn drop_ticket(fixture: &NamedFileServer, ticket: &Value) {
    let reply = fixture.request("pane.file.ticket.drop", json!({"ticket":ticket["ticket"]}));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
}

pub(super) fn connect_http(fixture: &NamedFileServer, request: &str) -> BufReader<TcpStream> {
    let peer = TcpStream::connect(fixture.server.as_ref().unwrap().ws_addr).unwrap();
    send_http_request(peer, request)
}

pub(super) fn send_http_request(mut peer: TcpStream, request: &str) -> BufReader<TcpStream> {
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.write_all(request.as_bytes()).unwrap();
    BufReader::new(peer)
}

pub(super) fn connect_with_receive_buffer(addr: SocketAddr, bytes: libc::c_int) -> TcpStream {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let SocketAddr::V4(addr) = addr else {
        panic!("the fixture must listen on IPv4");
    };
    // SAFETY: These constants select an IPv4 TCP socket. A successful call
    // returns a new descriptor owned by this function.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_TCP) };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: The successful socket call returned this owned descriptor.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: The descriptor is open and F_SETFD takes an integer flags argument.
    let result = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    set_receive_buffer(&socket, bytes);

    // SAFETY: The address consists of integer fields and permits zero padding.
    let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let length = std::mem::size_of_val(&address) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sin_len = length as u8;
    }
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address.sin_port = addr.port().to_be();
    address.sin_addr.s_addr = u32::from_ne_bytes(addr.ip().octets());
    // SAFETY: The open socket and the initialized address are both IPv4.
    let result = unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), length) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    TcpStream::from(socket)
}

pub(super) fn response_head(
    peer: &mut BufReader<TcpStream>,
) -> (u16, std::collections::BTreeMap<String, String>) {
    let mut peer = PeerReader::new(peer, Instant::now() + PEER_DRAIN_TIMEOUT);
    let mut read_line = |line: &mut String| {
        line.clear();
        peer.read_line(line)
            .expect("waiting for HTTP response headers");
        assert!(
            line.ends_with("\r\n"),
            "waiting for HTTP response headers: incomplete line"
        );
    };
    let mut line = String::new();
    read_line(&mut line);
    let status = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("missing HTTP status in {line:?}"))
        .parse()
        .unwrap();
    let mut headers = std::collections::BTreeMap::new();
    loop {
        read_line(&mut line);
        if line == "\r\n" {
            return (status, headers);
        }
        let (name, value) = line.split_once(':').unwrap();
        assert!(headers
            .insert(name.to_ascii_lowercase(), value.trim().into())
            .is_none());
    }
}

pub(super) struct HttpReply {
    pub(super) status: u16,
    pub(super) headers: std::collections::BTreeMap<String, String>,
    pub(super) body: Vec<u8>,
}

pub(super) fn http(
    fixture: &NamedFileServer,
    method: &str,
    path: &str,
    headers: &str,
) -> HttpReply {
    http_reply(connect_http(
        fixture,
        &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n"),
    ))
}

pub(super) fn http_reply(mut peer: BufReader<TcpStream>) -> HttpReply {
    let (status, headers) = response_head(&mut peer);
    let mut body = Vec::new();
    PeerReader::new(&mut peer, Instant::now() + PEER_DRAIN_TIMEOUT)
        .drain(&mut body)
        .ended("HTTP response body");
    HttpReply {
        status,
        headers,
        body,
    }
}

fn assert_not_found(fixture: &NamedFileServer, refused: &str, control: &Value) {
    let response = http(fixture, "GET", refused, "");
    assert_eq!(response.status, 404);
    assert_eq!(response.body, b"");
    assert_eq!(response.headers["content-length"], "0");
    assert_eq!(response.headers["connection"], "close");
    assert_eq!(response.headers.len(), 2);
    let allowed = http(fixture, "GET", path(control), "");
    assert_eq!(allowed.status, 200);
    assert_eq!(allowed.body, MP3);
}

#[test]
fn named_file_ticket_answers_single_ranges_and_head_on_the_socket_listener() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let id = &marks["track.bin"];
    let version = file_version(&fixture, &pane, id);
    let issued = issue(&fixture, &pane, id, &version);
    answers_ranges(&fixture, path(ticket(&issued)), MP3, "audio/mpeg");
}

/// Every range a player asks for, of a ticket for a file with these bytes.
pub(in super::super) fn answers_ranges(
    fixture: &NamedFileServer,
    path: &str,
    file: &[u8],
    media_type: &str,
) {
    let size = file.len();
    let last = size - 1;
    let suffix = size - 3;
    for (method, range, status, content_range, body) in [
        ("GET", "", 200, None, file),
        (
            "GET",
            "Range: bytes=1-4\r\n",
            206,
            Some((1, 4)),
            &file[1..=4],
        ),
        (
            "GET",
            "rAnGe: bytes=7-\r\n",
            206,
            Some((7, last)),
            &file[7..],
        ),
        (
            "GET",
            "Range: bytes=-3\r\n",
            206,
            Some((suffix, last)),
            &file[suffix..],
        ),
        (
            "GET",
            &format!("Range: bytes=8-{}\r\n", size + 9999),
            206,
            Some((8, last)),
            &file[8..],
        ),
        ("GET", "Range: bytes=0-1,5-6\r\n", 200, None, file),
        (
            "GET",
            "Range: bytes=0-1\r\nRange: bytes=5-6\r\n",
            200,
            None,
            file,
        ),
        ("HEAD", "", 200, None, file),
        (
            "HEAD",
            "Range: bytes=1-4\r\n",
            206,
            Some((1, 4)),
            &file[1..=4],
        ),
    ] {
        let response = http(fixture, method, path, range);
        assert_eq!(response.status, status, "{method} {range}");
        assert_eq!(response.body, if method == "HEAD" { &[] } else { body });
        assert_eq!(
            response.headers.get("content-range").cloned(),
            content_range.map(|(start, end)| format!("bytes {start}-{end}/{size}"))
        );
        assert_eq!(response.headers["content-length"], body.len().to_string());
        assert_eq!(response.headers["accept-ranges"], "bytes");
        assert_eq!(response.headers["content-type"], media_type);
        assert_eq!(response.headers["cache-control"], "no-store");
        assert_eq!(response.headers["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers["content-security-policy"],
            "sandbox; default-src 'none'"
        );
        assert_eq!(
            response.headers["cross-origin-resource-policy"],
            "cross-origin"
        );
        assert_eq!(response.headers["connection"], "close");
        assert!(!response.headers.contains_key("access-control-allow-origin"));
    }
    for range in [
        format!("bytes={size}-"),
        format!("bytes={}-{}", size + 1, size + 2),
        "bytes=999999999999999999999-".into(),
    ] {
        let response = http(fixture, "GET", path, &format!("Range: {range}\r\n"));
        assert_eq!(response.status, 416);
        assert_eq!(response.headers["content-range"], format!("bytes */{size}"));
        assert!(response.body.is_empty());
    }
    for method in ["POST", "OPTIONS"] {
        let response = http(fixture, method, path, "Origin: https://example.org\r\n");
        assert_eq!(response.status, 405);
        assert!(response.body.is_empty());
        assert!(!response.headers.contains_key("access-control-allow-origin"));
    }
    let response = http(
        fixture,
        "GET",
        &format!("{path}?token=invalid"),
        "Authorization: Bearer invalid\r\n",
    );
    assert_eq!(response.status, 200);
    assert_eq!(response.body, file);
}

#[test]
fn named_file_ticket_issues_only_for_audio_video_and_images() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let png = images::png(1, 1, [50, 80, 130]);
    let allowed: &[(&str, &[u8], &str)] = &[
        ("track.bin", MP3, "audio/mpeg"),
        ("clip.bin", MP4, "video/mp4"),
        ("picture.bin", &png, "image/png"),
        (
            "webp.bin",
            include_bytes!("fixtures/lossless.webp"),
            "image/webp",
        ),
        ("avif.bin", b"\0\0\0\x14ftypavif\0\0\0\0avif", "image/avif"),
    ];
    let refused: &[(&str, &[u8])] = &[
        ("notes.txt", b"text"),
        ("document.pdf", b"%PDF-1.7\n"),
        ("unknown.bin", b"\0\x01\0"),
    ];
    let mut names = Vec::new();
    for (name, bytes) in allowed
        .iter()
        .map(|(name, bytes, _)| (name, bytes))
        .chain(refused.iter().map(|(name, bytes)| (name, bytes)))
    {
        fs::write(fixture.home.join(name), bytes).unwrap();
        names.push(*name);
    }
    let marks = listed(&fixture, &pane, &names);
    for (name, bytes, media_type) in allowed {
        let ticket = issued_for(&fixture, &pane, &marks[*name]);
        let reply = http(&fixture, "GET", path(&ticket), "");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.headers["content-type"], *media_type);
        assert_eq!(reply.body, *bytes);
    }
    for (name, _) in refused {
        let id = &marks[*name];
        let version = file_version(&fixture, &pane, id);
        assert_eq!(
            issue(&fixture, &pane, id, &version)["error"]["code"],
            "ticket_refused"
        );
    }
    assert_eq!(
        issue(&fixture, &pane, &marks["track.bin"], "v_old")["error"]["code"],
        "file_changed"
    );
}

#[test]
fn named_file_ticket_renewal_keeps_address_and_outlives_original_expiry() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let clock = base.join("clock");
    fs::write(&clock, "1000000").unwrap();
    let fixture = NamedFileServer::start_with(
        base,
        "",
        &[("HERDR_TEST_NAMED_FILE_CLOCK", clock.to_str().unwrap())],
    );
    let pane = fixture.pane();
    for name in ["stable.bin", "expired.bin"] {
        fs::write(fixture.home.join(name), MP3).unwrap();
    }
    let marks = listed(&fixture, &pane, &["stable.bin", "expired.bin"]);
    let stable = issued_for(&fixture, &pane, &marks["stable.bin"]);
    let expired = issued_for(&fixture, &pane, &marks["expired.bin"]);
    assert_eq!(stable["expires_ms"], 1600000);
    assert_eq!(expired["expires_ms"], 1600000);
    assert_eq!(http(&fixture, "GET", path(&expired), "").status, 200);

    fs::write(&clock, "1450000").unwrap();
    let renewed = renew(&fixture, &pane, &marks["stable.bin"], &stable);
    let renewed = ticket(&renewed);
    assert_eq!(renewed["ticket"], stable["ticket"]);
    assert_eq!(renewed["path"], stable["path"]);
    assert_eq!(renewed["expires_ms"], 2050000);

    fs::write(&clock, "1600000").unwrap();
    assert_not_found(&fixture, path(&expired), &stable);
    assert_eq!(
        renew(&fixture, &pane, &marks["expired.bin"], &expired)["error"]["code"],
        "ticket_unknown"
    );
    assert_eq!(
        renew(&fixture, &pane, &marks["expired.bin"], &stable)["error"]["code"],
        "ticket_unknown"
    );
    assert_not_found(&fixture, &format!("{}-other", path(&stable)), &stable);

    let dropped = issued_for(&fixture, &pane, &marks["expired.bin"]);
    assert_eq!(http(&fixture, "GET", path(&dropped), "").status, 200);
    drop_ticket(&fixture, &dropped);
    drop_ticket(&fixture, &dropped);
    assert_not_found(&fixture, path(&dropped), &stable);
    assert_eq!(
        renew(&fixture, &pane, &marks["expired.bin"], &dropped)["error"]["code"],
        "ticket_unknown"
    );
}

#[test]
fn named_file_ticket_evicts_the_oldest_of_sixty_four_live_tickets() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let id = &marks["track.bin"];
    let version = file_version(&fixture, &pane, id);
    let issue_one = || ticket(&issue(&fixture, &pane, id, &version)).clone();
    let mut issued = Vec::new();
    for _ in 0..64 {
        let next = issue_one();
        assert!(!issued
            .iter()
            .any(|other: &Value| other["ticket"] == next["ticket"]));
        issued.push(next);
    }
    assert_eq!(http(&fixture, "GET", path(&issued[0]), "").status, 200);
    assert_eq!(
        renew(&fixture, &pane, id, &issued[0])["result"]["ticket"],
        issued[0]["ticket"]
    );
    let newest = issue_one();
    assert_not_found(&fixture, path(&issued[0]), &newest);
    for live in &issued[1..] {
        assert_eq!(http(&fixture, "HEAD", path(live), "").status, 200);
    }
}

#[test]
fn named_file_ticket_reads_rejudge_secrets_changes_and_pane_lifetime() {
    use std::os::unix::fs::{symlink, MetadataExt};

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let control_pane = fixture.pane();
    for name in ["stable.bin", "gone.bin", "changed.bin", "blocked.bin"] {
        fs::write(fixture.home.join(name), MP3).unwrap();
    }
    let allowed_dir = fixture.home.join("allowed");
    fs::create_dir(&allowed_dir).unwrap();
    fs::write(allowed_dir.join("track.bin"), MP3).unwrap();
    let alias = fixture.home.join("alias.bin");
    symlink(allowed_dir.join("track.bin"), &alias).unwrap();
    let names = ["gone.bin", "changed.bin", "blocked.bin", "alias.bin"];
    let marks = listed(&fixture, &pane, &names);
    let tickets: Vec<_> = names
        .iter()
        .map(|name| issued_for(&fixture, &pane, &marks[*name]))
        .collect();
    let control_marks = listed(&fixture, &control_pane, &["stable.bin"]);
    let control = issued_for(&fixture, &control_pane, &control_marks["stable.bin"]);
    for ticket in &tickets {
        assert_eq!(http(&fixture, "GET", path(ticket), "").body, MP3);
    }
    assert_not_found(&fixture, "/file/t_not_issued", &control);
    fs::remove_file(fixture.home.join("gone.bin")).unwrap();
    assert_not_found(&fixture, path(&tickets[0]), &control);
    fs::write(fixture.home.join("changed.bin"), b"ID3different file size").unwrap();
    assert_not_found(&fixture, path(&tickets[1]), &control);
    assert_eq!(
        renew(&fixture, &pane, &marks["changed.bin"], &tickets[1])["error"]["code"],
        "file_changed"
    );

    fixture.reload("extra_secrets = ['blocked.bin']\n");
    assert_not_found(&fixture, path(&tickets[2]), &control);
    assert_eq!(
        renew(&fixture, &pane, &marks["blocked.bin"], &tickets[2])["error"]["code"],
        "file_refused"
    );

    let before = fs::metadata(&alias).unwrap();
    let secret_dir = fixture.home.join(".ssh");
    fs::rename(&allowed_dir, &secret_dir).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(secret_dir.join("track.bin"), &alias).unwrap();
    let after = fs::metadata(&alias).unwrap();
    let version_facts = |m: fs::Metadata| (m.dev(), m.ino(), m.size(), m.ctime(), m.ctime_nsec());
    assert_eq!(version_facts(before), version_facts(after));
    assert_not_found(&fixture, path(&tickets[3]), &control);

    fixture.reload("");
    assert_eq!(http(&fixture, "GET", path(&tickets[2]), "").status, 200);
    let closed = fixture.request("pane.close", json!({"pane_id":pane}));
    assert_eq!(closed["result"]["type"], "ok", "{closed}");
    assert_not_found(&fixture, path(&tickets[2]), &control);
}

const LARGE_BYTES: u64 = 65 * 1024 * 1024;

fn large_track(fixture: &NamedFileServer) -> (String, String, String, Value) {
    let pane = fixture.pane();
    let mut file = fs::File::create(fixture.home.join("large.bin")).unwrap();
    file.write_all(MP3).unwrap();
    file.set_len(LARGE_BYTES).unwrap();
    file.seek(SeekFrom::End(-4)).unwrap();
    file.write_all(b"last").unwrap();
    drop(file);
    let marks = listed(fixture, &pane, &["large.bin", "small.txt"]);
    let version = file_version(fixture, &pane, &marks["large.bin"]);
    let reply = issue(fixture, &pane, &marks["large.bin"], &version);
    (
        pane,
        marks["large.bin"].clone(),
        marks["small.txt"].clone(),
        ticket(&reply).clone(),
    )
}

fn chunk(fixture: &NamedFileServer, pane: &str, id: &str, version: &str) -> Value {
    fixture.request(
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":id,"version":version,"offset":0}),
    )
}

#[test]
fn named_file_ticket_streams_files_over_the_chunk_export_ceiling() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("small.txt"), b"fixture").unwrap();
    let (pane, id, _, ticket) = large_track(&fixture);
    let version = file_version(&fixture, &pane, &id);
    assert_eq!(
        chunk(&fixture, &pane, &id, &version)["error"]["code"],
        "file_too_large"
    );

    let response = http(&fixture, "GET", path(&ticket), "Range: bytes=-4\r\n");
    assert_eq!(response.status, 206);
    assert_eq!(
        response.headers["content-range"],
        format!(
            "bytes {}-{}/{LARGE_BYTES}",
            LARGE_BYTES - 4,
            LARGE_BYTES - 1
        )
    );
    assert_eq!(response.body, b"last");
    let mut peer = connect_http(
        &fixture,
        &format!("GET {} HTTP/1.1\r\nHost: localhost\r\n\r\n", path(&ticket)),
    );
    let (status, headers) = response_head(&mut peer);
    assert_eq!(status, 200);
    assert_eq!(headers["content-length"], LARGE_BYTES.to_string());
    let mut peer = PeerReader::new(&mut peer, Instant::now() + PEER_DRAIN_TIMEOUT);
    let mut prefix = [0; MP3.len()];
    peer.read_exact(&mut prefix).unwrap();
    assert_eq!(prefix, MP3);
    let middle = std::io::copy(
        &mut (&mut peer).take(LARGE_BYTES - MP3.len() as u64 - 4),
        &mut std::io::sink(),
    )
    .unwrap();
    assert_eq!(middle, LARGE_BYTES - MP3.len() as u64 - 4);
    let mut suffix = Vec::new();
    peer.drain(&mut suffix).ended("large file response suffix");
    assert_eq!(suffix, b"last");
}

pub(super) const STALL_BYTES: u64 = 16 * 1024 * 1024;

#[test]
fn named_file_ticket_keeps_streaming_to_a_slow_reader() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_WRITE_TIMEOUT_MS", "2000")],
    );
    let pane = fixture.pane();
    let mut track = MP3.to_vec();
    track.extend((MP3.len()..32 * 1024 * 1024).map(|index| ((index / 251) ^ index) as u8));
    fs::write(fixture.home.join("track.bin"), &track).unwrap();
    let start = 4096;
    let end = track.len() - 1;
    let expected = &track[start..=end];
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let issued = issued_for(&fixture, &pane, &marks["track.bin"]);
    // An ordinary loopback receive buffer can autotune to megabytes and reopen
    // its window too rarely to distinguish a slow reader from a stopped one.
    // Set the buffer before connecting so the window reopens in small steps.
    let stream = connect_with_receive_buffer(fixture.server.as_ref().unwrap().ws_addr, 262_144);
    let mut peer = send_http_request(
        stream,
        &format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\nRange: bytes={start}-{end}\r\n\r\n",
            path(&issued)
        ),
    );
    let (status, headers) = response_head(&mut peer);
    assert_eq!(status, 206);
    assert_eq!(
        headers["content-range"],
        format!("bytes {start}-{end}/{}", track.len())
    );
    assert_eq!(headers["content-length"], expected.len().to_string());

    // Keep the writer under backpressure for five stall timeouts.
    let mut peer = PeerReader::new(&mut peer, Instant::now() + Duration::from_secs(30));
    let mut body = Vec::with_capacity(expected.len());
    let mut sample = [0; 64 * 1024];
    for _ in 0..200 {
        thread::sleep(Duration::from_millis(50));
        if let Err(error) = peer.read_exact(&mut sample) {
            panic!(
                "the stream closed after {} paced bytes: {error}",
                body.len()
            );
        }
        body.extend_from_slice(&sample);
    }
    peer.drain(&mut body).ended("slow reader's range response");
    assert_eq!(body.len(), expected.len(), "the slow reader was cut off");
    assert!(body == expected, "the stream did not preserve byte order");
}

pub(super) fn park_eight_readers(
    fixture: &NamedFileServer,
    ticket: &Value,
) -> Vec<BufReader<TcpStream>> {
    let addr = fixture.server.as_ref().unwrap().ws_addr;
    let mut peers = Vec::new();
    for _ in 0..8 {
        // Negotiate the small receive window before connecting so the peer
        // can drain at loopback speed when it starts reading again.
        let mut peer = connect_with_receive_buffer(addr, 4096);
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            peer,
            "GET {} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-{}\r\n\r\n",
            path(ticket),
            STALL_BYTES - 1
        )
        .unwrap();
        // Consume the headers without taking any body bytes.
        let mut peer = BufReader::with_capacity(1, peer);
        let (status, headers) = response_head(&mut peer);
        assert_eq!(status, 206);
        assert_eq!(headers["content-length"], STALL_BYTES.to_string());
        peers.push(peer);
    }
    let ninth = http(fixture, "HEAD", path(ticket), "");
    assert_eq!(ninth.status, 503);
    assert_eq!(ninth.headers["retry-after"], "1");
    assert!(ninth.body.is_empty());
    peers
}

#[test]
fn named_file_ticket_eight_stalled_streams_leave_open_and_export_slots_free() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("small.txt"), b"fixture").unwrap();
    let (pane, _, small, ticket) = large_track(&fixture);
    let peers = park_eight_readers(&fixture, &ticket);
    let version = file_version(&fixture, &pane, &small);
    let exported = chunk(&fixture, &pane, &small, &version);
    assert_eq!(exported["result"]["type"], "pane_file_chunk", "{exported}");
    assert_eq!(exported["result"]["bytes_b64"], "Zml4dHVyZQ==");
    assert_eq!(http(&fixture, "HEAD", path(&ticket), "").status, 503);
    drop(peers);
}

#[test]
fn named_file_ticket_disconnects_a_peer_that_stops_taking_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_WRITE_TIMEOUT_MS", "1000")],
    );
    fs::write(fixture.home.join("small.txt"), b"fixture").unwrap();
    let (_, _, _, ticket) = large_track(&fixture);
    let peers = park_eight_readers(&fixture, &ticket);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Admission observes closure while the original clients still take
        // nothing. Trying to read EOF first would unblock the server writes.
        let probe = http(&fixture, "HEAD", path(&ticket), "");
        if probe.status == 200 {
            break;
        }
        assert_eq!(probe.status, 503);
        assert!(
            Instant::now() < deadline,
            "the server kept every stalled stream"
        );
    }
    let counts: Vec<_> = peers
        .into_iter()
        .enumerate()
        .map(|(index, mut peer)| {
            PeerReader::new(&mut peer, Instant::now() + PEER_DRAIN_TIMEOUT)
                .drain(std::io::sink())
                .closed(&format!("stalled HTTP peer {index}"))
        })
        .collect();
    assert!(
        counts.into_iter().any(|count| count < STALL_BYTES),
        "every response sent its full body"
    );
}

#[test]
fn named_file_ticket_trace_records_refusals_without_recording_ticket_secrets() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    fs::write(fixture.home.join("notes.txt"), b"text").unwrap();
    let marks = listed(&fixture, &pane, &["track.bin", "notes.txt"]);
    let mut client = Client::new(&fixture);
    let id = &marks["track.bin"];
    let version = file_version(&fixture, &pane, id);
    let issued = client.ws.request(&request(
        "pane.file.ticket",
        json!({"pane_id":pane,"file_id":id,"version":version}),
    ));
    let ticket = ticket(&issued);
    assert_eq!(
        renew(&fixture, &pane, id, ticket)["result"]["ticket"],
        ticket["ticket"]
    );
    let notes = &marks["notes.txt"];
    let version = file_version(&fixture, &pane, notes);
    assert_eq!(
        issue(&fixture, &pane, notes, &version)["error"]["code"],
        "ticket_refused"
    );
    assert_eq!(http(&fixture, "GET", path(ticket), "").status, 200);
    fs::remove_file(fixture.home.join("track.bin")).unwrap();
    assert_eq!(
        http(
            &fixture,
            "GET",
            path(ticket),
            "Authorization: Bearer unrelated\r\n"
        )
        .status,
        404
    );
    assert_eq!(
        renew(&fixture, &pane, id, ticket)["error"]["code"],
        "file_gone"
    );
    drop_ticket(&fixture, ticket);
    assert_eq!(http(&fixture, "GET", path(ticket), "").status, 404);
    assert_eq!(
        http(&fixture, "GET", "/file/t_never_issued", "").status,
        404
    );

    let server = fixture.server.as_ref().unwrap();
    let trace =
        fs::read_to_string(server_log_path(&server.config_home).with_file_name("named-files.log"))
            .unwrap();
    assert!(!trace.contains(ticket["ticket"].as_str().unwrap()));
    assert!(!trace.contains("t_never_issued"));
    assert!(!trace.contains("unrelated"));
    let events: Vec<Value> = trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|line: &Value| matches!(line["event"].as_str(), Some("ticket" | "read")))
        .collect();
    assert_eq!(events.len(), 4, "{events:?}");
    let shape: Vec<_> = events
        .iter()
        .map(|line| {
            (
                line["event"].as_str().unwrap(),
                line["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("ticket", "ok"),
            ("ticket", "ticket_refused"),
            ("read", "file_gone"),
            ("read", "ticket_unknown")
        ]
    );
    assert_eq!(events[0]["kind"], "audio");
    assert_eq!(events[0]["size"], MP3.len());
    assert_eq!(events[1]["kind"], "text");
    assert_eq!(events[2]["pane_id"], pane);
    for line in [&events[0], &events[2]] {
        assert_eq!(line["credential_id"], client.credential_id);
        assert_eq!(line["label"], "Fixture browser");
    }
    assert!(events[3]["peer"]
        .as_str()
        .unwrap()
        .parse::<SocketAddr>()
        .unwrap()
        .ip()
        .is_loopback());
    assert!(events[3].get("credential_id").is_none());
}

#[test]
fn named_file_ticket_listener_preserves_header_and_query_websocket_upgrades() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let addr = fixture.server.as_ref().unwrap().ws_addr;
    let ping = request("ping", json!({}));
    let mut header = WsClient::connect(addr, TEST_TOKEN);
    let reference = header.request(&ping);
    assert_eq!(reference["result"]["type"], "pong");
    assert_eq!(
        reference["result"]["capabilities"]["named_files"]["preview"],
        2
    );
    assert_eq!(
        reference["result"]["capabilities"]["named_files"]["ticket_ttl_ms"],
        600000
    );
    for path in ["/", "/other", "/file/t_upgrade"] {
        let upgrade = format!("ws://{addr}{path}?token={TEST_TOKEN}")
            .into_client_request()
            .unwrap();
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut query = WsClient {
            websocket: complete_client_handshake(upgrade, stream),
        };
        let pong = query.request(&ping);
        assert_eq!(pong["result"]["type"], "pong");
        assert_eq!(
            pong["result"]["capabilities"],
            reference["result"]["capabilities"]
        );
    }
    let mut plain = connect_http(&fixture, "GET /other HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(
        PeerReader::new(&mut plain, Instant::now() + PEER_DRAIN_TIMEOUT)
            .drain(std::io::sink())
            .ended("plain request without an upgrade"),
        0
    );
}

#[test]
fn named_file_preview_two_names_media_from_bytes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let png = images::png(1, 1, [50, 80, 130]);
    let mut large_iso_box = MP4.to_vec();
    large_iso_box.resize(9000, 0);
    large_iso_box[..4].copy_from_slice(&9000_u32.to_be_bytes());
    let wave = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\0";
    let files: &[(&str, &[u8], &str, &str, &str)] = &[
        (
            "one.bin",
            include_bytes!("fixtures/id3.mp3"),
            "other",
            "audio",
            "audio/mpeg",
        ),
        (
            "two.bin",
            include_bytes!("fixtures/audio.m4a"),
            "other",
            "audio",
            "audio/mp4",
        ),
        ("three.bin", wave, "other", "audio", "audio/wav"),
        (
            "four.bin",
            include_bytes!("fixtures/video.mp4"),
            "other",
            "video",
            "video/mp4",
        ),
        (
            "large-box.bin",
            &large_iso_box,
            "other",
            "video",
            "video/mp4",
        ),
        (
            "movie.bin",
            include_bytes!("fixtures/video.mov"),
            "other",
            "video",
            "video/quicktime",
        ),
        (
            "five.bin",
            include_bytes!("fixtures/video.webm"),
            "other",
            "video",
            "video/webm",
        ),
        (
            "audio.weba",
            include_bytes!("fixtures/audio.weba"),
            "other",
            "audio",
            "audio/webm",
        ),
        (
            "layer-three.bin",
            include_bytes!("fixtures/frame.mp3"),
            "other",
            "audio",
            "audio/mpeg",
        ),
        (
            "ogg.bin",
            include_bytes!("fixtures/audio.ogg"),
            "other",
            "audio",
            "audio/ogg",
        ),
        (
            "flac.bin",
            include_bytes!("fixtures/audio.flac"),
            "other",
            "audio",
            "audio/flac",
        ),
        (
            "aac.bin",
            include_bytes!("fixtures/audio.aac"),
            "other",
            "audio",
            "audio/aac",
        ),
        (
            "six.bin",
            include_bytes!("fixtures/blank.pdf"),
            "other",
            "pdf",
            "application/pdf",
        ),
        ("notes.txt", b"fixture\n", "text", "text", "text/plain"),
        ("picture.bin", &png, "image", "image", "image/png"),
    ];
    for (name, bytes, ..) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|row| row.0).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    for (name, _, old_kind, kind, media_type) in files {
        let base = json!({"pane_id":pane, "file_id":marks[*name]});
        let legacy = raw_reply(&mut ws, "pane.file.open", base.clone());
        let mut explicit = base.clone();
        explicit["preview"] = 1.into();
        assert_eq!(legacy, raw_reply(&mut ws, "pane.file.open", explicit));
        let old: Value = serde_json::from_str(&legacy).unwrap();
        assert_eq!(result(&old)["file"]["kind"], *old_kind, "{name}");
        let mut requested = base;
        requested["preview"] = 2.into();
        let level_two = raw_reply(&mut ws, "pane.file.open", requested);
        if old_kind == kind && *kind != "image" {
            assert_eq!(legacy, level_two, "{name}");
        }
        let reply: Value = serde_json::from_str(&level_two).unwrap();
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], *kind, "{name}");
        assert_eq!(opened["file"]["media_type"], *media_type, "{name}");
        assert_eq!(opened["file"]["version"], result(&old)["file"]["version"]);
        if old_kind != kind {
            assert!(opened.get("text").is_none() && opened.get("image").is_none());
        }
        if matches!(*kind, "audio" | "video") {
            let issued = issue(
                &fixture,
                &pane,
                &marks[*name],
                opened["file"]["version"].as_str().unwrap(),
            );
            let response = http(&fixture, "HEAD", path(ticket(&issued)), "");
            assert_eq!(response.status, 200, "{name}");
            assert_eq!(response.headers["content-type"], *media_type, "{name}");
        }
    }
}

#[test]
fn named_file_ticket_reads_proxy_prefixes_and_absolute_targets() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let issued = issued_for(&fixture, &pane, &marks["track.bin"]);
    for target in [
        format!("/proxy/endpoint{}", path(&issued)),
        format!("http://localhost/proxy/endpoint{}", path(&issued)),
        format!("http://localhost{}", path(&issued)),
    ] {
        let reply = http(&fixture, "GET", &target, "");
        assert_eq!(reply.status, 200, "{target}");
        assert_eq!(reply.body, MP3);
    }
    for target in [
        format!("{}/extra", path(&issued)),
        "/proxy/file/t.invalid".into(),
    ] {
        let mut peer = connect_http(
            &fixture,
            &format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        );
        assert_eq!(
            PeerReader::new(&mut peer, Instant::now() + PEER_DRAIN_TIMEOUT)
                .drain(std::io::sink())
                .ended("request with an invalid target"),
            0
        );
    }
}

#[test]
fn named_file_upgrade_headers_alone_do_not_divert_file_requests() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let issued = issued_for(&fixture, &pane, &marks["track.bin"]);
    let upgrade = "Upgrade: websocket\r\nConnection: Upgrade\r\n";
    let key = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    assert_eq!(http(&fixture, "GET", path(&issued), upgrade).body, MP3);
    assert_eq!(http(&fixture, "GET", path(&issued), key).body, MP3);
    assert_eq!(
        http(
            &fixture,
            "OPTIONS",
            path(&issued),
            &format!("{upgrade}{key}")
        )
        .status,
        405
    );
    assert_eq!(
        http(&fixture, "POST", path(&issued), &format!("{upgrade}{key}")).status,
        405
    );
}

#[test]
fn named_file_router_and_handshake_share_one_deadline() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_WS_HANDSHAKE_TIMEOUT_MS", "700")],
    );
    let mut peer = TcpStream::connect(fixture.server.as_ref().unwrap().ws_addr).unwrap();
    peer.write_all(b"GET /file/t_example HTTP/1.1\r\nHost: local")
        .unwrap();
    let mut peer = BufReader::new(peer);
    assert_eq!(
        PeerReader::new(&mut peer, Instant::now() + Duration::from_millis(1150))
            .drain(std::io::sink())
            .ended("the router must close within one handshake budget"),
        0
    );
}

#[test]
fn named_file_disabling_invalidates_existing_tickets() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let id = &marks["track.bin"];
    let original = issued_for(&fixture, &pane, id);
    assert_eq!(http(&fixture, "GET", path(&original), "").body, MP3);
    fixture.reload("enabled = false");
    fixture.reload("enabled = true");
    let fresh = issued_for(&fixture, &pane, id);
    assert_not_found(&fixture, path(&original), &fresh);
    assert_eq!(
        renew(&fixture, &pane, id, &original)["error"]["code"],
        "ticket_unknown"
    );
}

#[test]
fn named_file_unix_only_server_refuses_tickets_but_previews_media() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with_listener(unique_test_dir(), "", &[], false);
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let id = &marks["track.bin"];
    let opened = fixture.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2}),
    );
    let file = &result(&opened)["file"];
    assert_eq!(file["kind"], "audio");
    let pong = fixture.request("ping", json!({}));
    let features = &pong["result"]["capabilities"]["named_files"];
    assert_eq!(features["preview"], 2);
    assert!(features.get("ticket_ttl_ms").is_none());
    assert_eq!(
        issue(&fixture, &pane, id, file["version"].as_str().unwrap())["error"]["code"],
        "ticket_refused"
    );
}

fn assert_rejected_media(files: &[(&str, &[u8], &str)]) {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("positive.bin"), MP3).unwrap();
    for (name, contents, _) in files {
        fs::write(fixture.home.join(name), contents).unwrap();
    }
    let mut names = vec!["positive.bin"];
    names.extend(files.iter().map(|(name, ..)| *name));
    let marks = listed(&fixture, &pane, &names);
    let positive = issued_for(&fixture, &pane, &marks["positive.bin"]);
    assert_eq!(http(&fixture, "GET", path(&positive), "").body, MP3);
    for (name, _, kind) in files {
        let id = &marks[*name];
        let reply = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2}),
        );
        let opened = result(&reply);
        assert_eq!(opened["file"]["kind"], *kind, "{name}");
        if *kind == "text" {
            assert!(opened["text"]["content"].is_string());
        }
        let response = issue(
            &fixture,
            &pane,
            id,
            opened["file"]["version"].as_str().unwrap(),
        );
        assert_eq!(response["error"]["code"], "ticket_refused", "{name}");
    }
}

#[test]
fn named_file_iso_media_requires_a_plausible_box() {
    assert_rejected_media(&[
        ("discussion.txt", b"The ftyp box is discussed here.", "text"),
        ("truncated.bin", b"\0\0\0\x18ftypisom", "other"),
        (
            "bad-brand.bin",
            b"\0\0\0\x10ftyp\0\x01\x02\x03\0\0\0\0",
            "other",
        ),
    ]);
}

#[test]
fn named_file_audio_requires_structurally_valid_headers() {
    assert_rejected_media(&[
        ("tag.txt", b"ID3 is a tag\n", "text"),
        ("ogg.txt", b"OggS header\n", "text"),
        ("ogg-flags.bin", b"OggS\0\x08", "other"),
        ("id3-version.bin", b"ID3\xff\0\0\0\0\0\0", "other"),
        ("id3-size.bin", b"ID3\x04\0\0\x80\0\0\0", "other"),
        ("mpeg.bin", b"\xff\xfb\x90", "other"),
        ("adts.bin", b"\xff\xf1\x50", "other"),
        ("mpeg-emphasis.bin", b"\xff\xfb\x90\x66", "other"),
        ("adts-flags.bin", b"\xff\xf1\x7c\x80", "other"),
    ]);
}

#[test]
fn named_file_audio_requires_two_matching_frames() {
    let mut single_mp3 = include_bytes!("fixtures/frame.mp3")[..72].to_vec();
    single_mp3.extend_from_slice(b"\xff\xe7\x18\xc4");
    let mut different_channel = include_bytes!("fixtures/audio.aac").to_vec();
    different_channel[14] ^= 0xc0;
    assert_rejected_media(&[
        ("layer-two.bin", b"\xff\xfd\x10\0", "other"),
        (
            "reserved-profile.bin",
            b"\xff\xf9\xd0\x80\x01\x1f\xfc\0",
            "other",
        ),
        ("utf16-prefix.txt", b"\xff\xfeH\0", "other"),
        ("utf16.txt", b"\xff\xfeH\0e\0l\0l\0o\0\n\0", "other"),
        ("mismatched-mpeg.bin", &single_mp3, "other"),
        ("mismatched-aac.bin", &different_channel, "other"),
        ("tag-only.bin", b"ID3\x04\0\0\0\0\0\0", "other"),
    ]);
}

fn tagged_audio(size: usize, frames: &[u8]) -> Vec<u8> {
    let mut bytes = b"ID3\x04\0\0\0\0\0\0".to_vec();
    for (index, field) in bytes[6..10].iter_mut().rev().enumerate() {
        *field = ((size >> (7 * index)) & 0x7f) as u8;
    }
    bytes.resize(bytes.len() + size, 0);
    bytes.extend_from_slice(frames);
    bytes
}

#[test]
fn named_file_audio_probes_frames_past_the_sniff_prefix() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    // Both tags end inside the sniffing budget. The second frame starts outside it.
    let mp3 = tagged_audio(8150, include_bytes!("fixtures/frame.mp3"));
    let aac = tagged_audio(8175, include_bytes!("fixtures/audio.aac"));
    let absent = tagged_audio(8150, &include_bytes!("fixtures/frame.mp3")[..72]);
    let long_tag = tagged_audio(128 * 1024, &[]);
    let files: &[(&str, &[u8], &str)] = &[
        (
            "tagged-mp3.bin",
            include_bytes!("fixtures/id3.mp3"),
            "audio/mpeg",
        ),
        (
            "raw-mp3.bin",
            include_bytes!("fixtures/frame.mp3"),
            "audio/mpeg",
        ),
        (
            "raw-aac.bin",
            include_bytes!("fixtures/audio.aac"),
            "audio/aac",
        ),
        ("offset-mp3.bin", &mp3, "audio/mpeg"),
        ("offset-aac.bin", &aac, "audio/aac"),
        ("long-tag.bin", &long_tag, "audio/mpeg"),
        ("no-second-frame.bin", &absent, "application/octet-stream"),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    let names: Vec<_> = files.iter().map(|(name, ..)| *name).collect();
    let marks = listed(&fixture, &pane, &names);
    for (name, bytes, media_type) in files {
        let id = &marks[*name];
        let opened = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2}),
        );
        let file = &result(&opened)["file"];
        assert_eq!(file["media_type"], *media_type, "{name}");
        let issued = issue(&fixture, &pane, id, file["version"].as_str().unwrap());
        if *name == "no-second-frame.bin" {
            assert_eq!(file["kind"], "other");
            assert_eq!(issued["error"]["code"], "ticket_refused");
        } else {
            assert_eq!(file["kind"], "audio");
            let response = http(&fixture, "GET", path(ticket(&issued)), "");
            assert_eq!(response.body, *bytes);
            assert_eq!(response.headers["content-type"], *media_type);
        }
    }
}

#[test]
fn named_file_media_signatures_leave_accepted_text_byte_identical() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let examples: &[(&str, &[u8])] = &[
        ("id3.txt", b"ID3 tags in MP3 files..."),
        ("ogg.txt", b"OggS ..."),
        ("flac.txt", b"fLaC ..."),
        ("wave.txt", b"RIFF vs WAVE..."),
        ("iso.txt", b"The ftyp box in MP4 files names brands."),
        // Every byte is UTF-8, even the fields that make this look like an
        // ID3 header. Classification must follow the existing text sniff.
        ("printable-tag.txt", b"ID3\x04\x01\x20\x20\x20\x20 prose"),
    ];
    for (name, contents) in examples {
        fs::write(fixture.home.join(name), contents).unwrap();
    }
    let names: Vec<_> = examples.iter().map(|(name, _)| *name).collect();
    let marks = listed(&fixture, &pane, &names);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    for name in names {
        let id = &marks[name];
        let mut params = json!({"pane_id":pane,"file_id":id,"preview":1});
        let legacy = raw_reply(&mut ws, "pane.file.open", params.clone());
        let reply: Value = serde_json::from_str(&legacy).unwrap();
        let file = &result(&reply)["file"];
        assert_eq!(file["kind"], "text", "{name}");
        params["preview"] = 2.into();
        assert_eq!(
            raw_reply(&mut ws, "pane.file.open", params),
            legacy,
            "{name}"
        );
        assert_eq!(
            issue(&fixture, &pane, id, file["version"].as_str().unwrap())["error"]["code"],
            "ticket_refused",
            "{name}"
        );
    }
}

#[test]
fn named_file_media_fragments_cannot_get_tickets() {
    assert_rejected_media(&[
        ("tag.bin", b"ID3\x04\0\0\0\0\0", "other"),
        ("page.bin", b"OggS\0\0", "other"),
        ("stream.bin", b"fLaC\0\0\0\x22", "other"),
        ("wave.bin", b"RIFF\x24\0\0\0WAVE", "other"),
        ("ebml-text.txt", b"\x1a\x45\xdf\xa3\x40", "text"),
        ("ebml.bin", b"\x1a\x45\xdf\xa3\x20\0", "other"),
        ("layer.bin", b"\xff\xfb\x90", "other"),
        ("aac.bin", b"\xff\xf1\x50\x80\0\xff", "other"),
        ("aac-crc.bin", b"\xff\xf0\x50\x80\x01\x3f\xfc", "other"),
        ("iso.bin", b"\0\0\0\x0cftypisom", "other"),
        ("png.bin", b"\x89PNG\r\n\x1a\n", "other"),
        ("jpeg.bin", b"\xff\xd8\xff", "other"),
        ("gif.txt", b"GIF89a", "text"),
        ("webp.bin", b"RIFF\x10\0\0\0WEBP", "other"),
    ]);
}

#[cfg(target_os = "linux")]
#[test]
fn named_file_websocket_handshake_survives_stop_and_continue() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let server = fixture.server.as_ref().unwrap();
    let pid = libc::pid_t::try_from(server.child.pid().unwrap()).unwrap();
    let mut peer = TcpStream::connect(server.ws_addr).unwrap();
    peer.write_all(b"GET / HTTP/1.1\r\nHost: local").unwrap();

    // Wait for Tungstenite's 4 KiB handshake read after the router has
    // replayed the request line. The router's buffered read is 8 KiB.
    assert!(
        support::wait_until(Duration::from_secs(4), Duration::from_millis(5), || {
            fs::read_dir(format!("/proc/{pid}/task"))
                .unwrap()
                .flatten()
                .any(|task| {
                    let path = task.path();
                    let name = fs::read_to_string(path.join("comm")).unwrap_or_default();
                    if name.trim_end() != "herdr-ws-conn" {
                        return false;
                    }
                    let call = fs::read_to_string(path.join("syscall")).unwrap_or_default();
                    let mut fields = call.split_whitespace();
                    let number = fields
                        .next()
                        .and_then(|number| number.parse::<libc::c_long>().ok());
                    (number == Some(libc::SYS_recvfrom) || number == Some(libc::SYS_read))
                        && fields.nth(2) == Some("0x1000")
                })
        }),
        "server never blocked in the WebSocket handshake read"
    );
    // SAFETY: This PID is the server child owned by the fixture.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let mut status = 0;
    loop {
        // SAFETY: The fixture owns this child and status points to writable storage.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) };
        if waited < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        assert_eq!(waited, pid);
        assert!(
            libc::WIFSTOPPED(status),
            "server exited before it could resume"
        );
        // SAFETY: waitpid confirmed that the child is stopped and still alive.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        break;
    }

    write!(peer, "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\r\n").unwrap();
    let mut peer = BufReader::with_capacity(1, peer);
    assert_eq!(response_head(&mut peer).0, 101);
    let mut socket = WsClient {
        websocket: WebSocket::from_raw_socket(
            ClientSocket {
                stream: peer.into_inner(),
                handshaking: false,
            },
            tungstenite::protocol::Role::Client,
            None,
        ),
    };
    assert_eq!(
        socket.request(&request("ping", json!({})))["result"]["type"],
        "pong"
    );
}

#[test]
fn named_file_request_drips_cannot_extend_the_handshake_deadline() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    let marks = listed(&fixture, &pane, &["track.bin"]);
    let issued = issued_for(&fixture, &pane, &marks["track.bin"]);
    let addr = fixture.server.as_ref().unwrap().ws_addr;
    let check_normal_clients = || {
        let mut socket = WsClient::connect(addr, TEST_TOKEN);
        assert_eq!(
            socket.request(&request("ping", json!({})))["result"]["type"],
            "pong"
        );
        assert_eq!(
            http(&fixture, "GET", path(&issued), "Range: bytes=1-4\r\n").body,
            MP3[1..=4]
        );
    };
    check_normal_clients();
    std::thread::scope(|scope| {
        for target in ["/", path(&issued)] {
            for ending in ["", "\r\nHost: local"] {
                scope.spawn(move || {
                    let mut peer = TcpStream::connect(addr).unwrap();
                    write!(peer, "GET {target} HTTP/1.1{ending}").unwrap();
                    let mut peer = BufReader::new(peer);
                    let started = Instant::now();
                    let deadline = started + Duration::from_secs(11);
                    loop {
                        let now = Instant::now();
                        assert!(
                            now < deadline,
                            "dripping peer outlived the handshake budget on {target}"
                        );
                        let mut reader =
                            PeerReader::new(&mut peer, deadline.min(now + Duration::from_secs(2)));
                        match reader.read(&mut [0; 1]) {
                            Ok(0) => break,
                            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => break,
                            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                            result => {
                                panic!("unexpected response from incomplete request: {result:?}")
                            }
                        }
                        assert!(
                            Instant::now() < deadline,
                            "dripping peer outlived the handshake budget"
                        );
                        if let Err(error) = peer.get_mut().write_all(b"x") {
                            assert!(matches!(
                                error.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            ));
                            break;
                        }
                    }
                    assert!(
                        started.elapsed() >= Duration::from_secs(8),
                        "dripping connection closed before its deadline"
                    );
                });
            }
        }
    });
    check_normal_clients();
}

#[test]
fn named_file_in_flight_range_ends_when_the_file_is_rewritten() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("small.txt"), MP3).unwrap();
    let (pane, _, small, issued) = large_track(&fixture);
    let control = issued_for(&fixture, &pane, &small);
    let mut peers = park_eight_readers(&fixture, &issued);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(fixture.home.join("large.bin"))
        .unwrap();
    file.seek(SeekFrom::Start(STALL_BYTES / 2)).unwrap();
    file.write_all(b"replacement").unwrap();
    file.set_len(LARGE_BYTES + 1).unwrap();
    drop(file);
    let bytes = PeerReader::new(
        &mut peers.pop().unwrap(),
        Instant::now() + PEER_DRAIN_TIMEOUT,
    )
    .drain(std::io::sink())
    .ended("rewritten file stream");
    assert!(
        bytes < STALL_BYTES,
        "the changed file still sent its entire range"
    );
    assert!(ticket_trace(&fixture)
        .iter()
        .any(|line| line["event"] == "read" && line["outcome"] == "file_changed"));
    drop(peers);
    assert_not_found(&fixture, path(&issued), &control);
}

#[test]
fn named_file_ticket_refusal_trace_uses_effective_svg_and_text_kinds() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("diagram.svg"), b"<svg/>").unwrap();
    fs::write(fixture.home.join("notes.txt"), b"fixture").unwrap();
    let marks = listed(&fixture, &pane, &["diagram.svg", "notes.txt"]);
    for (name, kind) in [("diagram.svg", "svg"), ("notes.txt", "text")] {
        let id = &marks[name];
        let reply = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2}),
        );
        let file = &result(&reply)["file"];
        assert_eq!(file["kind"], kind);
        assert_eq!(
            issue(&fixture, &pane, id, file["version"].as_str().unwrap())["error"]["code"],
            "ticket_refused"
        );
    }
    let lines = ticket_trace(&fixture);
    let kinds: Vec<_> = lines
        .iter()
        .filter(|line| line["event"] == "ticket")
        .map(|line| line["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["svg", "text"]);
}

fn ticket_trace(fixture: &NamedFileServer) -> Vec<Value> {
    let server = fixture.server.as_ref().unwrap();
    fs::read_to_string(server_log_path(&server.config_home).with_file_name("named-files.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn named_file_dropping_a_ticket_cuts_an_in_flight_read() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("small.txt"), MP3).unwrap();
    let (pane, _, small, issued) = large_track(&fixture);
    let mut peers = park_eight_readers(&fixture, &issued);
    drop_ticket(&fixture, &issued);
    let bytes = PeerReader::new(
        &mut peers.pop().unwrap(),
        Instant::now() + PEER_DRAIN_TIMEOUT,
    )
    .drain(std::io::sink())
    .ended("revoked stream");
    assert!(bytes < STALL_BYTES, "a revoked stream sent {bytes} bytes");
    drop(peers);
    let control = issued_for(&fixture, &pane, &small);
    assert_not_found(&fixture, path(&issued), &control);
}

#[test]
fn named_file_renewal_extends_in_flight_reads_until_the_new_deadline() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let clock = base.join("clock");
    fs::write(&clock, "1000000").unwrap();
    let fixture = NamedFileServer::start_with(
        base,
        "",
        &[("HERDR_TEST_NAMED_FILE_CLOCK", clock.to_str().unwrap())],
    );
    fs::write(fixture.home.join("small.txt"), MP3).unwrap();
    let (pane, id, _, issued) = large_track(&fixture);
    let mut peers = park_eight_readers(&fixture, &issued);
    fs::write(&clock, "1450000").unwrap();
    let renewed = renew(&fixture, &pane, &id, &issued);
    assert_eq!(ticket(&renewed)["ticket"], issued["ticket"]);
    fs::write(&clock, "1600000").unwrap();
    let read = PeerReader::new(
        &mut peers.pop().unwrap(),
        Instant::now() + PEER_DRAIN_TIMEOUT,
    )
    .drain(std::io::sink())
    .ended("renewed response");
    assert_eq!(read, STALL_BYTES);
    fs::write(&clock, "2050000").unwrap();
    let read = PeerReader::new(
        &mut peers.pop().unwrap(),
        Instant::now() + PEER_DRAIN_TIMEOUT,
    )
    .drain(std::io::sink())
    .ended("expired stream");
    assert!(read < STALL_BYTES);
}

#[test]
fn named_file_ninth_read_is_refused_before_file_judgement() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("small.txt"), MP3).unwrap();
    let (pane, _, small, issued) = large_track(&fixture);
    let gone = issued_for(&fixture, &pane, &small);
    assert_eq!(http(&fixture, "HEAD", path(&gone), "").status, 200);
    let peers = park_eight_readers(&fixture, &issued);
    fs::remove_file(fixture.home.join("small.txt")).unwrap();
    let ninth = http(&fixture, "HEAD", path(&gone), "");
    assert_eq!(
        ninth.status, 503,
        "disk judgement would discover the deleted file"
    );
    assert_eq!(ninth.headers["retry-after"], "1");
    assert!(!ticket_trace(&fixture)
        .iter()
        .any(|line| line["event"] == "read"));
    drop(peers);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match http(&fixture, "HEAD", path(&gone), "").status {
            404 => break,
            503 => assert!(Instant::now() < deadline),
            other => panic!("unexpected HTTP status {other}"),
        }
    }
    assert!(ticket_trace(&fixture)
        .iter()
        .any(|line| line["event"] == "read" && line["outcome"] == "file_gone"));
}

#[test]
fn named_file_partial_send_does_not_double_the_stall_budget() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_WRITE_TIMEOUT_MS", "1000")],
    );
    fs::write(fixture.home.join("small.txt"), b"fixture").unwrap();
    let (_, _, _, issued) = large_track(&fixture);
    let start = Instant::now();
    let _peers = park_eight_readers(&fixture, &issued);
    loop {
        let status = http(&fixture, "HEAD", path(&issued), "").status;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1650),
            "write stalled for {elapsed:?}"
        );
        if status == 200 {
            break;
        }
        assert_eq!(status, 503);
    }
}

#[test]
fn named_file_cancelled_ranges_do_not_warn() {
    use std::os::fd::AsRawFd;

    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("small.txt"), b"fixture").unwrap();
    let (_, _, _, issued) = large_track(&fixture);
    let peers = park_eight_readers(&fixture, &issued);
    for peer in peers {
        let reset = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the descriptor is open and the option points at a linger value.
        let result = unsafe {
            libc::setsockopt(
                peer.get_ref().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const reset).cast(),
                std::mem::size_of_val(&reset) as libc::socklen_t,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        drop(peer);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = http(&fixture, "GET", path(&issued), "Range: bytes=0-9\r\n");
        if reply.status == 206 {
            assert_eq!(reply.body, MP3[..10]);
            break;
        }
        assert_eq!(reply.status, 503);
        assert!(Instant::now() < deadline);
    }
    let log = fs::read_to_string(server_log_path(
        &fixture.server.as_ref().unwrap().config_home,
    ))
    .unwrap();
    assert!(!log.contains("websocket api connection failed"), "{log}");
}
