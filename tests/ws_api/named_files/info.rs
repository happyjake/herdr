use super::preview_kinds::fixtures;
use super::*;

#[path = "info/disk_images.rs"]
mod disk_images;
#[path = "../../support/dmg_fixture.rs"]
#[allow(dead_code)] // The reader's own tests use other parts of it.
pub(super) mod dmg_fixture;
#[path = "../../support/macho_fixture.rs"]
mod macho_fixture;
#[path = "info/media.rs"]
mod media;
#[path = "info/packages.rs"]
mod packages;
#[path = "info/plist.rs"]
mod plist;
#[path = "info/sqlite.rs"]
mod sqlite;
#[path = "info/trees.rs"]
mod trees;

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/file-info/macho")
        .join(name)
}

fn plant(fixture: &NamedFileServer, name: &str, from: &str) {
    fs::write(
        fixture.home.join(name),
        fs::read(fixture_path(from)).unwrap(),
    )
    .unwrap();
}

/// A server that runs from a copy of its program, which the test may replace.
fn server_with_own_program() -> (NamedFileServer, PathBuf) {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let program = base.join("herdr-under-test");
    fs::copy(named_file_server_executable(), &program).unwrap();
    let fixture = NamedFileServer::start_program(&program, base, "", &[], true);
    (fixture, program)
}

/// `listed`, for names that only read as paths behind `./`.
fn listed_here(
    fixture: &NamedFileServer,
    pane: &str,
    names: &[&str],
) -> std::collections::HashMap<String, String> {
    let printed: Vec<_> = names.iter().map(|name| format!("./{name}")).collect();
    let printed: Vec<_> = printed.iter().map(String::as_str).collect();
    listed(fixture, pane, &printed)
        .into_iter()
        .map(|(name, id)| (name.trim_start_matches("./").to_owned(), id))
        .collect()
}

fn info_params(pane: &str, id: &str, version: &str) -> Value {
    json!({"pane_id":pane,"file_id":id,"version":version})
}

fn version(fixture: &NamedFileServer, pane: &str, id: &str) -> String {
    let stat = fixture.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
    stat["result"]["version"].as_str().unwrap().to_owned()
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {reply}"))
}

/// Long enough for a loaded machine: running out of it means a hang.
const HANG: Duration = Duration::from_secs(60);

/// One request on its own connection, with room for a reader's whole time.
fn slow_request(socket: &Path, method: &str, params: Value) -> Value {
    let mut reader = JsonLineReader::connect(socket);
    reader.send_line(&request(method, params));
    reader.read_json_line(HANG)
}

fn socket(fixture: &NamedFileServer) -> PathBuf {
    fixture.server.as_ref().unwrap().socket_path.clone()
}

fn info_events(fixture: &NamedFileServer) -> Vec<Value> {
    let path = server_log_path(&fixture.server.as_ref().unwrap().config_home)
        .with_file_name("named-files.log");
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "info")
        .collect()
}

/// The helper processes this server is running.
pub(super) fn helpers(fixture: &NamedFileServer) -> Vec<u32> {
    let server = fixture.server.as_ref().unwrap();
    let parent = server.child.child.process_id().unwrap().to_string();
    let output = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, ppid) = (words.next()?, words.next()?);
            (ppid == parent && words.any(|word| word == "file-helper"))
                .then(|| pid.parse().unwrap())
        })
        .collect()
}

fn wait_for_helpers(fixture: &NamedFileServer, count: usize) {
    let deadline = Instant::now() + HANG;
    while helpers(fixture).len() != count {
        assert!(Instant::now() < deadline, "{:?}", helpers(fixture));
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn named_file_info_reads_thin_and_universal_executables() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names = ["universal-signed", "unsigned", "libanswer.dylib"];
    for name in names {
        plant(&fixture, name, name);
    }
    fs::write(
        fixture.home.join("linked"),
        macho_fixture::with_links(10_000),
    )
    .unwrap();
    let marks = listed_here(
        &fixture,
        &pane,
        &["universal-signed", "unsigned", "libanswer.dylib", "linked"],
    );
    let mut client = Client::new(&fixture);
    for name in names {
        let id = &marks[name];
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        let reply = client.both("pane.file.info", params);
        let mut expected: Value =
            serde_json::from_slice(&fs::read(fixture_path(&format!("{name}.json"))).unwrap())
                .unwrap();
        expected["type"] = "pane_file_info".into();
        assert_eq!(reply["result"], expected, "{name}");
    }

    let id = &marks["linked"];
    let params = info_params(&pane, id, &version(&fixture, &pane, id));
    let reply = client.both("pane.file.info", params);
    let encoded = serde_json::to_vec(&reply["result"]).unwrap().len();
    assert!((900_000..=1_000_000).contains(&encoded), "{encoded}");
    let list = &reply["result"]["pages"]["links"]["parts"][0];
    assert_eq!(list["total"], 10_000);
    assert!(list["items"].as_array().unwrap().len() < 10_000);

    let events = info_events(&fixture);
    assert_eq!(events.len(), 8);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["format"], "macho");
        assert_eq!(event["kind"], "other");
        assert!(event["ms"].is_u64());
        assert!(event["path"].is_string() && event["size"].is_u64());
        assert_eq!(event["pane_id"], pane);
        // Each file was asked for once on either transport.
        let (outcome, actor) = [("ok", "credential_id"), ("cached", "local")][index % 2];
        assert_eq!(event["outcome"], outcome);
        assert!(event.get(actor).is_some(), "{event}");
    }
}

#[test]
fn named_file_open_names_a_format_only_when_asked() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    plant(&fixture, "tool", "unsigned");
    let files: &[(&str, &[u8], &str)] = &[
        ("notes.md", b"# Notes\n", "text"),
        ("drawing.svg", b"<svg/>", "svg"),
        ("paper.pdf", b"%PDF-1.7\n", "pdf"),
        ("data.bin", b"\0\x01\x02\x03", "other"),
        (
            "sound.wav",
            b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0data\0\0\0\0",
            "audio",
        ),
        ("clip.mp4", b"\0\0\0\x10ftypisom\0\0\0\0", "video"),
    ];
    for (name, bytes, _) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    fs::write(fixture.home.join("source.herdr-test-text"), "words\n").unwrap();
    fs::write(fixture.home.join("still.png"), images::png(8, 4, [0; 3])).unwrap();
    fs::write(
        fixture.home.join("bundle.zip"),
        fixtures::zip(&[b"entry"], 0),
    )
    .unwrap();
    let mut kinds: Vec<_> = files.iter().map(|(name, _, kind)| (*name, *kind)).collect();
    // The files with a format come last, so a server without this part can
    // still be compared on every other kind.
    kinds.splice(
        kinds.len() - 2..kinds.len() - 2,
        [("still.png", "image"), ("bundle.zip", "archive")],
    );
    kinds.extend([("tool", "other"), ("source.herdr-test-text", "text")]);
    let names: Vec<_> = kinds.iter().map(|(name, _)| *name).collect();
    let marks = listed_here(&fixture, &pane, &names);
    let mut ws = WsClient::connect(fixture.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut open = |name: &str, preview: u32, accept: Option<Value>| {
        let mut params = json!({"pane_id":pane,"file_id":marks[name],"preview":preview});
        if let Some(accept) = accept {
            params["accept"] = accept;
        }
        raw_reply(&mut ws, "pane.file.open", params)
    };
    for (name, kind) in kinds {
        let plain = open(name, 2, None);
        let reply: Value = serde_json::from_str(&plain).unwrap();
        let file = result(&reply)["file"].as_object().unwrap();
        assert_eq!(file["kind"], kind, "{name}");
        // The members every client has been sent so far, in their order.
        let encoded = plain.split_once("\"file\":{").unwrap().1;
        let expected = format!(
            "\"name\":\"{name}\",\"path\":\"~/{name}\",\"size\":{},\"modified_ms\":{},\"version\":{},\"kind\":\"{kind}\",\"media_type\":{},\"exportable\":true}}",
            file["size"], file["modified_ms"], file["version"], file["media_type"],
        );
        assert!(encoded.starts_with(&expected), "{plain}");

        assert_eq!(open(name, 2, Some(json!([]))), plain, "{name}");
        assert_eq!(open(name, 2, Some(json!(["later"]))), plain, "{name}");
        assert_eq!(
            open(name, 1, Some(json!(["info"]))),
            open(name, 1, None),
            "{name}"
        );

        let asked = open(name, 2, Some(json!(["later", "info"])));
        let added = match name {
            "tool" => ",\"format\":\"macho\"}",
            "sound.wav" => ",\"format\":\"wav\"}",
            "clip.mp4" => ",\"format\":\"mp4\"}",
            "source.herdr-test-text" if cfg!(debug_assertions) => {
                ",\"format\":\"test-text\",\"info_first\":true}"
            }
            _ => "}",
        };
        let whole = expected.strip_suffix('}').unwrap().to_owned() + added;
        assert_eq!(asked, plain.replacen(&expected, &whole, 1), "{name}");
    }
}

#[test]
fn named_file_info_reads_bytecode() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("counter.wasm", "wasm"),
        ("Counter.class", "class"),
        ("classes.dex", "dex"),
    ];
    for (name, format) in files {
        plant(&fixture, name, &format!("../{format}/{name}"));
    }
    let marks = listed_here(&fixture, &pane, &files.map(|(name, _)| name));
    for (name, format) in files {
        let id = &marks[name];
        let open = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info"]}),
        );
        let file = &open["result"]["file"];
        assert_eq!(file["kind"], "other", "{open}");
        assert_eq!(file["format"], format, "{open}");
        let version = file["version"].as_str().unwrap();
        let info = fixture.request("pane.file.info", info_params(&pane, id, version));
        let beside = fixture_path(&format!("../{format}/{name}.json"));
        let mut expected: Value = serde_json::from_slice(&fs::read(beside).unwrap()).unwrap();
        expected["type"] = "pane_file_info".into();
        assert_eq!(info["result"], expected, "{name}");
    }
}

#[test]
fn named_file_info_refuses_as_an_open_does() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    for name in ["tool", "removed", "locked", "changed"] {
        plant(&fixture, name, "unsigned");
    }
    plant(&fixture, "damaged", "refused/truncated");
    fs::write(fixture.home.join("notes.txt"), "words\n").unwrap();
    let names = [
        "tool",
        "removed",
        "locked",
        "changed",
        "damaged",
        "notes.txt",
    ];
    let marks = listed_here(&fixture, &pane, &names);
    let versions: std::collections::HashMap<_, _> = names
        .iter()
        .map(|name| (*name, version(&fixture, &pane, &marks[*name])))
        .collect();
    let info = |name: &str| {
        fixture.request(
            "pane.file.info",
            info_params(&pane, &marks[name], &versions[name]),
        )
    };
    assert_eq!(info("tool")["result"]["type"], "pane_file_info");
    assert_eq!(code(&info("damaged")), "info_malformed");
    assert_eq!(code(&info("notes.txt")), "info_unavailable");
    let unknown = info_params(&pane, "f_unknown", &versions["tool"]);
    assert_eq!(
        code(&fixture.request("pane.file.info", unknown)),
        "file_unknown"
    );

    assert_eq!(info("removed")["result"]["type"], "pane_file_info");
    fs::remove_file(fixture.home.join("removed")).unwrap();
    assert_eq!(code(&info("removed")), "file_gone");

    assert_eq!(info("changed")["result"]["type"], "pane_file_info");
    plant(&fixture, "changed", "stripped");
    assert_eq!(code(&info("changed")), "file_changed");
    let current = version(&fixture, &pane, &marks["changed"]);
    let reply = fixture.request(
        "pane.file.info",
        info_params(&pane, &marks["changed"], &current),
    );
    assert_eq!(reply["result"]["parts"][0]["rows"][6]["value"], "yes");

    // An info the server has kept is refused with its file.
    assert_eq!(info("locked")["result"]["type"], "pane_file_info");
    fixture.reload("extra_secrets = [\"locked\"]\n");
    let deadline = Instant::now() + Duration::from_secs(4);
    while info("tool")["result"]["type"] != "pane_file_info" {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(code(&info("locked")), "file_refused");
    fixture.reload("enabled = false\n");
    assert_eq!(code(&info("tool")), "named_files_off");

    let outcomes: Vec<_> = info_events(&fixture)
        .iter()
        .map(|event| event["outcome"].as_str().unwrap().to_owned())
        .collect();
    for outcome in [
        "info_malformed",
        "info_unavailable",
        "file_unknown",
        "file_gone",
        "file_changed",
        "file_refused",
        "named_files_off",
    ] {
        assert!(outcomes.iter().any(|seen| seen == outcome), "{outcome}");
    }
}

#[test]
fn named_file_info_starts_no_helper_for_a_version_it_has_read() {
    let _lock = test_lock();
    let (fixture, program) = server_with_own_program();
    let pane = fixture.pane();
    plant(&fixture, "read", "unsigned");
    plant(&fixture, "unread", "unsigned");
    let marks = listed_here(&fixture, &pane, &["read", "unread"]);
    let info = |name: &str| {
        let id = &marks[name];
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        fixture.request("pane.file.info", params)
    };
    let first = info("read");
    assert_eq!(first["result"]["type"], "pane_file_info", "{first}");

    // An update puts another file where the program was. No helper can start
    // from here on, so an answer can only be the one that was kept.
    let update = program.with_extension("new");
    fs::copy("/bin/cat", &update).unwrap();
    fs::rename(&update, &program).unwrap();
    assert_eq!(info("read"), first);
    assert_eq!(code(&info("unread")), "helper_unavailable");
    plant(&fixture, "read", "stripped");
    assert_eq!(code(&info("read")), "helper_unavailable");
    fs::remove_file(&program).unwrap();
    assert_eq!(code(&info("read")), "helper_unavailable");

    let outcomes: Vec<_> = info_events(&fixture)
        .iter()
        .map(|event| event["outcome"].clone())
        .collect();
    assert_eq!(
        json!(outcomes),
        json!([
            "ok",
            "cached",
            "helper_unavailable",
            "helper_unavailable",
            "helper_unavailable"
        ])
    );
}

#[cfg(debug_assertions)]
#[test]
fn named_file_info_survives_readers_that_fail() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    for what in ["panic", "flood", "sleep"] {
        fs::write(fixture.home.join(what), format!("\0herdr-test:{what}\n")).unwrap();
    }
    plant(&fixture, "tool", "unsigned");
    let marks = listed_here(&fixture, &pane, &["panic", "flood", "sleep", "tool"]);
    let params = |name: &str| {
        let id = &marks[name];
        info_params(&pane, id, &version(&fixture, &pane, id))
    };
    let socket = socket(&fixture);
    for (name, refusal) in [("panic", "info_crashed"), ("flood", "info_too_large")] {
        let reply = slow_request(&socket, "pane.file.info", params(name));
        assert_eq!(code(&reply), refusal);
        assert_eq!(helpers(&fixture), [0_u32; 0], "{name}");
        let next = fixture.request("ping", json!({}));
        assert_eq!(next["result"]["type"], "pong");
    }

    let asleep = params("sleep");
    let started = Instant::now();
    let reply = thread::scope(|scope| {
        let waiting = scope.spawn(|| slow_request(&socket, "pane.file.info", asleep));
        wait_for_helpers(&fixture, 1);
        waiting.join().unwrap()
    });
    assert_eq!(code(&reply), "info_timeout");
    // The reader never returns, and a helper that ends itself reads as a
    // crash. So this timeout is the server's own five-second limit at work.
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(helpers(&fixture), [0_u32; 0]);
    let next = slow_request(&socket, "pane.file.info", params("tool"));
    assert_eq!(next["result"]["type"], "pane_file_info", "{next}");
}

#[cfg(debug_assertions)]
#[test]
fn named_file_info_runs_two_helpers_and_leaves_the_file_reads_free() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names = ["slow-0", "slow-1", "slow-2", "slow-3"];
    for name in names {
        fs::write(fixture.home.join(name), "\0herdr-test:sleep\n").unwrap();
    }
    fs::write(fixture.home.join("notes.txt"), "words\n").unwrap();
    let marks = listed_here(
        &fixture,
        &pane,
        &["slow-0", "slow-1", "slow-2", "slow-3", "notes.txt"],
    );
    let slow: Vec<_> = names
        .iter()
        .map(|name| {
            let id = &marks[*name];
            info_params(&pane, id, &version(&fixture, &pane, id))
        })
        .collect();
    let socket = socket(&fixture);
    let codes = thread::scope(|scope| {
        let waiting: Vec<_> = slow
            .into_iter()
            .map(|params| scope.spawn(|| slow_request(&socket, "pane.file.info", params)))
            .collect();
        wait_for_helpers(&fixture, 2);
        thread::sleep(Duration::from_millis(500));
        for _ in 0..8 {
            let opened = fixture.request(
                "pane.file.open",
                json!({"pane_id":pane,"file_id":marks["notes.txt"]}),
            );
            assert_eq!(result(&opened)["text"]["content"], "words\n");
        }
        assert_eq!(helpers(&fixture).len(), 2);
        assert!(waiting.iter().all(|request| !request.is_finished()));
        waiting
            .into_iter()
            .map(|request| code(&request.join().unwrap()).to_owned())
            .collect::<Vec<_>>()
    });
    // A request still waiting when the first two end may get a turn for the
    // milliseconds it has left, and then times out as they did.
    let timed_out = codes.iter().filter(|code| *code == "info_timeout").count();
    let busy = codes.iter().filter(|code| *code == "file_busy").count();
    assert!(timed_out >= 2 && timed_out + busy == 4, "{codes:?}");
    assert_eq!(helpers(&fixture), [0_u32; 0]);
}

#[cfg(debug_assertions)]
#[test]
fn named_file_info_that_waited_uses_what_was_read_meanwhile() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    fs::write(fixture.home.join("late"), "\0herdr-test:late\n").unwrap();
    fs::write(fixture.home.join("slow"), "\0herdr-test:sleep\n").unwrap();
    let marks = listed_here(&fixture, &pane, &["late", "slow"]);
    let params = |name: &str| {
        let id = &marks[name];
        info_params(&pane, id, &version(&fixture, &pane, id))
    };
    let (late, slow) = (params("late"), params("slow"));
    let socket = socket(&fixture);
    thread::scope(|scope| {
        let slow = scope.spawn(|| slow_request(&socket, "pane.file.info", slow));
        wait_for_helpers(&fixture, 1);
        let first = scope.spawn(|| slow_request(&socket, "pane.file.info", late.clone()));
        wait_for_helpers(&fixture, 2);
        // Both turns are taken for the next second.
        let second = slow_request(&socket, "pane.file.info", late.clone());
        let first = first.join().unwrap();
        assert_eq!(first["result"]["type"], "pane_file_info", "{first}");
        assert_eq!(second["result"], first["result"]);
        assert_eq!(code(&slow.join().unwrap()), "info_timeout");
    });
    let mut outcomes: Vec<_> = info_events(&fixture)
        .iter()
        .map(|event| event["outcome"].as_str().unwrap().to_owned())
        .collect();
    // Requests that end together may write their lines in either order.
    outcomes.sort();
    assert_eq!(outcomes, ["cached", "info_timeout", "ok"]);
}

#[cfg(debug_assertions)]
#[test]
fn named_file_info_describes_the_file_the_server_judged() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    for (folder, words) in [("build", "judged"), ("other", "swapped")] {
        fs::create_dir(fixture.home.join(folder)).unwrap();
        fs::write(
            fixture.home.join(folder).join("late"),
            format!("\0herdr-test:late\n{words}"),
        )
        .unwrap();
    }
    let marks = listed_here(&fixture, &pane, &["build/late"]);
    let id = &marks["build/late"];
    let params = info_params(&pane, id, &version(&fixture, &pane, id));
    let socket = socket(&fixture);
    let reply = thread::scope(|scope| {
        let waiting = scope.spawn(|| slow_request(&socket, "pane.file.info", params));
        // The reader looks at the file only a second after it started.
        wait_for_helpers(&fixture, 1);
        fs::rename(fixture.home.join("build"), fixture.home.join("earlier")).unwrap();
        fs::rename(fixture.home.join("other"), fixture.home.join("build")).unwrap();
        assert!(!waiting.is_finished());
        waiting.join().unwrap()
    });
    let bytes = reply["result"]["parts"][0]["rows"][0]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"));
    assert!(bytes.ends_with("judged"), "{bytes:?}");

    // The same path now names the other file.
    let params = info_params(&pane, id, &version(&fixture, &pane, id));
    let reply = slow_request(&socket, "pane.file.info", params);
    assert!(reply.to_string().contains("swapped"), "{reply}");
}

#[test]
fn named_file_open_names_linux_and_windows_executables() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("app", "elf"),
        ("libanswer.so", "elf"),
        ("app.exe", "pe"),
        ("answer.dll", "pe"),
    ];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info");
    for (name, format) in files {
        fs::copy(root.join(format).join(name), fixture.home.join(name)).unwrap();
    }
    let damaged = [
        ("cut-elf", "elf", "truncated"),
        ("bad-elf", "elf", "name-outside"),
        ("cut-pe", "pe", "truncated"),
        ("bad-pe", "pe", "imports-outside"),
    ];
    for (name, format, from) in damaged {
        let from = root.join(format).join("refused").join(from);
        fs::copy(from, fixture.home.join(name)).unwrap();
    }
    let names = files.iter().map(|file| file.0);
    let names: Vec<_> = names.chain(damaged.map(|file| file.0)).collect();
    let marks = listed_here(&fixture, &pane, &names);
    for (name, format) in files {
        let id = &marks[name];
        let open = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info"]}),
        );
        let file = &open["result"]["file"];
        assert_eq!(file["format"], format, "{open}");
        assert_eq!(file["kind"], "other", "{open}");
        let version = file["version"].as_str().unwrap();
        let reply = fixture.request("pane.file.info", info_params(&pane, id, version));
        assert_eq!(reply["result"]["format"], format, "{reply}");
        assert!(reply["result"]["pages"]["links"].is_object(), "{reply}");
    }
    for (name, format, _) in damaged {
        let id = &marks[name];
        let open = fixture.request(
            "pane.file.open",
            json!({"pane_id":pane,"file_id":id,"preview":2,"accept":["info"]}),
        );
        assert_eq!(open["result"]["file"]["format"], format, "{open}");
        let params = info_params(&pane, id, &version(&fixture, &pane, id));
        let reply = fixture.request("pane.file.info", params);
        assert_eq!(code(&reply), "info_malformed", "{name}");
    }
}
