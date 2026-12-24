//! Tickets for entries, and the ranged reads they allow.

use super::super::super::tickets::*;
use super::*;

/// A track of `size` bytes, none of which stands in for its neighbours.
fn track(size: usize) -> Vec<u8> {
    let mut track = MP3.to_vec();
    track.extend((MP3.len()..size).map(|index| ((index / 251) ^ index) as u8));
    track
}

impl Opened<'_> {
    fn ticket(&self) -> Value {
        ticket(&self.call("pane.file.ticket", json!({}))).clone()
    }

    fn renew(&self, issued: &Value) -> Value {
        let id = self.id.as_str().unwrap();
        renew(self.fixture, &self.pane, id, issued)
    }
}

/// Ask for a range, whose reply `http_reply` waits for.
fn ask(fixture: &NamedFileServer, issued: &Value, range: &str) -> BufReader<TcpStream> {
    let path = path(issued);
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nRange: bytes={range}\r\n\r\n");
    connect_http(fixture, &request)
}

fn get(fixture: &NamedFileServer, issued: &Value, range: &str) -> HttpReply {
    http_reply(ask(fixture, issued, range))
}

/// A short read through a ticket for a track, which has to give its bytes.
fn plays(fixture: &NamedFileServer, issued: &Value) {
    let reply = get(fixture, issued, "1-4");
    assert_eq!((reply.status, &reply.body[..]), (206, &MP3[1..=4]));
}

fn not_found(fixture: &NamedFileServer, issued: &Value) {
    let reply = get(fixture, issued, "1-4");
    assert_eq!((reply.status, reply.body.len()), (404, 0));
    assert_eq!(reply.headers.len(), 2);
}

fn with_env(env: &[(&str, &str)]) -> NamedFileServer {
    NamedFileServer::start_with(unique_test_dir(), "", env)
}

#[test]
fn named_file_ticket_reads_the_media_in_a_compressed_single() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let media = Archive::new(&fixture, "track.mp3.gz", &fixtures::gzip(MP3));
    let open = media.by_id(media.id.clone().into()).open();
    assert_eq!(open["result"]["file"]["kind"], "archive", "{open}");
    let single = &open["result"]["single"];
    assert_eq!(single["name"], "track.mp3", "{open}");
    assert_eq!(single.get("size"), None, "{open}");
    let issued = media.by_id(single["id"].clone()).ticket();
    plays(&fixture, &issued);

    let text = Archive::new(&fixture, "notes.txt.gz", &fixtures::gzip(b"some notes"));
    let open = text.by_id(text.id.clone().into()).open();
    let single = &open["result"]["single"];
    assert_eq!(single["name"], "notes.txt", "{open}");
    let reply = text
        .by_id(single["id"].clone())
        .call("pane.file.ticket", json!({}));
    assert_eq!(code(&reply), "ticket_refused", "{reply}");
}

#[test]
fn named_file_entry_ticket_reads_like_a_files() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let picture = png(9, 9, [50, 80, 130]);
    let long = track(2 * MIB);
    // Their names say nothing, or something else.
    let media: [(&str, &[u8], &str); 6] = [
        ("track.bin", MP3, "audio/mpeg"),
        ("long.txt", &long, "audio/mpeg"),
        (
            "clip.mp3",
            include_bytes!("../fixtures/video.mp4"),
            "video/mp4",
        ),
        ("picture.webp", &picture, "image/png"),
        (
            "webp.bin",
            include_bytes!("../fixtures/lossless.webp"),
            "image/webp",
        ),
        (
            "avif.bin",
            include_bytes!("../fixtures/tiled.avif"),
            "image/avif",
        ),
    ];
    let inner = zip(&[("a.txt", Some(b"abc"))]);
    let others: [(&str, &[u8]); 5] = [
        ("notes.mp3", b"text"),
        ("page.mp4", include_bytes!("../fixtures/blank.pdf")),
        ("drawing.png", b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
        ("inner.zip", &inner),
        ("unknown.wav", b"\0\x01\0"),
    ];
    let contents: Vec<Content<'_>> = media
        .iter()
        .map(|(name, bytes, _)| (*name, Some(*bytes)))
        .chain(others.iter().map(|(name, bytes)| (*name, Some(*bytes))))
        .collect();
    for (name, bytes) in every_container(&contents) {
        let archive = Archive::new(&fixture, name, &bytes);
        for (entry, bytes, media_type) in media {
            let issued = archive.at(entry).ticket();
            answers_ranges(&fixture, path(&issued), bytes, media_type);
        }
        for (entry, _) in others {
            let file = archive.at(entry);
            // Its size alone says that it can be exported.
            let opened = file.open()["result"]["file"].clone();
            assert_eq!(opened["exportable"], true, "{name} {entry}: {opened}");
            let reply = file.call("pane.file.ticket", json!({}));
            assert_eq!(code(&reply), "ticket_refused", "{name} {entry}");
        }
    }
}

#[test]
fn named_file_entry_ticket_is_renewed_and_dropped_like_a_files() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let clock = base.join("clock");
    fs::write(&clock, "1000000").unwrap();
    let env = [("HERDR_TEST_NAMED_FILE_CLOCK", clock.to_str().unwrap())];
    let fixture = NamedFileServer::start_with(base, "", &env);
    let contents: &[Content<'_>] = &[("a.bin", Some(MP3)), ("b.bin", Some(MP3))];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let [a, b] = ["a.bin", "b.bin"].map(|name| archive.at(name));
    let [renewed, expired, dropped] = [a.ticket(), b.ticket(), a.ticket()];
    assert_eq!(renewed["expires_ms"], 1_600_000);

    fs::write(&clock, "1450000").unwrap();
    let reply = a.renew(&renewed);
    let later = ticket(&reply);
    assert_eq!(later["path"], renewed["path"]);
    assert_eq!(later["expires_ms"], 2_050_000);
    // A ticket is for its own entry.
    assert_eq!(code(&b.renew(&renewed)), "ticket_unknown");
    plays(&fixture, &dropped);
    drop_ticket(&fixture, &dropped);
    not_found(&fixture, &dropped);
    assert_eq!(code(&a.renew(&dropped)), "ticket_unknown");

    fs::write(&clock, "1600000").unwrap();
    not_found(&fixture, &expired);
    assert_eq!(code(&b.renew(&expired)), "ticket_unknown");
    plays(&fixture, &renewed);
}

#[test]
fn named_file_entry_ticket_counts_among_the_live_tickets() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    fs::write(fixture.home.join("track.bin"), MP3).unwrap();
    fs::write(
        fixture.home.join("bundle.zip"),
        zip(&[("a.bin", Some(MP3))]),
    )
    .unwrap();
    let archives = Archive::all(&fixture, &["track.bin", "bundle.zip"]);
    let on_disk = archives[0].by_id(archives[0].id.clone().into()).ticket();
    let entry = archives[1].at("a.bin");
    let issued: Vec<_> = (0..63).map(|_| entry.ticket()).collect();
    plays(&fixture, &on_disk);
    plays(&fixture, &issued[0]);
    entry.ticket();
    not_found(&fixture, &on_disk);
    plays(&fixture, &issued[0]);
    entry.ticket();
    not_found(&fixture, &issued[0]);
}

#[test]
fn named_file_entry_ticket_reads_one_copy_with_the_other_reads() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let long = track(2 * MIB);
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&[("a.bin", Some(&long))]));
    let file = archive.at("a.bin");
    assert_eq!(file.open()["result"]["file"]["kind"], "audio");
    let issued = file.ticket();
    for at in (0..2 * MIB).step_by(100_000) {
        let reply = get(&fixture, &issued, &format!("{at}-{}", at + 9));
        assert_eq!(reply.body, long[at..at + 10]);
    }
    assert!(get(&fixture, &issued, "0-").body == long);
    assert_eq!(file.bytes(0)["result"]["size"], long.len());
    assert!(file.whole("pane.file.chunk") == long);
    assert_eq!(made(&fixture), [(json!(long.len()), json!("ok"))]);
}

#[test]
fn named_file_entry_ticket_read_makes_a_dropped_copy_again() {
    let _lock = test_lock();
    // Nobody reads for long enough.
    let fixture = with_env(&[("HERDR_TEST_ENTRY_COPY_MS", "700")]);
    let full = track(32 * MIB);
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&[("a.bin", Some(&full))]));
    let file = archive.at("a.bin");
    let issued = file.ticket();
    thread::sleep(Duration::from_millis(1500));
    // A renewal reads nothing, so it makes no copy.
    ticket(&file.renew(&issued));
    assert_eq!(made(&fixture).len(), 1);
    // Of the reads that come at once, one makes it for all.
    for read in [(); 4].map(|()| ask(&fixture, &issued, "-4")) {
        let reply = http_reply(read);
        assert_eq!(
            (reply.status, &reply.body[..]),
            (206, &full[full.len() - 4..])
        );
    }
    let one = (json!(full.len()), json!("ok"));
    assert_eq!(made(&fixture), [one.clone(), one]);
    drop(fixture);

    // Another entry needs the room.
    let room = (MP3.len() + 10).to_string();
    let fixture = with_env(&[("HERDR_TEST_ENTRY_COPY_BYTES", &room)]);
    let longer = track(MP3.len() + 1);
    let contents: &[Content<'_>] = &[("a.bin", Some(MP3)), ("b.bin", Some(&longer))];
    let archive = Archive::new(&fixture, "bundle.tar", &tar(contents));
    let [a, b] = ["a.bin", "b.bin"].map(|name| archive.at(name).ticket());
    plays(&fixture, &a);
    plays(&fixture, &b);
    plays(&fixture, &b);
    let sizes: Vec<_> = made(&fixture).into_iter().map(|copy| copy.0).collect();
    let (a, b) = (MP3.len(), longer.len());
    assert_eq!(sizes, [a, b, a, b]);
}

#[test]
fn named_file_entry_ticket_read_keeps_its_copy_while_it_streams() {
    let _lock = test_lock();
    let fixture = with_env(&[("HERDR_TEST_ENTRY_COPY_MS", "1000")]);
    let long = track(32 * MIB);
    let archive = Archive::new(&fixture, "bundle.zip", &zip(&[("a.bin", Some(&long))]));
    let issued = archive.at("a.bin").ticket();
    let addr = fixture.server.as_ref().unwrap().ws_addr;
    let mut peer = send_http_request(
        connect_with_receive_buffer(addr, 262_144),
        &format!("GET {} HTTP/1.1\r\nHost: localhost\r\n\r\n", path(&issued)),
    );
    assert_eq!(response_head(&mut peer).0, 200);
    // One response that takes three times as long as a copy stays unread.
    let mut peer = PeerReader::new(&mut peer, Instant::now() + Duration::from_secs(30));
    let mut body = vec![0; long.len()];
    let started = Instant::now();
    for part in body.chunks_mut(256 * 1024) {
        thread::sleep(Duration::from_millis(25));
        peer.read_exact(part).unwrap();
    }
    assert!(started.elapsed() > Duration::from_secs(3));
    assert!(body == long);
    plays(&fixture, &issued);
    assert_eq!(made(&fixture).len(), 1);
}

#[test]
fn named_file_entry_ticket_reader_that_stalls_takes_no_room() {
    let _lock = test_lock();
    // Room for either entry, and never for both.
    let room = (STALL_BYTES + 10).to_string();
    let fixture = with_env(&[("HERDR_TEST_ENTRY_COPY_BYTES", &room)]);
    let long = track(STALL_BYTES as usize);
    let contents: &[Content<'_>] = &[("a.bin", Some(&long)), ("b.bin", Some(&long))];
    let archive = Archive::new(&fixture, "bundle.zip", &zip(contents));
    let [a, b] = ["a.bin", "b.bin"].map(|name| archive.at(name));
    let issued = a.ticket();
    // Eight at once is the bound that files have.
    let stalled = park_eight_readers(&fixture, &issued);
    let other = b.bytes(0);
    assert_eq!(other["result"]["size"], STALL_BYTES, "{other}");
    // Its copy went, and the response goes on where it stood.
    let mut peers = stalled.into_iter();
    let mut peer = peers.next().unwrap();
    drop(peers);
    let mut body = Vec::new();
    PeerReader::new(&mut peer, Instant::now() + Duration::from_secs(20))
        .drain(&mut body)
        .ended("the stalled response");
    assert!(body == long, "{} bytes", body.len());
    assert_eq!(made(&fixture).len(), 3);
}

#[test]
fn named_file_entry_ticket_read_stops_when_the_archive_changes() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let long = track(STALL_BYTES as usize);
    let bytes = zip(&[("a.bin", Some(&long))]);
    let archive = Archive::new(&fixture, "bundle.zip", &bytes);
    let issued = archive.at("a.bin").ticket();
    let mut peer = park_eight_readers(&fixture, &issued).pop().unwrap();
    // The entry's copy is still held, and good no more.
    fs::write(
        fixture.home.join("bundle.zip"),
        [&bytes[..], b"more"].concat(),
    )
    .unwrap();
    let sent = PeerReader::new(&mut peer, Instant::now() + Duration::from_secs(20))
        .drain(std::io::sink())
        .ended("the response of an archive that changed");
    assert!(sent < STALL_BYTES, "the whole entry was sent");
    assert!(trace(&fixture, "read")
        .iter()
        .any(|line| line["outcome"] == "file_changed"));
    assert_eq!(made(&fixture).len(), 1);
}

#[test]
fn named_file_entry_ticket_ends_with_what_it_was_made_for() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let inner = zip(&[("plans/deep.bin", Some(MP3))]);
    let contents: &[Content<'_>] = &[
        ("free.bin", Some(MP3)),
        ("plans/a.bin", Some(MP3)),
        ("inner.zip", Some(&inner)),
    ];
    let bytes = zip(contents);
    for name in ["changed.zip", "gone.zip", "stable.zip"] {
        fs::write(fixture.home.join(name), &bytes).unwrap();
    }
    let [changed, gone, stable] = ["changed.zip", "gone.zip", "stable.zip"]
        .map(|name| Archive::all(&fixture, &[name]).pop().unwrap());
    let with_tickets = |archive: &Archive<'_>, names: &[&str]| -> Vec<(Value, Value)> {
        names
            .iter()
            .map(|name| {
                let file = match name.strip_prefix("inner.zip/") {
                    Some(name) => archive.at("inner.zip").archive().at(name).id,
                    None => archive.at(name).id,
                };
                let issued = archive.by_id(file.clone()).ticket();
                plays(&fixture, &issued);
                (file, issued)
            })
            .collect()
    };
    let both = ["free.bin", "inner.zip/plans/deep.bin"];
    let of_changed = with_tickets(&changed, &both);
    let of_gone = with_tickets(&gone, &both);
    let free = with_tickets(&stable, &["free.bin"]).pop().unwrap().1;
    let secret = with_tickets(&stable, &["plans/a.bin", "inner.zip/plans/deep.bin"]);
    let ended = |archive: &Archive<'_>, files: &[(Value, Value)], refusal: &str| {
        for (file, issued) in files {
            not_found(&fixture, issued);
            let file = archive.by_id(file.clone());
            assert_eq!(code(&file.renew(issued)), refusal);
        }
        plays(&fixture, &free);
    };

    // The same entries, in an archive that was written again.
    let more = [contents, &[("more.txt", Some(&b"more"[..]))]].concat();
    fs::write(fixture.home.join("changed.zip"), zip(&more)).unwrap();
    ended(&changed, &of_changed, "file_changed");
    fs::remove_file(fixture.home.join("gone.zip")).unwrap();
    ended(&gone, &of_gone, "file_gone");

    fixture.reload("extra_secrets = [\"plans\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    let locked = stable.by_id(secret[0].0.clone());
    while code_or_none(&locked.call("pane.file.stat", json!({}))) != Some("entry_refused") {
        assert!(Instant::now() < deadline, "the entry still answers");
        thread::sleep(Duration::from_millis(20));
    }
    ended(&stable, &secret, "entry_refused");
    for (file, _) in &secret {
        let reply = stable
            .by_id(file.clone())
            .call("pane.file.ticket", json!({}));
        assert_eq!(code(&reply), "entry_refused");
    }

    let closed = fixture.request("pane.close", json!({"pane_id":changed.pane}));
    assert_eq!(closed["result"]["type"], "ok");
    ended(&changed, &of_changed, "ticket_unknown");
}

#[test]
fn named_file_entry_ticket_lives_with_its_id() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let track = track(STALL_BYTES as usize);
    let contents: &[Content<'_>] = &[
        ("kept.bin", Some(MP3)),
        ("lost.bin", Some(MP3)),
        ("long.bin", Some(&track)),
    ];
    let many: Vec<_> = (0..9 * 499).map(|n| format!("{}/{n}", n / 499)).collect();
    fs::write(fixture.home.join("many.zip"), zip(&named(&many))).unwrap();
    fs::write(fixture.home.join("bundle.zip"), zip(contents)).unwrap();
    let archives = Archive::all(&fixture, &["bundle.zip", "many.zip"]);
    let [kept, lost, long] = ["kept.bin", "lost.bin", "long.bin"].map(|name| archives[0].at(name));
    let [of_kept, of_lost, of_long] = [kept.ticket(), lost.ticket(), long.ticket()];
    let addr = fixture.server.as_ref().unwrap().ws_addr;
    let mut peer = send_http_request(
        connect_with_receive_buffer(addr, 65_536),
        &format!("GET {} HTTP/1.1\r\nHost: localhost\r\n\r\n", path(&of_long)),
    );
    assert_eq!(response_head(&mut peer).0, 200);
    let mut peer = PeerReader::new(&mut peer, Instant::now() + Duration::from_secs(30));
    let mut body = vec![0; 9 * 3 * MIB / 2];
    // More ids than the pane keeps. A read through a ticket is a use of one,
    // and so is each part of one long response.
    for (folder, part) in body.chunks_mut(3 * MIB / 2).enumerate() {
        plays(&fixture, &of_kept);
        peer.read_exact(part).unwrap();
        archives[1].folder(&folder.to_string());
    }
    plays(&fixture, &of_long);
    ticket(&long.renew(&of_long));
    peer.drain(&mut body).ended("the long response");
    assert!(body == track);
    plays(&fixture, &of_kept);
    ticket(&kept.renew(&of_kept));
    not_found(&fixture, &of_lost);
    assert_eq!(code(&lost.renew(&of_lost)), "entry_unknown");
}

#[test]
fn named_file_entry_ticket_dropped_while_its_copy_is_made_reads_nothing() {
    let _lock = test_lock();
    let fixture = with_env(&[("HERDR_TEST_ENTRY_COPY_MS", "100")]);
    write_slow_tar_gz(&fixture.home.join("slow.tar.gz"));
    fs::write(
        fixture.home.join("bundle.zip"),
        zip(&[("a.bin", Some(MP3))]),
    )
    .unwrap();
    let archives = Archive::all(&fixture, &["slow.tar.gz", "bundle.zip"]);
    let entry = archives[1].at("a.bin");
    let [dropped, live] = [entry.ticket(), entry.ticket()];
    // Both turns to run a helper are taken for five seconds.
    let socket = &fixture.server.as_ref().unwrap().socket_path;
    let mut listings = [(); 2].map(|()| JsonLineReader::connect(socket));
    for listing in &mut listings {
        listing.send_line(&request("pane.file.entries", archives[0].params(json!({}))));
    }
    thread::sleep(Duration::from_millis(1500));
    let reads = [&dropped, &live].map(|issued| ask(&fixture, issued, "1-4"));
    thread::sleep(Duration::from_millis(500));
    drop_ticket(&fixture, &dropped);
    let before = made(&fixture).len();
    let status = reads.map(|read| http_reply(read).status);
    assert_eq!(status, [404, 206]);
    // The copy was made after the ticket was dropped.
    assert_eq!(made(&fixture).len(), before + 1);
    for listing in &mut listings {
        let reply = listing.read_json_line(Duration::from_secs(12));
        assert_eq!(code(&reply), "archive_too_large");
    }
}

#[test]
fn named_file_entry_ticket_outlives_a_copy_that_could_not_be_made_in_time() {
    let _lock = test_lock();
    let fixture = with_env(&[("HERDR_TEST_ENTRY_COPY_MS", "100")]);
    write_slow_tar_gz(&fixture.home.join("slow.tar.gz"));
    // Half a second's work, which a loaded machine still does in five.
    let long = 256_u64 << 20;
    let path = fixture.home.join("long.tar.gz");
    write_long_tar_gz(&path, ("a.bin", MP3), long, long + (16 << 20));
    let archives = Archive::all(&fixture, &["slow.tar.gz", "long.tar.gz"]);
    let entry = archives[1].at("a.bin");
    let issued = entry.ticket();
    let socket = &fixture.server.as_ref().unwrap().socket_path;
    // Two listings take both turns until the read has a quarter of a second
    // left. When that goes by before it gets a turn, or it came first, again.
    let ran_out = (0..5).any(|_| {
        thread::sleep(Duration::from_millis(300));
        let mut listings = [(); 2].map(|()| JsonLineReader::connect(socket));
        for listing in &mut listings {
            listing.send_line(&request("pane.file.entries", archives[0].params(json!({}))));
        }
        thread::sleep(Duration::from_millis(250));
        let read = ask(&fixture, &issued, "1-4");
        for listing in &mut listings {
            let reply = listing.read_json_line(Duration::from_secs(12));
            assert_eq!(code(&reply), "archive_too_large");
        }
        let reply = http_reply(read);
        if reply.status != 206 {
            assert_eq!((reply.status, reply.body.len()), (503, 0));
            assert_eq!(reply.headers["retry-after"], "1");
            assert!(!reply.headers.contains_key("content-type"));
        }
        made(&fixture).last().unwrap().1 == "archive_too_large"
    });
    assert!(ran_out, "{:?}", made(&fixture));
    ticket(&entry.renew(&issued));
    plays(&fixture, &issued);
}

#[test]
fn named_file_entry_of_an_archive_listed_by_names_gets_no_ticket() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let archives = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archives");
    for (name, bytes) in [
        ("plain.7z", fs::read(archives.join("plain.7z")).unwrap()),
        ("xz.deb", fs::read(archives.join("xz.deb")).unwrap()),
        (
            "product.pkg",
            fs::read(archives.join("product.pkg")).unwrap(),
        ),
        ("disk.dmg", info_fixture("dmg/hfs-zlib.dmg")),
    ] {
        let archive = Archive::new(&fixture, name, &bytes);
        // No file has an id to ask with, and the ids of folders are no good.
        assert!(!shown(&archive, None).is_empty(), "{name}");
        let top = archive.list(json!({}));
        let ids: Vec<_> = top["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry.get("id"))
            .collect();
        assert!(!ids.is_empty(), "{name}");
        for id in ids {
            let reply = archive
                .by_id(id.clone())
                .call("pane.file.ticket", json!({}));
            assert_eq!(code(&reply), "invalid_params", "{name}");
        }
        let whole = archive.by_id(archive.id.clone().into());
        let reply = whole.call("pane.file.ticket", json!({}));
        assert_eq!(code(&reply), "ticket_refused", "{name}");
    }
}
