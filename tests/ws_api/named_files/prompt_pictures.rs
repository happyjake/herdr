use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};

fn picture() -> Vec<u8> {
    colored_picture(10)
}

fn colored_picture(red: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[red, 20, 30, 40, 50, 60])
        .unwrap();
    bytes
}

fn prompt() -> String {
    format!(
        "{}\n",
        json!({"type":"user","timestamp":"1970-01-01T00:00:15.006Z",
        "message":{"role":"user","content":[{"type":"text","text":"[Image #7] describe"},
        {"type":"image","source":{"type":"base64","media_type":"image/png","data":STANDARD.encode(picture())}}]},
        "imagePasteIds":[7]})
    )
}

fn report(f: &NamedFileServer, pane: &str, name: &str, seq: u64, rows: &str) -> PathBuf {
    let path = f.home.join(format!("{name}.jsonl"));
    fs::write(&path, rows).unwrap();
    report_record(f, pane, "claude", name, seq, &path);
    path
}

fn report_record(f: &NamedFileServer, pane: &str, agent: &str, name: &str, seq: u64, path: &Path) {
    report_hint(f, pane, agent, name, seq, Some(path));
}

fn report_hint(
    f: &NamedFileServer,
    pane: &str,
    agent: &str,
    name: &str,
    seq: u64,
    path: Option<&Path>,
) {
    let source = if agent == "agy" {
        "antigravity_cli"
    } else {
        agent
    };
    let mut ws = WsClient::connect(f.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let answer = ws.request(&request(
        "pane.report_agent_session",
        json!({
            "pane_id":pane,"source":format!("herdr:{source}"),"agent":agent,"seq":seq,
            "agent_session_id":name,"agent_session_path":path,
            "session_start_source":if seq==1 {"startup"} else {"clear"}
        }),
    ));
    assert_eq!(answer["result"]["type"], "ok", "{answer}");
}

fn read(f: &NamedFileServer, pane: &str) -> Value {
    let result = f.request("pane.read",json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true,"prompt_pictures":true}));
    let read = &result["result"]["read"];
    assert!(read["prompt_pictures"].is_array(), "{result}");
    read.clone()
}

// Loading is asynchronous. Allow the background worker the harness's
// startup window even on a busy host. Each read still replies independently.
fn marked(f: &NamedFileServer, pane: &str) -> Value {
    let start = Instant::now();
    loop {
        let result = read(f, pane);
        if result["prompt_pictures"][0].is_object() {
            return result;
        }
        assert!(start.elapsed() < PATIENCE, "{result}");
        thread::sleep(Duration::from_millis(25));
    }
}

fn open(f: &NamedFileServer, pane: &str, id: &Value) -> Value {
    f.request(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2,"width_px":200}),
    )
}

#[test]
fn prompt_picture_label_is_marked_and_opens() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        "\n❯ [Image #7] describe\n  ⎿  [Image #7]\n\nrows ready\n",
    );
    report(&f, &pane, "first", 1, &prompt());
    let result = marked(&f, &pane);
    let marks = &result["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 2);
    let id = &marks[0]["id"];
    assert!(id.as_str().unwrap().starts_with("pp_"));
    assert_eq!(id.as_str().unwrap().len(), 25);
    assert_eq!(&marks[1]["id"], id);
    let row = result["text"]
        .as_str()
        .unwrap()
        .lines()
        .position(|line| line.starts_with('❯'))
        .unwrap();
    assert_eq!(
        marks[0]["parts"],
        json!([{"line":row,"start":2,"end":12,"text":"[Image #7]"}])
    );
    let reply = open(&f, &pane, id);
    let file = &reply["result"];
    assert_eq!(file["file"]["kind"], "image", "{reply}");
    assert_eq!(file["image"]["source_px"], json!([2, 1]));
    assert!(file["original"].is_object());
    assert_eq!(file["file"]["name"], "Image #7.png");
    assert_eq!(file["file"]["path"], "");
    assert_eq!(file["file"]["size"], picture().len());
    assert_eq!(file["file"]["modified_ms"], 15006);
    assert!(file.get("issue_base").is_none() && file.get("checkout").is_none());
    assert_eq!(file["prompt_picture"], json!({"index":0,"ids":[id]}));
}

fn ready(f: &NamedFileServer) -> (String, PathBuf, Value) {
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #7] describe\n\nrows ready\n");
    let path = report(f, &pane, "first", 1, &prompt());
    let id = marked(f, &pane)["prompt_pictures"][0]["id"].clone();
    (pane, path, id)
}

#[test]
fn prompt_picture_label_in_an_answer_stays_plain() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(&pane,"\n❯ [Image #7] describe\n\n⏺ answer [Image #7]\n\n❯ [Image #9] absent\n\n──────────────────────────\n❯ [Image #7] draft\n──────────────────────────\nrows ready\n");
    report(&f, &pane, "first", 1, &prompt());
    let result = marked(&f, &pane);
    assert_eq!(
        result["prompt_pictures"].as_array().unwrap().len(),
        1,
        "{result}"
    );
    let line = result["prompt_pictures"][0]["parts"][0]["line"]
        .as_u64()
        .unwrap();
    assert!(result["text"]
        .as_str()
        .unwrap()
        .lines()
        .nth(line as usize)
        .unwrap()
        .ends_with("describe"));
}

#[test]
fn a_prompt_sent_while_the_agent_was_busy_is_marked() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #7] describe\n\nrows ready\n");
    let row: Value = serde_json::from_str(&prompt()).unwrap();
    let queued = json!({"type":"attachment","attachment":{"type":"queued_command","origin":{"kind":"human"},
        "commandMode":"prompt","humanTurn":true,"timestamp":row["timestamp"],"prompt":row["message"]["content"],
        "imagePasteIds":[7],"inlinedImagePaths":["/missing/clip.png"]}});
    report(&f, &pane, "queue", 1, &format!("{queued}\n"));
    let result = marked(&f, &pane);
    let reply = open(&f, &pane, &result["prompt_pictures"][0]["id"]);
    assert_eq!(reply["result"]["file"]["modified_ms"], 15006, "{reply}");
}

#[test]
fn prompt_picture_ids_hold_across_reads() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        &format!(
            "\n❯ [Image #7] describe\n\n{}rows ready\n",
            "filler for the continued window\n".repeat(11)
        ),
    );
    report(&f, &pane, "first", 1, &prompt());
    for (files, pictures) in [(true, false), (false, true)] {
        let result=f.request("pane.read",json!({"pane_id":pane,"source":"recent","named_files":files,"prompt_pictures":pictures}));
        assert!(result["result"]["read"].get("prompt_pictures").is_none());
    }
    let expected = marked(&f, &pane)["prompt_pictures"].clone();
    let mut params = json!({"pane_id":pane,"source":"recent","format":"ansi","lines":24,"named_files":true,"prompt_pictures":true,"continuity":true});
    let full = f.request("pane.read", params.clone());
    let read = &full["result"]["read"];
    assert_eq!(read["prompt_pictures"], expected);
    params["continue_from"] = read["continuity"]["token"].clone();
    let next = f.request("pane.read", params);
    let continued = &next["result"]["read"];
    assert!(continued["continued"].is_object(), "{next}");
    assert_eq!(continued["prompt_pictures"], expected);
    assert_eq!(
        open(&f, &f.pane(), &expected[0]["id"])["error"]["code"],
        "file_unknown"
    );
}

#[test]
fn a_cleared_conversation_drops_its_prompt_pictures() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let (pane, _, id) = ready(&f);
    report(
        &f,
        &pane,
        "second",
        2,
        &prompt().replace("#7", "#8").replace("[7]", "[8]"),
    );
    assert_eq!(open(&f, &pane, &id)["error"]["code"], "file_unknown");
    assert_eq!(read(&f, &pane)["prompt_pictures"], json!([]));
}

#[test]
fn prompt_picture_version_holds_while_the_record_grows() {
    use super::open::tickets::{answers_ranges, path, ticket};
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let (pane, record, id) = ready(&f);
    let version = open(&f, &pane, &id)["result"]["file"]["version"].clone();
    let issued = f.request(
        "pane.file.ticket",
        json!({"pane_id":pane,"file_id":id,"version":version}),
    );
    let url = path(ticket(&issued));
    fs::OpenOptions::new()
        .append(true)
        .open(record)
        .unwrap()
        .write_all(b"{\"type\":\"assistant\"}\n")
        .unwrap();
    let stat = f.request("pane.file.stat", json!({"pane_id":pane,"file_id":id}));
    assert_eq!(stat["result"]["version"], version, "{stat}");
    assert_eq!(stat["result"]["size"], picture().len());
    assert_eq!(stat["result"]["modified_ms"], 15006);
    assert_eq!(open(&f, &pane, &id)["result"]["file"]["version"], version);
    let chunk = f.request(
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":id,"version":version,"offset":0}),
    );
    assert_eq!(
        chunk["result"]["bytes_b64"],
        STANDARD.encode(picture()),
        "{chunk}"
    );
    let bytes = f.request(
        "pane.file.bytes",
        json!({"pane_id":pane,"file_id":id,"version":version,"offset":3,"length":9}),
    );
    assert_eq!(
        bytes["result"]["bytes_b64"],
        STANDARD.encode(&picture()[3..12]),
        "{bytes}"
    );
    answers_ranges(&f, url, &picture(), "image/png");
}

#[test]
fn two_pictures_in_one_prompt_walk_in_order() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #7] [Image #12] compare\n\nrows ready\n");
    let mut row: Value = serde_json::from_str(&prompt()).unwrap();
    let blocks = &mut row["message"]["content"];
    blocks[0]["text"] = "[Image #7] [Image #12] compare".into();
    let second = blocks[1].clone();
    blocks.as_array_mut().unwrap().push(second);
    row["imagePasteIds"] = json!([7, 12]);
    report(&f, &pane, "first", 1, &format!("{row}\n"));
    let marks = marked(&f, &pane)["prompt_pictures"].clone();
    let ids = json!([marks[0]["id"], marks[1]["id"]]);
    assert_ne!(ids[0], ids[1]);
    for (index, name) in ["Image #7.png", "Image #12.png"].iter().enumerate() {
        let reply = open(&f, &pane, &ids[index]);
        assert_eq!(
            reply["result"]["prompt_picture"],
            json!({"index":index,"ids":ids}),
            "{reply}"
        );
        assert_eq!(&reply["result"]["file"]["name"], name);
    }
}

#[test]
fn prompt_picture_open_reads_one_slice() {
    use std::os::unix::fs::FileExt;
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let (pane, path, id) = ready(&f);
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    let at = prompt().find(&STANDARD.encode(picture())).unwrap() as u64;
    // The surrounding JSON no longer parses. Only the noted slice matters.
    file.write_all_at(b"!", 0).unwrap();
    assert_eq!(open(&f, &pane, &id)["result"]["file"]["kind"], "image");
    file.write_all_at(b"AAAA", at + 60).unwrap();
    assert_eq!(open(&f, &pane, &id)["error"]["code"], "file_refused");
    drop(file);
    fs::rename(&path, f.home.join("old")).unwrap();
    fs::write(path, prompt()).unwrap();
    assert_eq!(open(&f, &pane, &id)["error"]["code"], "file_gone");
}

#[test]
fn prompt_picture_read_opens_no_record() {
    let _lock = test_lock();
    let f =
        NamedFileServer::start_with(unique_test_dir(), "", &[("HERDR_TEST_WRITTEN_AUDIT", "1")]);
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #7] describe\n\nrows ready\n");
    let path = report(&f, &pane, "first", 1, &prompt());
    let hold = path.with_extension("hold");
    fs::write(&hold, "").unwrap();
    assert_eq!(read(&f, &pane)["prompt_pictures"], json!([]));
    let start = Instant::now();
    loop {
        let log = fs::read_to_string(f.home.join("written-audit")).unwrap_or_default();
        if log.contains("gated record") {
            assert!(
                log.contains("open record worker") && !log.contains("open record request"),
                "{log}"
            );
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{log}");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(&f, &pane)["prompt_pictures"], json!([]));
    fs::remove_file(hold).unwrap();
    marked(&f, &pane);
}

#[test]
fn private_pane_has_no_prompt_pictures() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let launcher = base.join("launcher");
    let plan = json!({"argv":["/bin/sh","-c","echo '❯ [Image #7] describe'; exec cat"],"env":{},"stays":[]});
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{plan}'\n",
            plan = plan.to_string().replace('\'', "'\"'\"'")
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let f = NamedFileServer::start_with(
        base,
        &format!("[private_panes]\nlauncher = {launcher:?}\n"),
        &[],
    );
    let (public, record, id) = ready(&f);
    let addr = f.server.as_ref().unwrap().ws_addr;
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut req = format!("ws://{addr}/?private=1")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        tungstenite::http::header::AUTHORIZATION,
        format!("Bearer {TEST_TOKEN}").parse().unwrap(),
    );
    let mut ws = WsClient {
        websocket: complete_client_handshake(req, stream),
    };
    let spawned = ws.request(&request(
        "pane.spawn_private",
        json!({"key":"rig","cwd":f.home}),
    ));
    let pane = &spawned["result"]["pane_id"];
    assert!(pane.is_string(), "{spawned}");
    let reported = ws.request(&request(
        "pane.report_agent_session",
        json!({"pane_id":pane,"source":"herdr:claude","agent":"claude","seq":1,
            "agent_session_id":"first","agent_session_path":record,"session_start_source":"startup"}),
    ));
    assert_eq!(reported["result"]["type"], "ok", "{reported}");
    // The same caller can see both panes and both name the same record.
    let mut open_on = |target: &Value| {
        ws.request(&request(
            "pane.file.open",
            json!({"pane_id":target,"file_id":id,"preview":2,"width_px":200}),
        ))
    };
    let opened = open_on(&json!(public));
    assert_eq!(opened["result"]["file"]["kind"], "image", "{opened}");
    let refused = open_on(pane);
    assert_eq!(refused["error"]["code"], "file_unknown", "{refused}");
    let start = Instant::now();
    let mut visible_since = None;
    loop {
        let result=ws.request(&request("pane.read",json!({"pane_id":pane,"source":"recent","lines":24,"named_files":true,"prompt_pictures":true})));
        let read = &result["result"]["read"];
        assert_eq!(read["prompt_pictures"], json!([]), "{result}");
        if read["text"].as_str().unwrap().contains("[Image #7]") {
            // A first read can be empty while indexing starts. Keep checking
            // for late marks briefly after the private prompt is visible.
            if visible_since.get_or_insert_with(Instant::now).elapsed()
                >= Duration::from_millis(250)
            {
                break;
            }
        } else {
            assert!(start.elapsed() < PATIENCE, "{result}");
        }
        thread::sleep(Duration::from_millis(25));
    }
    ws.request(&request("pane.close", json!({"pane_id":pane})));
}

#[test]
fn prompt_picture_follower_publishes_only_complete_appended_prompts() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        "\n❯ [Image #7] describe\n\n❯ [Image #8] describe\n\nrows ready\n",
    );
    let next = prompt().replace("#7", "#8").replace("[7]", "[8]");
    let path = report(
        &f,
        &pane,
        "first",
        1,
        &format!("{}{}", prompt(), next.trim_end()),
    );
    let first = marked(&f, &pane)["prompt_pictures"].clone();
    assert_eq!(first.as_array().unwrap().len(), 1);
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    let start = Instant::now();
    loop {
        let marks = read(&f, &pane)["prompt_pictures"].clone();
        assert_eq!(marks[0], first[0]);
        if marks[1].is_object() {
            assert_eq!(
                open(&f, &pane, &marks[1]["id"])["result"]["file"]["name"],
                "Image #8.png"
            );
            break;
        }
        assert!(start.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(30));
    }
}

fn codex_record(f: &NamedFileServer, pane: &str, prompts: &[(&str, u8)]) {
    let path = f.home.join("rollout.jsonl");
    let mut record = fs::File::create(&path).unwrap();
    for (text, red) in prompts {
        let url = format!(
            "data:image/png;base64,{}",
            STANDARD.encode(colored_picture(*red))
        );
        let row = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"<image name=[Image #1]>"},
            {"type":"input_image","image_url":url},
            {"type":"input_text","text":"</image>"},
            {"type":"input_text","text":format!("[Image #1] {text}")},
        ]}});
        writeln!(record, "{row}").unwrap();
    }
    report_record(f, pane, "codex", "rollout", 1, &path);
}

fn assert_original(f: &NamedFileServer, pane: &str, id: &Value, red: u8) -> Value {
    let reply = open(f, pane, id);
    let file = &reply["result"]["file"];
    assert_eq!(file["kind"], "image", "{reply}");
    let chunk = f.request(
        "pane.file.chunk",
        json!({
            "pane_id":pane,"file_id":id,"version":file["version"],"offset":0
        }),
    );
    assert_eq!(
        chunk["result"]["bytes_b64"],
        STANDARD.encode(colored_picture(red)),
        "{chunk}"
    );
    reply
}

#[test]
fn a_repeated_number_opens_its_own_prompts_picture() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        "\n› [Image #1] Measure ice\n\n› [Image #1] Measure dust\n\n› \nrows ready\n",
    );
    codex_record(&f, &pane, &[("Measure ice", 11), ("Measure dust", 22)]);
    let result = marked(&f, &pane);
    let marks = &result["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 2, "{result}");
    assert_ne!(marks[0]["id"], marks[1]["id"]);
    for (i, red) in [11, 22].into_iter().enumerate() {
        assert_eq!(marks[i]["parts"][0]["text"], "[Image #1]");
        let id = &marks[i]["id"];
        let reply = assert_original(&f, &pane, id, red);
        assert_eq!(
            reply["result"]["prompt_picture"],
            json!({"index":0,"ids":[id]})
        );
    }
}

#[test]
fn two_prompts_that_cannot_be_told_apart_stay_plain() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        "\n› [Image #1] Again\n\n› [Image #1] Again\n\n› [Image #1] Control\n\n› \nrows ready\n",
    );
    codex_record(&f, &pane, &[("Again", 11), ("Again", 22), ("Control", 33)]);
    let result = marked(&f, &pane);
    let marks = &result["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 1, "{result}");
    let text = result["text"].as_str().unwrap();
    assert_eq!(text.matches("› [Image #1] Again").count(), 2);
    let line = marks[0]["parts"][0]["line"].as_u64().unwrap() as usize;
    assert_eq!(text.lines().nth(line), Some("› [Image #1] Control"));
    assert_original(&f, &pane, &marks[0]["id"], 33);
}

fn agy_uploads(
    f: &NamedFileServer,
    pane: &str,
    prompts: &[&str],
    copies: &[Vec<u8>],
) -> Vec<PathBuf> {
    let session = f.home.canonicalize().unwrap().join("session");
    let record = session.join(".system_generated/logs/transcript_full.jsonl");
    let uploads = session.join(".user_uploaded");
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::create_dir_all(&uploads).unwrap();
    let paths: Vec<_> = copies
        .iter()
        .enumerate()
        .map(|(i, data)| {
            let path = uploads.join(format!("sample-{i}.png"));
            fs::write(&path, data).unwrap();
            path
        })
        .collect();
    let media: Vec<_> = paths
        .iter()
        .map(|path| json!({"mime_type":"image/png","uri":path}))
        .collect();
    let mut file = fs::File::create(&record).unwrap();
    for prompt in prompts {
        let row = json!({"type":"USER_INPUT","source":"USER_EXPLICIT","created_at":"1970-01-01T00:00:08Z",
            "content":format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>"),"media":media});
        writeln!(file, "{row}").unwrap();
    }
    report_record(f, pane, "agy", "session", 1, &record);
    paths
}

#[test]
fn one_line_opens_the_first_of_two() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(&pane, "\n> Count rings\n  ▸ 📎 2 image(s) (1 KB)\n  1. sample · image/png\n\n> Wrong count\n  ▸ 📎 1 image(s)\n\nrows ready\n");
    let paths = agy_uploads(
        &f,
        &pane,
        &["Count rings", "Wrong count"],
        &[colored_picture(17), colored_picture(29)],
    );
    let result = marked(&f, &pane);
    let marks = &result["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 1, "{result}");
    let line = result["text"]
        .as_str()
        .unwrap()
        .lines()
        .position(|row| row.contains("📎 2"))
        .unwrap();
    assert_eq!(
        marks[0]["parts"],
        json!([{"line":line,"start":4,"end":17,"text":"📎 2 image(s)"}])
    );
    let first = &marks[0]["id"];
    let reply = assert_original(&f, &pane, first, 17);
    assert_eq!(reply["result"]["file"]["name"], "Image 1.png");
    assert_eq!(reply["result"]["file"]["modified_ms"], 8000);
    let group = &reply["result"]["prompt_picture"];
    assert_eq!(group["index"], 0);
    let ids = &group["ids"];
    assert_eq!(ids.as_array().unwrap().len(), 2);
    assert_eq!(&ids[0], first);
    assert_ne!(ids[0], ids[1]);
    let second = assert_original(&f, &pane, &ids[1], 29);
    assert_eq!(second["result"]["file"]["name"], "Image 2.png");
    assert_eq!(
        second["result"]["prompt_picture"],
        json!({"index":1,"ids":ids})
    );
    fs::remove_file(&paths[0]).unwrap();
    assert_eq!(open(&f, &pane, first)["error"]["code"], "file_gone");
}

#[test]
fn upload_opens_check_the_indexed_copy_and_its_bytes() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        "\n> Inspect samples\n  ▸ 📎 3 image(s)\n\nrows ready\n",
    );
    let paths = agy_uploads(
        &f,
        &pane,
        &["Inspect samples"],
        &[picture(), b"plain text".to_vec(), picture()],
    );
    let result = marked(&f, &pane);
    let first = &result["prompt_pictures"][0]["id"];
    let reply = open(&f, &pane, first);
    let ids = &reply["result"]["prompt_picture"]["ids"];
    assert_eq!(ids.as_array().unwrap().len(), 3);
    assert_eq!(open(&f, &pane, &ids[1])["error"]["code"], "file_refused");
    fs::File::options()
        .write(true)
        .open(&paths[2])
        .unwrap()
        .set_len(20_000_001)
        .unwrap();
    assert_eq!(open(&f, &pane, &ids[2])["error"]["code"], "file_too_large");
    fs::rename(&paths[0], f.home.join("previous.png")).unwrap();
    fs::write(&paths[0], picture()).unwrap();
    assert_eq!(open(&f, &pane, first)["error"]["code"], "file_gone");
}

fn claude_prompt(text: &str, red: u8) -> String {
    let mut row: Value = serde_json::from_str(&prompt()).unwrap();
    row["message"]["content"][0]["text"] = json!(format!("[Image #1] {text}"));
    row["message"]["content"][1]["source"]["data"] = json!(STANDARD.encode(colored_picture(red)));
    row["imagePasteIds"] = json!([1]);
    format!("{row}\n")
}

#[test]
fn an_older_conversation_in_the_scrollback_stays_plain() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(
        &pane,
        "\n❯ [Image #1] red\n  ⎿  [Image #1]\n\n❯ [Image #1] blue\n  ⎿  [Image #1]\n\nrows ready\n",
    );
    report(&f, &pane, "old", 1, &claude_prompt("red", 201));
    let old = marked(&f, &pane)["prompt_pictures"][0]["id"].clone();
    report(&f, &pane, "new", 2, &claude_prompt("blue", 11));
    let result = marked(&f, &pane);
    let text = result["text"].as_str().unwrap();
    assert!(text.contains("❯ [Image #1] red"));
    let blue = text
        .lines()
        .position(|line| line.ends_with("] blue"))
        .unwrap();
    let marks = &result["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 2, "{result}");
    assert_eq!(marks[0]["parts"][0]["line"], blue);
    assert_eq!(marks[1]["parts"][0]["line"], blue + 1);
    assert_eq!(marks[0]["id"], marks[1]["id"]);
    assert_ne!(old, marks[0]["id"]);
    assert_original(&f, &pane, &marks[0]["id"], 11);
}

#[test]
fn a_resumed_conversation_that_reuses_a_number_opens_each_prompts_own_picture() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #1] red\n  ⎿  [Image #1]\n\n❯ [Image #7] describe\n\n❯ [Image #1] blue\n  ⎿  [Image #1]\n\nrows ready\n");
    let record = [
        claude_prompt("red", 201),
        prompt(),
        claude_prompt("blue", 11),
    ]
    .concat();
    report(&f, &pane, "resumed", 1, &record);
    let result = marked(&f, &pane);
    let marks = &result["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 5, "{result}");
    for (i, red) in [(0, 201), (3, 11)] {
        assert_eq!(marks[i]["id"], marks[i + 1]["id"]);
        assert_original(&f, &pane, &marks[i]["id"], red);
    }
}

#[test]
fn disabled_named_files_precede_a_picture_id_miss() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    let id = json!("pp_unknown");
    assert_eq!(open(&f, &pane, &id)["error"]["code"], "file_unknown");
    f.reload("enabled = false\n");
    assert_eq!(open(&f, &pane, &id)["error"]["code"], "named_files_off");
}

fn audited_pass(f: &NamedFileServer, pane: &str, pass: usize) -> u64 {
    let start = Instant::now();
    loop {
        let log = fs::read_to_string(f.home.join("written-audit")).unwrap_or_default();
        if let Some(bytes) = log.lines().filter_map(|l| l.strip_prefix("end ")).nth(pass) {
            return bytes.split_whitespace().next().unwrap().parse().unwrap();
        }
        assert!(start.elapsed() < PATIENCE, "{log}");
        read(f, pane);
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn equivalent_record_hints_keep_picture_ids_and_cursor() {
    let _lock = test_lock();
    let f =
        NamedFileServer::start_with(unique_test_dir(), "", &[("HERDR_TEST_WRITTEN_AUDIT", "1")]);
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #7] describe\n\nrows ready\n");
    let path = f.home.join(".claude/projects/sample/same.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, prompt()).unwrap();
    let mut peer = WsClient::connect(f.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut notify =
        |seq: u64, hint: Option<&Path>| {
            let reply=peer.request(&request("pane.report_agent_session",json!({
            "pane_id":pane,"source":"herdr:claude","agent":"claude","seq":seq,
            "agent_session_id":"same","agent_session_path":hint,"session_start_source":"startup"
        })));
            assert_eq!(reply["result"]["type"], "ok", "{reply}");
        };
    notify(1, None);
    let first = marked(&f, &pane)["prompt_pictures"].clone();
    assert!(audited_pass(&f, &pane, 0) >= prompt().len() as u64);
    for (pass, hint) in [(1, Some(path.as_path())), (2, None)] {
        notify(pass + 1, hint);
        assert_eq!(read(&f, &pane)["prompt_pictures"], first);
        assert!(audited_pass(&f, &pane, pass as usize) <= 64);
        assert_eq!(marked(&f, &pane)["prompt_pictures"], first);
    }
    let next = f.home.join("other.jsonl");
    fs::write(&next, "").unwrap();
    notify(4, Some(&next));
    let start = Instant::now();
    while !read(&f, &pane)["prompt_pictures"]
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(start.elapsed() < PATIENCE);
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        open(&f, &pane, &first[0]["id"])["error"]["code"],
        "file_unknown"
    );
}

#[test]
fn unchanged_partial_line_waits_for_growth() {
    let _lock = test_lock();
    let f =
        NamedFileServer::start_with(unique_test_dir(), "", &[("HERDR_TEST_WRITTEN_AUDIT", "1")]);
    let pane = f.pane();
    f.print(&pane, "\n❯ [Image #7] describe\n\nrows ready\n");
    let partial = format!("{}{}", " ".repeat(262144), prompt().trim_end());
    let path = report(&f, &pane, "first", 1, &partial);
    assert_eq!(audited_pass(&f, &pane, 0), partial.len() as u64);
    assert_eq!(audited_pass(&f, &pane, 1), 0);
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    marked(&f, &pane);
}

// Repeat the prompt in an unfinished record line, then finish it without
// changing the terminal. Only the first, unambiguous read may have a mark.
fn check_matching_record(agent: &str) {
    let _lock = test_lock();
    let f =
        NamedFileServer::start_with(unique_test_dir(), "", &[("HERDR_TEST_WRITTEN_AUDIT", "1")]);
    let pane = f.pane();
    let home = f.home.canonicalize().unwrap();
    let (path, row, screen) = match agent {
        "codex" => {
            let row = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
                {"type":"input_text","text":"<image name=[Image #1]>"},
                {"type":"input_image","image_url":format!("data:image/png;base64,{}",STANDARD.encode(picture()))},
                {"type":"input_text","text":"</image>"},
                {"type":"input_text","text":"[Image #1] Compare"}
            ]}});
            (
                home.join(".codex/sessions/2001/03/11/rollout-sample-same.jsonl"),
                row,
                "› [Image #1] Compare\n\n› ",
            )
        }
        "agy" => {
            let session = home.join(".gemini/antigravity-cli/brain/same");
            let upload = session.join(".user_uploaded/copy.png");
            fs::create_dir_all(upload.parent().unwrap()).unwrap();
            fs::write(&upload, picture()).unwrap();
            let row = json!({"type":"USER_INPUT","source":"USER_EXPLICIT",
                "content":"<USER_REQUEST>\nCompare\n</USER_REQUEST>",
                "media":[{"mime_type":"image/png","uri":upload}]});
            (
                session.join(".system_generated/logs/transcript_full.jsonl"),
                row,
                "> Compare\n  ▸ 📎 1 image(s)",
            )
        }
        _ => unreachable!(),
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = format!("{row}\n{}{row}", " ".repeat(262144));
    fs::write(&path, &record).unwrap();
    f.print(&pane, &format!("\n{screen}\n\nrows ready\n"));
    report_hint(&f, &pane, agent, "same", 1, None);
    let first = marked(&f, &pane);
    let marks = &first["prompt_pictures"];
    assert_eq!(marks.as_array().unwrap().len(), 1);
    assert!(audited_pass(&f, &pane, 0) >= record.len() as u64);
    for (pass, hint) in [(1, Some(path.as_path())), (2, None)] {
        report_hint(&f, &pane, agent, "same", pass + 1, hint);
        assert_eq!(&read(&f, &pane)["prompt_pictures"], marks);
        assert_eq!(audited_pass(&f, &pane, pass as usize), 0);
        assert_eq!(&read(&f, &pane)["prompt_pictures"], marks);
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    let start = Instant::now();
    loop {
        let next = read(&f, &pane);
        assert_eq!(next["text"], first["text"]);
        if next["prompt_pictures"] == json!([]) {
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{next}");
        thread::sleep(Duration::from_millis(25));
    }
    // The id still opens. An empty, reset index would also give no marks.
    assert_original(&f, &pane, &marks[0]["id"], 10);
}

#[test]
fn codex_hints_and_partial_appends_preserve_ids_until_matches_change() {
    check_matching_record("codex");
}

#[test]
fn agy_hints_and_partial_appends_preserve_ids_until_matches_change() {
    check_matching_record("agy");
}

#[path = "prompt_pictures/measure.rs"]
mod measure;

#[test]
fn identical_labels_only_bind_at_the_live_end_without_an_older_echo() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    let label = "❯ [Image #7] describe";
    let filler = "ordinary text to cover a continuity token\n";
    f.print(
        &pane,
        &format!(
            "\n{}{label}\n\n{}{label}\n\n{}rows ready\n",
            filler.repeat(30),
            filler.repeat(29),
            filler.repeat(10)
        ),
    );
    report(&f, &pane, "current", 1, &prompt());
    let id = marked(&f, &pane)["prompt_pictures"][0]["id"].clone();
    // The echoes are 31 physical rows apart. Put each one in the
    // same viewport position, and check the row content before the marks.
    let mut historical = Vec::new();
    for offset in [0, 31, 0] {
        let scrolled = f.request(
            "pane.scroll",
            json!({"pane_id":pane,"offset_from_bottom":offset}),
        );
        assert_eq!(
            scrolled["result"]["pane"]["scroll"]["offset_from_bottom"], offset,
            "{scrolled}"
        );
        for format in ["text", "ansi"] {
            for source in ["recent", "recent_unwrapped", "visible", "detection"] {
                let reply = f.request(
                    "pane.read",
                    json!({"pane_id":pane,"source":source,"format":format,
                    "lines":20,"named_files":true,"prompt_pictures":true}),
                );
                let read = &reply["result"]["read"];
                let text = read["text"].as_str().unwrap();
                assert_eq!(text.matches("[Image #7]").count(), 1, "{reply}");
                let scrolled = source == "visible" && offset != 0;
                assert_eq!(text.contains("rows ready"), !scrolled, "{reply}");
                assert!(read.get("effective_offset").is_none());
                if !scrolled && source != "detection" {
                    assert_eq!(read["prompt_pictures"][0]["id"], id, "{reply}");
                } else if read["prompt_pictures"] != json!([]) {
                    historical.push((source, format));
                }
            }
        }
    }
    assert!(historical.is_empty(), "unexpected marks in {historical:?}");
    for (lines, offset, echoes, visible) in
        [(24, 0, 1, true), (60, 0, 2, false), (40, 18, 1, false)]
    {
        let mut params = json!({"pane_id":pane,"source":"recent","format":"ansi","lines":lines,
            "offset_from_bottom":offset,"named_files":true,"prompt_pictures":true,"continuity":true});
        let mut reads = Vec::new();
        for continued in [false, true] {
            let reply = f.request("pane.read", params.clone());
            let read = &reply["result"]["read"];
            assert_eq!(read["effective_offset"], offset, "{reply}");
            assert_eq!(read["continued"].is_object(), continued, "{reply}");
            if !continued {
                let text = read["text"].as_str().unwrap();
                assert_eq!(text.matches("[Image #7]").count(), echoes, "{reply}");
                assert_eq!(text.contains("rows ready"), offset == 0);
                params["continue_from"] = read["continuity"]["token"].clone();
            }
            reads.push(read["prompt_pictures"].clone());
        }
        assert_eq!(reads[0], reads[1]);
        if visible {
            assert_eq!(reads[0][0]["id"], id);
        } else {
            assert_eq!(reads[0], json!([]), "offset {offset}");
        }
    }
}
