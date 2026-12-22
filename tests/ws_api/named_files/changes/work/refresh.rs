use super::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

fn refreshes_after_edit(count_only: bool, own: bool, poll: Duration) {
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let root = fixture.home.join("own");
    repo(&root, "main");
    let pane = fixture.pane_at(&root);
    let target = if own {
        root
    } else {
        let child = fixture.home.join("started");
        repo(&child, "main");
        let by = agent(fixture, &pane);
        started(&by, &pane, &child);
        child
    };
    let name = if own { "own" } else { "started" };
    let ready = work_until(fixture, &pane, count_only, |reply| {
        reply["partial"] == false && sections(reply).len() == if own { 1 } else { 2 }
    });
    let mut params = json!({"pane_id":pane,"count_only":count_only});
    if !own {
        params["checkout_id"] = section(&ready, name)["checkout"]["id"].clone();
    }
    let changes = || fixture.request("pane.changes", params.clone())["result"].clone();
    assert_eq!(section(&ready, name)["total"], 0, "{ready}");
    assert_eq!(changes()["total"], 0);
    lane_quiet(&stand_in);
    let editing_before = Duration::from_secs(3);
    thread::sleep(poll - editing_before);
    fs::write(target.join("base.txt"), "edited before the poll\n").unwrap();
    thread::sleep(editing_before);

    let stall = base(&stand_in).join(format!("stall-status-{name}"));
    fs::write(&stall, "").unwrap();
    let first = work(fixture, &pane, count_only);
    let ordinary = changes();
    assert_eq!(
        section(&first, name)["total"],
        ordinary["total"],
        "{first}, {ordinary}"
    );
    assert_eq!(ordinary["total"], 0, "{ordinary}");
    assert!(section(&first, name)["age_ms"].as_u64().unwrap() >= poll.as_millis() as u64);
    assert_eq!(ordinary["retry_ms"], 500, "{ordinary}");
    assert_eq!(first["partial"], true, "{first}");
    assert_eq!(first["retry_ms"], ordinary["retry_ms"], "{first}");
    fs::remove_file(stall).unwrap();

    // The read that the poll started brings the edit. Until it ends, each
    // reply asks for another retry.
    let refreshed = until(|| {
        thread::sleep(Duration::from_millis(500));
        let reply = work(fixture, &pane, count_only);
        if section(&reply, name)["total"] == 0 {
            assert_eq!(reply["partial"], true, "{reply}");
            return None;
        }
        Some(reply)
    });
    let mut ordinary = changes();
    assert_eq!(section(&refreshed, name)["total"], 1, "{refreshed}");
    assert_eq!(refreshed["partial"], false, "{refreshed}");
    assert!(refreshed.get("retry_ms").is_none(), "{refreshed}");
    // The comparison read was queued behind pane.work on the same checkout.
    // Sample both at the retry, and let the comparison follow its own retry
    // if its turn on the lane took longer.
    let compare_until = Instant::now() + Duration::from_secs(20);
    while ordinary["total"] != 1 {
        assert_eq!(ordinary["retry_ms"], 500, "{ordinary}");
        assert!(
            Instant::now() < compare_until,
            "NOT complete after 20 s: {ordinary}"
        );
        thread::sleep(Duration::from_millis(500));
        ordinary = changes();
    }
    if !count_only {
        assert_eq!(section(&refreshed, name)["files"][0]["path"], "base.txt");
    }
    eprintln!(
        "MEASURE edit 3 s before {} s poll, count_only={count_only}, own={own}: first total 0 age {} ms, retry total 1 age {} ms",
        poll.as_secs(), section(&first, name)["age_ms"], section(&refreshed, name)["age_ms"],
    );
}

#[test]
fn work_expired_own_count_catches_the_edit_on_the_chip_retry() {
    let _lock = test_lock();
    refreshes_after_edit(true, true, Duration::from_secs(15));
}

#[test]
fn work_expired_own_list_catches_the_edit_on_the_sheet_retry() {
    let _lock = test_lock();
    refreshes_after_edit(false, true, Duration::from_secs(5));
}

#[test]
fn work_expired_started_count_catches_the_edit_on_the_retry() {
    let _lock = test_lock();
    refreshes_after_edit(true, false, Duration::from_secs(15));
}

#[test]
fn work_list_reads_a_newly_named_checkout_once() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "named");
    name_file(fixture, &pane, &root.join("base.txt"));
    let list = listed_work(fixture, &pane, 1);
    assert_eq!(section(&list, "named")["files"][0]["path"], "base.txt");
    lane_quiet(&stand_in);
    assert_eq!(
        status_reads(&stand_in, "named"),
        1,
        "{:#?}",
        lane_calls(&stand_in)
    );
}

#[test]
fn work_list_read_of_a_named_checkout_ends_with_the_list_lease() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "named");
    name_file(fixture, &pane, &root.join("base.txt"));
    let stall = base(&stand_in).join("stall-status-named");
    fs::write(&stall, "").unwrap();
    work_until(fixture, &pane, false, |_| {
        status_reads(&stand_in, "named") > 0
    });
    let child = stand_in.child_matching(0, |line| {
        line.contains("/named ") && line.contains(" status ")
    });
    // A list request holds its read for five seconds, a count for eighteen.
    let start = Instant::now();
    while alive(child) {
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "the read outlived the list request's lease"
        );
        thread::sleep(Duration::from_millis(50));
    }
    fs::remove_file(stall).unwrap();
}

#[test]
fn work_list_takes_the_place_of_a_waiting_count() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("CHANGE_TEST_LOG_ENDS", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let by = agent(fixture, &pane);
    for name in ["first", "second"] {
        started(&by, &pane, &checkout(fixture, name));
    }
    by.stop();
    let stall = base(&stand_in).join("stall-status");
    fs::write(&stall, "").unwrap();
    // Work reads use two places, so one of the three counts has to wait.
    work(fixture, &pane, true);
    let waiting = until(|| {
        let idle: Vec<_> = ["own", "first", "second"]
            .into_iter()
            .filter(|name| status_reads(&stand_in, name) == 0)
            .collect();
        (idle.len() == 1).then(|| idle[0])
    });
    work(fixture, &pane, false);
    fs::remove_file(stall).unwrap();
    listed_work(fixture, &pane, 3);
    lane_quiet(&stand_in);
    assert_eq!(
        status_reads(&stand_in, waiting),
        1,
        "{:#?}",
        calls_to(&stand_in, 0, waiting)
    );
}

fn send(fixture: &NamedFileServer, method: &str, params: Value) -> UnixStream {
    let mut socket = UnixStream::connect(&fixture.server.as_ref().unwrap().socket_path).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(socket, "{}", request(method, params)).unwrap();
    socket
}

fn receive(socket: UnixStream) -> Value {
    let mut reply = String::new();
    BufReader::new(socket).read_line(&mut reply).unwrap();
    serde_json::from_str::<Value>(&reply).unwrap()["result"].take()
}

// A client refuses a whole reply that shows an uncounted section `pending`
// leaves out, so a read stopped during the request must not produce one.
#[test]
fn work_counts_a_section_whose_read_was_stopped_as_pending() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane_at(&checkout(fixture, "own"));
    let by = agent(fixture, &pane);
    let child = started(&by, &pane, &checkout(fixture, "child"));
    by.stop();
    let others = ["one", "two"].map(|name| {
        let root = checkout(fixture, name);
        (fixture.pane_at(&root), root.join(".git/stall"))
    });
    let count = base(&stand_in).join("stall-status-child");
    let own_facts = base(&stand_in).join("stall-worktrees-own");
    let list = |pane: &str| send(fixture, "pane.changes", json!({"pane_id":pane}));
    let end = Instant::now() + Duration::from_secs(40);
    for attempt in 1.. {
        assert!(
            Instant::now() < end,
            "no reply overlapped the stop in {attempt} attempts"
        );
        // A new configuration makes every kept answer stale, so each request
        // waits for the facts of its own checkout.
        fixture.reload(&format!("extra_secrets = ['unused-{attempt}']"));
        let stalls = [&count, &own_facts, &others[0].1, &others[1].1];
        for stall in stalls {
            fs::write(stall, "").unwrap();
        }
        let before = lane_calls(&stand_in).len();
        work(fixture, &pane, true);
        let read = until(|| {
            calls_to(&stand_in, before, "child")
                .iter()
                .find(|call| call.contains(" status "))
                .and_then(|call| call.split('\t').next()?.parse::<i32>().ok())
        });
        // Two lists take the last places in the lane.
        let mut lists: Vec<_> = others.iter().map(|(pane, _)| list(pane)).collect();
        until(|| {
            ["one", "two"]
                .iter()
                .all(|name| !calls_to(&stand_in, before, name).is_empty())
                .then_some(())
        });

        // While this request waits for its own checkout, the child's list
        // takes the place of the count that has shown its header.
        let start = Instant::now();
        let asked = send(
            fixture,
            "pane.work",
            json!({"pane_id":pane,"count_only":true}),
        );
        thread::sleep(Duration::from_millis(60));
        let running = alive(read);
        lists.push(list(&child));
        while alive(read) && start.elapsed() < Duration::from_millis(220) {
            thread::sleep(Duration::from_millis(2));
        }
        let stopped = running && !alive(read);
        thread::sleep(Duration::from_millis(5));
        fs::remove_file(&own_facts).unwrap();
        let reply = receive(asked);
        checked(&reply);
        if stopped && uncounted(&reply).contains(&"child") {
            break;
        }
        lists.into_iter().for_each(|list| drop(receive(list)));
        for stall in &stalls {
            let _ = fs::remove_file(stall);
        }
        super::super::checkouts::settled_calls(&stand_in, 0);
    }
}
