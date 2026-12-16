use super::*;
use std::io::{BufRead, BufReader};

fn socket(fixture: &NamedFileServer, method: &str, params: Value) -> (Value, u128, u128) {
    let path = &fixture.server.as_ref().unwrap().socket_path;
    let mut stream = UnixStream::connect(path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let start = Instant::now();
    writeln!(stream, "{}", request(method, params)).unwrap();
    let mut reader = BufReader::new(stream);
    assert!(!reader.fill_buf().unwrap().is_empty());
    let first = start.elapsed().as_micros();
    let mut text = String::new();
    reader.read_line(&mut text).unwrap();
    let reply = serde_json::from_str(&text).unwrap();
    (reply, first, start.elapsed().as_micros())
}

/// Releases a real Git process after a fixed delay so both the first ask
/// and the settled reply can be measured from outside the stall.
fn delayed<T>(stall: Option<&Path>, run: impl FnOnce() -> T) -> T {
    if let Some(stall) = stall {
        fs::write(stall, "").unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(1500));
                fs::remove_file(stall).unwrap();
            });
            run()
        })
    } else {
        run()
    }
}

#[test]
#[ignore = "release timing sample"]
fn measure_named_commits() {
    let stand_in = stand_in(&[("CHANGE_TEST_SKIP_NICE_LOG", "1")]);
    let fixture = &stand_in.fixture;
    let own = checkout(fixture, "own");
    let middle = checkout(fixture, "middle");
    let big = checkout(fixture, "large");
    for i in 0..21_999 {
        fs::write(big.join(format!("tracked-{i:05}.txt")), "fixture\n").unwrap();
    }
    commit(&big);
    let hashes = many_commits(&big, 4998);
    assert_eq!(git(&big, &["ls-files"]).lines().count(), 22_000);
    assert_eq!(git(&big, &["rev-list", "--all", "--count"]).trim(), "5000");
    let pane = fixture.pane_at(&own);
    name_file(fixture, &pane, &big.join("base.txt"));
    name_file(fixture, &pane, &middle.join("base.txt"));

    let mut cursor = 0;
    for stalled in [false, true] {
        for count in [1, 8, 64] {
            let words = &hashes[cursor..cursor + count];
            cursor += count;
            let process_count = lane_calls(&stand_in).len();
            print(fixture, &pane, &words.join("\n"));
            let start = Instant::now();
            let stall = middle.join(".git/stall");
            let expected: std::collections::HashSet<_> = words.iter().cloned().collect();
            let completed = delayed(stalled.then_some(stall.as_path()), || loop {
                let reply = read(fixture, &pane, true, count + 2);
                let found: std::collections::HashSet<_> =
                    marks(&reply).iter().map(mark_text).collect();
                if expected.is_subset(&found) {
                    break Some(start.elapsed().as_millis());
                }
                if start.elapsed() >= Duration::from_secs(20) {
                    break None;
                }
                thread::sleep(Duration::from_secs(1));
            });
            let processes = lane_calls(&stand_in).len() - process_count;
            if let Some(ms) = completed {
                eprintln!("MEASURE confirmation stalled={stalled} hashes={count} marks={ms}ms git={processes}");
            } else {
                eprintln!("MEASURE confirmation stalled={stalled} hashes={count} NOT complete after 20 s git={processes}");
            }
        }
    }

    let window =
        |words: &[String]| format!("{}{}", "status waiting\n".repeat(1936), words.join("\n"));
    let words = &hashes[..64];
    print(fixture, &pane, &window(words));
    poll(|| {
        let reply = read(fixture, &pane, true, 2000);
        (marks(&reply).len() == 64).then_some(())
    });
    for stalled in [false, true] {
        let stall = middle.join(".git/stall");
        if stalled {
            let mut words = words.to_vec();
            words[0] = hashes[cursor].clone();
            print(fixture, &pane, &window(&words));
            fs::write(&stall, "").unwrap();
            let calls = lane_calls(&stand_in).len();
            poll(|| {
                read(fixture, &pane, true, 2000);
                lane_calls(&stand_in)
                    .into_iter()
                    .skip(calls)
                    .find(|line| line.contains(middle.to_str().unwrap()))
            });
        }
        let mut control = Vec::new();
        let mut enabled = Vec::new();
        for _ in 0..200 {
            for (flag, values) in [(false, &mut control), (true, &mut enabled)] {
                let (value, _, elapsed) = socket(
                    fixture,
                    "pane.read",
                    json!({"pane_id":pane,"source":"recent","lines":2000,"named_files":true,"named_commits":flag}),
                );
                assert_eq!(value["result"]["type"], "pane_read");
                values.push(elapsed);
            }
        }
        for (flag, values) in [(false, &mut control), (true, &mut enabled)] {
            values.sort_unstable();
            eprintln!(
                "MEASURE read stalled={stalled} named_commits={flag} p50={}us p95={}us",
                (values[99] + values[100]) / 2,
                values[189]
            );
        }
        if stalled {
            fs::remove_file(&stall).unwrap();
        }
    }

    let root = checkout(fixture, "preview");
    let pane = fixture.pane_at(&root);
    for stalled in [false, true] {
        let text = if stalled { b'b' } else { b'a' };
        for i in 0..199 {
            fs::write(root.join(format!("change-{i:03}.txt")), [text, b'\n']).unwrap();
        }
        fs::write(
            root.join("preview.txt"),
            [text, b'\n'].repeat(1024 * 1024 / 2),
        )
        .unwrap();
        commit(&root);
        let id = show(fixture, &pane, &tip(&root));
        let stall = root.join(".git/stall-diff-tree");
        let (listing, first, ready) = delayed(stalled.then_some(stall.as_path()), || {
            let start = Instant::now();
            let (result, _, first) = socket(
                fixture,
                "pane.commit.files",
                json!({"pane_id":pane,"id":id}),
            );
            let listing = if result["result"]["pending"] == true {
                files(fixture, &pane, &id)
            } else {
                result["result"].clone()
            };
            (listing, first, start.elapsed().as_micros())
        });
        assert_eq!(listing["total"], 200);
        eprintln!("MEASURE commit_files stalled={stalled} first={first}us ready={ready}us");
        let file_id = &file(&listing, "preview.txt")["id"];
        let stall = stand_in.log.with_file_name("stall-message");
        let (first_byte, first, last) = delayed(stalled.then_some(stall.as_path()), || {
            let start = Instant::now();
            let open = json!({"pane_id":pane,"file_id":file_id});
            let (first, first_byte, first_us) = socket(fixture, "pane.file.open", open.clone());
            let open = if first["error"]["code"] == "file_busy" {
                poll(|| {
                    let (reply, _, _) = socket(fixture, "pane.file.open", open.clone());
                    (reply["error"]["code"] != "file_busy").then_some(reply)
                })
            } else {
                first
            };
            let version = &open["result"]["file"]["version"];
            assert_eq!(open["result"]["file"]["size"], 1024 * 1024);
            let mut offset = 0;
            for eof in [false, true] {
                let chunk = poll(|| {
                    let (reply, _, _) = socket(
                        fixture,
                        "pane.file.chunk",
                        json!({"pane_id":pane,"file_id":file_id,"version":version,"offset":offset}),
                    );
                    (reply["error"]["code"] != "file_busy").then_some(reply)
                });
                assert_eq!(chunk["result"]["eof"], eof, "{chunk}");
                offset += STANDARD
                    .decode(chunk["result"]["bytes_b64"].as_str().unwrap())
                    .unwrap()
                    .len();
            }
            assert_eq!(offset, 1024 * 1024);
            (first_byte, first_us, start.elapsed().as_micros())
        });
        eprintln!("MEASURE commit_open stalled={stalled} first_byte={first_byte}us first={first}us last_chunk={last}us");
    }
}
