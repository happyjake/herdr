use super::*;

fn append(ws: &mut WsClient, pane: &str, line: &str) {
    let reply = ws.request(&request(
        "pane.send_input",
        json!({"pane_id":pane,"text":line,"keys":["Enter"]}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    let ready = ws.request(&request(
        "pane.wait_for_output",
        json!({
            "pane_id":pane,"source":"recent","lines":2,"timeout_ms":4000,
            "match":{"type":"substring","value":line}
        }),
    ));
    assert_eq!(ready["result"]["type"], "output_matched", "{ready}");
}

fn median(samples: &mut [i64]) -> f64 {
    samples.sort_unstable();
    let m = samples.len() / 2;
    (samples[m] + samples[m - 1]) as f64 / 2000.
}

#[test]
#[ignore = "paired release measurements on a persistent socket"]
fn prompt_picture_paired_pane_read_cost() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let pane = f.pane();
    let mut ws = WsClient::connect(f.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let mut rows: Vec<_> = (1..=999).map(|i| format!("Output row {i}")).collect();
    rows[998] = "❯ [Image #1] words".into();
    let body = rows.join("\n");
    fs::write(f.home.join("rows.pty"), format!("\n{body}")).unwrap();
    let command = r#"stty -echo; while IFS= read -r row; do case "$row" in reset*) cat "$HOME/rows.pty";; esac; printf '\n%s' "$row"; done"#;
    let started = ws.request(&request(
        "pane.send_input",
        json!({"pane_id":pane,"text":command,"keys":["Enter"]}),
    ));
    assert_eq!(started["result"]["type"], "ok", "{started}");
    append(&mut ws, &pane, "reset0");
    report(
        &f,
        &pane,
        "first",
        1,
        &prompt()
            .replace("#7] describe", "#1] words")
            .replace("[7]", "[1]"),
    );
    let base = json!({"pane_id":pane,"source":"recent_unwrapped","format":"ansi","lines":1000,
        "named_files":true,"named_commits":true,"named_folders":true,"continuity":true});
    let mut enabled = base.clone();
    enabled["prompt_pictures"] = true.into();
    let start = Instant::now();
    loop {
        let reply = ws.request(&request("pane.read", enabled.clone()));
        if reply["result"]["read"]["prompt_pictures"][0]["id"].is_string() {
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{reply}");
        thread::sleep(Duration::from_millis(20));
    }
    // Measure full replay and token-carrying polls separately. Reseed
    // before the single marked prompt can scroll out of the window.
    for (phase, (chained, changing)) in [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .enumerate()
    {
        let mut times = [Vec::new(), Vec::new()];
        let mut differences = Vec::new();
        let mut previous = String::new();
        let mut token = Value::Null;
        let mut continued = 0;
        for i in 0..1200 {
            if i == 0 || changing && i % 80 == 0 {
                let reset = format!("reset-{phase}-{i}");
                append(&mut ws, &pane, &reset);
                let full = ws.request(&request("pane.read", base.clone()));
                previous = full["result"]["read"]["text"].as_str().unwrap().to_owned();
                token = full["result"]["read"]["continuity"]["token"].clone();
                assert!(token.is_string());
                assert_eq!(previous.replace("\r\n", "\n"), format!("{body}\n{reset}"));
            }
            let tail = format!("Output row {}", 1001 + i % 80);
            if changing {
                append(&mut ws, &pane, &tail);
            }
            let mut next = None;
            // Alternate which read is first to see the new terminal revision.
            for flag in [i % 2, 1 - i % 2] {
                let mut params = if flag == 1 {
                    enabled.clone()
                } else {
                    base.clone()
                };
                if chained {
                    params["continue_from"] = token.clone();
                }
                let ask = json!({"id":"pair","method":"pane.read","params":params}).to_string();
                let start = Instant::now();
                ws.send(&ask);
                let raw = ws.read_raw(PATIENCE);
                times[flag].push(start.elapsed().as_nanos() as i64);
                let reply: Value = serde_json::from_str(&raw).unwrap();
                let read = &reply["result"]["read"];
                if flag == 1 {
                    assert_eq!(read["prompt_pictures"].as_array().unwrap().len(), 1)
                } else {
                    assert!(read.get("prompt_pictures").is_none())
                }
                let text = if let Some(parts) = read.get("continued") {
                    continued += 1;
                    assert_eq!(read["text"], "");
                    let covered = previous.split_once('\n').unwrap().1;
                    format!(
                        "{}{}{}",
                        parts["before"].as_str().unwrap(),
                        covered,
                        parts["after"].as_str().unwrap()
                    )
                } else {
                    read["text"].as_str().unwrap().to_owned()
                };
                let result = (text, read["continuity"]["token"].clone());
                if let Some(ref other) = next {
                    assert_eq!(&result, other)
                } else {
                    next = Some(result)
                }
            }
            let (text, issued) = next.unwrap();
            assert_eq!(text.lines().count(), 1000);
            assert_eq!(text != previous, changing);
            if changing {
                assert!(text.ends_with(&tail));
            }
            previous = text;
            token = issued;
            differences.push(times[1][i] - times[0][i]);
        }
        assert_eq!(continued, if chained { times[0].len() * 2 } else { 0 });
        eprintln!("chained={chained} changing={changing} continued={continued} 1000 rows, {} bytes, {} pairs: socket p50 off {:.3} us, on {:.3} us, paired delta {:.3} us",previous.len(),differences.len(),median(&mut times[0]),median(&mut times[1]),median(&mut differences));
    }
}

// Keep the response size and screen contents constant across record sizes.
// Each visible label is in a separate block. The first ten have pictures,
// all remaining labels are misses even with the largest record.
#[test]
#[ignore = "release socket timings across index sizes"]
fn prompt_picture_changing_window_by_index_size() {
    let _lock = test_lock();
    let f = NamedFileServer::start();
    let mut ws = WsClient::connect(f.server.as_ref().unwrap().ws_addr, TEST_TOKEN);
    let sizes = [10, 1000, 4096];
    let path = f.home.join("rows.pty");
    let panes = sizes.map(|size| {
        let pane = f.pane();
        let command = r#"stty -echo; while IFS= read -r row; do case "$row" in reset*) cat "$HOME/rows.pty";; esac; printf '\n%s' "$row"; done"#;
        let started = ws.request(&request(
            "pane.send_input",
            json!({"pane_id":pane,"text":command,"keys":["Enter"]}),
        ));
        assert_eq!(started["result"]["type"], "ok", "{started}");
        let mut record = String::new();
        for i in 1..=size {
            record.push_str(&claude_prompt(&format!("sample {i:05}"), 10));
        }
        report(&f, &pane, &format!("record-{size}"), 1, &record);
        fs::write(&path, format!("\n❯ [Image #1] sample {size:05}")).unwrap();
        append(&mut ws, &pane, "reset-ready");
        marked(&f, &pane);
        let params = json!({"pane_id":pane,"source":"recent_unwrapped","format":"ansi","lines":1000,
            "named_files":true,"named_commits":true,"named_folders":true,"continuity":true,"prompt_pictures":true});
        (pane, params)
    });
    for labels in [0usize, 1, 20, 128] {
        let mut rows: Vec<_> = (1..=999).map(|i| format!("Output row {i}")).collect();
        for i in 1..=labels {
            let n = if i <= 10 { i } else { 10000 + i };
            rows[749 + i] = format!("❯ [Image #1] sample {n:05}");
        }
        fs::write(&path, format!("\n{}", rows.join("\n"))).unwrap();
        let mut samples = sizes.map(|_| Vec::new());
        let mut differences = Vec::new();
        for batch in 0..3 {
            let mut tokens = panes.each_ref().map(|(pane, params)| {
                append(&mut ws, pane, &format!("reset-{labels}-{batch}"));
                let full = ws.request(&request("pane.read", params.clone()));
                let read = &full["result"]["read"];
                assert_eq!(read["text"].as_str().unwrap().lines().count(), 1000);
                assert_eq!(
                    read["prompt_pictures"].as_array().unwrap().len(),
                    labels.min(10)
                );
                read["continuity"]["token"].clone()
            });
            for i in 0..80 {
                // Rotate the three sizes on every change so load over
                // the run affects all indexes in the same time interval.
                let mut times = [0; 3];
                for step in 0..3 {
                    let slot = (80 * batch + i + step) % 3;
                    let (pane, base) = &panes[slot];
                    append(&mut ws, pane, &format!("Output tail {batch}-{i}"));
                    let mut params = base.clone();
                    params["continue_from"] = tokens[slot].clone();
                    let ask =
                        json!({"id":"timed","method":"pane.read","params":params}).to_string();
                    let start = Instant::now();
                    ws.send(&ask);
                    let raw = ws.read_raw(PATIENCE);
                    times[slot] = start.elapsed().as_nanos() as i64;
                    samples[slot].push(times[slot]);
                    let reply: Value = serde_json::from_str(&raw).unwrap();
                    let read = &reply["result"]["read"];
                    assert!(read["continued"].is_object(), "{reply}");
                    assert_eq!(
                        read["prompt_pictures"].as_array().unwrap().len(),
                        labels.min(10)
                    );
                    tokens[slot] = read["continuity"]["token"].clone();
                }
                differences.push(times[2] - times[0]);
            }
        }
        for (size, sample) in sizes.into_iter().zip(&mut samples) {
            eprintln!(
                "prompts={size} labels={labels} changing continued socket p50 {:.3} us",
                median(sample)
            );
        }
        let paired = median(&mut differences);
        eprintln!("labels={labels} paired 4096 minus 10 p50 {paired:.3} us, middle half {:.3} to {:.3} us",
            differences[60] as f64 / 1000., differences[179] as f64 / 1000.);
    }
}
