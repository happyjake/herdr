use super::*;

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
    let stand_in = StandIn::with_config(
        "[server]\nheadless_rows = 2000\n",
        &[
            ("CHANGE_TEST_EVERY_CHECKOUT", "1"),
            ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
        ],
    );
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
                    json!({"pane_id":pane,"source":"visible","named_files":true,"named_commits":flag}),
                );
                assert_eq!(value["result"]["type"], "pane_read");
                assert_eq!(
                    value["result"]["read"]["text"]
                        .as_str()
                        .unwrap()
                        .lines()
                        .count(),
                    2000
                );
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

    for count in [1000, 2000] {
        print(fixture, &pane, &hashes[..count].join(", "));
        for enabled in [false, true] {
            let mut times = Vec::new();
            for _ in 0..200 {
                let (reply, _, micros) = socket(
                    fixture,
                    "pane.read",
                    json!({
                        "pane_id":pane,"source":"recent_unwrapped","lines":1000,"named_files":true,
                        "named_commits":enabled
                    }),
                );
                let text = reply["result"]["read"]["text"].as_str().unwrap();
                let words = |line: &str| {
                    line.split(|ch: char| !ch.is_ascii_hexdigit())
                        .filter(|word| word.len() == 40)
                        .count()
                };
                assert!(
                    text.lines().map(words).any(|words| words == count),
                    "expected {count} words on one row, got {} at most",
                    text.lines().map(words).max().unwrap_or(0)
                );
                times.push(micros);
            }
            times.sort_unstable();
            eprintln!(
                "MEASURE unwrapped={count} named_commits={enabled} p50={}us p95={}us",
                (times[99] + times[100]) / 2,
                times[189]
            );
        }
    }

    fixture.request("pane.close", json!({"pane_id":pane}));
    let stall = stand_in.log.with_file_name("stall-message");
    fs::write(&stall, "").unwrap();
    let stalled = checkout(fixture, "stalled");
    let stalled_pane = fixture.pane_at(&stalled);
    let pid = super::review::stalled_confirmation(&stand_in, &stalled, &stalled_pane);
    let other_stalled = checkout(fixture, "also-stalled");
    let other_pane = fixture.pane_at(&other_stalled);
    let other_pid = super::review::stalled_confirmation(&stand_in, &other_stalled, &other_pane);
    assert!(alive(pid));
    assert!(alive(other_pid));
    let cold = checkout(fixture, "cold");
    fs::write(cold.join("base.txt"), "edited\n").unwrap();
    let changed_pane = fixture.pane_at(&cold);
    let (work, _, micros) = socket(
        fixture,
        "pane.work",
        json!({"pane_id":changed_pane,"count_only":true}),
    );
    assert_eq!(work["result"]["partial"], false, "{work}");
    assert_eq!(work["result"]["total"], 1, "{work}");
    eprintln!("MEASURE cold work during stalled confirmation first={micros}us");
    fs::remove_file(stall).unwrap();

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
            assert_eq!(open["result"]["file"]["size"], 1024 * 1024, "{open}");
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
