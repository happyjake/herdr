use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn sample(fixture: &NamedFileServer, pane: &str, phase: &str) -> u128 {
    let mut longest = 0;
    for method in [WORK, NAMED, READ] {
        let mut observations = Vec::with_capacity(200);
        for _ in 0..200 {
            let start = Instant::now();
            let result = ask(fixture, pane, method);
            observations.push(start.elapsed().as_micros());
            if phase == "reading" && method != READ {
                assert_eq!(state(&result), "reading");
            }
            if phase == "ready" && method != READ {
                assert_eq!(state(&result), "ready");
            }
        }
        observations.sort_unstable();
        longest = longest.max(observations[199]);
        eprintln!(
            "MEASURE {phase} {method} p50={}us p95={}us max={}us",
            (observations[99] + observations[100]) / 2,
            observations[189],
            observations[199]
        );
    }
    longest
}

fn rss_kib(pid: u32) -> u64 {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    assert!(output.status.success());
    std::str::from_utf8(&output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn ends(fixture: &NamedFileServer) -> Vec<(u64, u64)> {
    audit(fixture)
        .lines()
        .filter_map(|line| {
            let mut fields = line.strip_prefix("end ")?.split_ascii_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect()
}

#[test]
#[ignore = "release timing sample"]
fn measure_written_files() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(unique_test_dir(), "", &[AUDIT]);
    let root = fixture.home.join("checkout");
    let path = edited(&root);
    let pane = fixture.pane_at(&root);
    let executable = fixture.server.as_ref().unwrap();
    let pid = executable.child.child.process_id().unwrap();
    sample(&fixture, &pane, "none");
    let transcript = rollout(&fixture, "large");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    large_record(&transcript, &path);
    let baseline = rss_kib(pid);
    report_session(&fixture, &pane, "codex", "large", None, 1);
    let gate = hold(&fixture);
    ask(&fixture, &pane, NAMED);
    expect_record_open(&fixture, 0);
    let longest = sample(&fixture, &pane, "reading");
    let done = AtomicBool::new(false);
    let peak = thread::scope(|scope| {
        let probe = scope.spawn(|| {
            let mut peak = baseline;
            while !done.load(Ordering::Relaxed) {
                peak = peak.max(rss_kib(pid));
                thread::sleep(Duration::from_millis(3));
            }
            peak
        });
        fs::remove_file(gate).unwrap();
        let first = eventually(|| ends(&fixture).first().copied());
        done.store(true, Ordering::Relaxed);
        let peak = probe.join().unwrap();
        eprintln!(
            "MEASURE first bytes={} time={}us rss_before={baseline}KiB rss_peak={peak}KiB",
            first.0, first.1
        );
        peak
    });
    assert!(peak >= baseline);
    eprintln!("MEASURE longest while reading {longest}us");
    let more = format!(
        "{}\n",
        json!({"type":"response_item","payload":{"content":MARKER.repeat(1750)}})
    );
    let suffix = more.repeat(24);
    let mut out = fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    out.write_all(suffix.as_bytes()).unwrap();
    drop(out);
    let append = eventually(|| {
        ask(&fixture, &pane, NAMED);
        ends(&fixture)
            .into_iter()
            .find(|(bytes, _)| *bytes >= suffix.len() as u64 && *bytes < 2_000_000)
    });
    eprintln!(
        "MEASURE append payload={} bytes={} time={}us",
        suffix.len(),
        append.0,
        append.1
    );

    let parent = fixture.pane_at(&root);
    let owner = work::agent(&fixture, &parent);
    let mut family = vec![parent.clone()];
    for _ in 0..20 {
        family.push(work::started(&owner, &parent, &root));
    }
    owner.stop();
    for (member, pane) in family.iter().enumerate() {
        let id = format!("family-{member:02}");
        let record = rollout(&fixture, &id);
        let mut out = BufWriter::new(fs::File::create(record).unwrap());
        for index in 0..4096 {
            let path = if index == 4095 {
                path.clone()
            } else {
                root.join(format!("member-{member:02}-{index:04}.txt"))
            };
            out.write_all(codex_write(&path, &format!("event-{index}"), 1).as_bytes())
                .unwrap();
        }
        out.flush().unwrap();
        report_session(&fixture, pane, "codex", &id, None, 1);
    }
    let result = ready(&fixture, &parent, WORK);
    assert_eq!(sections(&result)[0]["agent"], 1);
    sample(&fixture, &parent, "ready");
}
