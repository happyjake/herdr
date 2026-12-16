//! Opt-in release benchmarks using the same requests as the socket proofs.

use super::*;

const SAMPLES: usize = 200;

fn timed(fixture: &NamedFileServer, method: &str, params: &Value) -> (Value, Duration) {
    let start = Instant::now();
    let result = fixture.request(method, params.clone());
    (result, start.elapsed())
}

fn milliseconds(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}

fn samples(label: &str, mut call: impl FnMut() -> Duration) {
    let mut times: Vec<_> = (0..SAMPLES).map(|_| call()).collect();
    times.sort_unstable();
    let median = (milliseconds(times[99]) + milliseconds(times[100])) / 2.0;
    eprintln!(
        "{label} n={SAMPLES} median={median:.3}ms p95={:.3}ms",
        milliseconds(times[189])
    );
}

fn tree_samples(fixture: &NamedFileServer, params: Value, label: &str) {
    samples(label, || {
        let (reply, elapsed) = timed(fixture, "pane.tree", &params);
        assert_eq!(reply["result"]["partial"], false, "{reply}");
        elapsed
    });
}

#[test]
#[ignore = "release benchmark"]
fn measure_tree_levels_and_flat_walk() {
    let _lock = test_lock();
    let probe = stand_in(&[
        ("CHANGE_TEST_SKIP_NICE_LOG", "1"),
        ("HERDR_LOG", "herdr::api::named_files::changes::tree=debug"),
    ]);
    let fixture = &probe.fixture;
    let root = checkout(fixture, "checkout");
    let deep = "a/b/c/d/e/f/g/h";
    for n in 0..5_000 {
        write(&root, &format!("wide/entry-{n:06}.txt"), "tracked\n");
    }
    for n in 0..500 {
        write(&root, &format!("{deep}/entry-{n:06}.txt"), "tracked\n");
    }
    for n in 0..194_499 {
        let path = root.join(format!("population/item-{n:06}.txt"));
        if n == 0 {
            fs::create_dir(path.parent().unwrap()).unwrap();
        }
        fs::write(path, "tracked\n").unwrap();
    }
    git(&root, &["add", "-A"]);
    let total = git(&root, &["ls-files", "-z"])
        .bytes()
        .filter(|&byte| byte == 0)
        .count();
    assert_eq!(total, 200_000);
    let pane = fixture.pane_at(&root);
    let root_params = json!({"pane_id":pane});
    let start = Instant::now();
    let (first, elapsed) = timed(fixture, "pane.tree", &root_params);
    assert_eq!(first["result"]["partial"], true, "{first}");
    let first_whole = until(|| {
        let (reply, _) = timed(fixture, "pane.tree", &root_params);
        (reply["result"]["partial"] == false).then(|| reply["result"].clone())
    });
    eprintln!(
        "tree cold first={:.3}ms whole={:.3}ms",
        milliseconds(elapsed),
        milliseconds(start.elapsed())
    );
    assert_eq!(first_whole["total"], 4, "{first_whole}");
    let folder = |level: &Value, name: &str| {
        level["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap()["id"]
            .clone()
    };
    let wide = json!({"pane_id":pane,"folder_id":folder(&first_whole, "wide")});
    assert_eq!(level(fixture, wide.clone())["total"], 5_000);
    let mut parent = first_whole;
    let mut deep_params = Value::Null;
    for part in deep.split('/') {
        deep_params = json!({"pane_id":pane,"folder_id":folder(&parent, part)});
        parent = level(fixture, deep_params.clone());
    }
    assert_eq!(parent["total"], 500);
    let before = lane_calls(&probe).len();
    tree_samples(fixture, root_params.clone(), "tree root");
    tree_samples(fixture, wide, "tree 5,000 entries");
    tree_samples(fixture, deep_params, "tree eight levels down");
    assert_eq!(lane_calls(&probe).len(), before, "{}", probe.calls());

    let flat = fixture.home.join("flat");
    for n in 0..5_000 {
        write(&flat, &format!("entry-{n:06}.txt"), "flat\n");
    }
    let flat_id = name_folder(fixture, &pane, "~/flat/");
    let flat_params = json!({"pane_id":pane,"folder_id":flat_id});
    assert_eq!(level(fixture, flat_params.clone())["total"], 5_000);
    let (cached, elapsed) = timed(fixture, "pane.tree", &flat_params);
    assert_eq!(cached["result"]["total"], 5_000, "{cached}");
    let config = &fixture.server.as_ref().unwrap().config_home;
    // The socket harness and the server can have different build profiles.
    let duration = ["herdr", "herdr-dev"]
        .into_iter()
        .filter_map(|app| fs::read_to_string(config.join(app).join("herdr-server.log")).ok())
        .find_map(|log| {
            log.lines()
                .find(|line| line.contains("read flat folder"))
                .map(str::to_owned)
        })
        .expect("flat walk timing was not logged");
    eprintln!(
        "flat job {duration}; cached reply={:.3}ms",
        milliseconds(elapsed)
    );

    write(&root, "new.txt", "new\n");
    git(&root, &["add", "--", "new.txt"]);
    let stall = write(&root, ".git/stall-index", "");
    let (first, mut longest) = timed(fixture, "pane.tree", &root_params);
    assert_eq!(first["result"]["partial"], true);
    until(|| (lane_calls(&probe).len() > before).then_some(()));
    for _ in 0..20 {
        let (reply, elapsed) = timed(fixture, "pane.tree", &root_params);
        assert_eq!(reply["result"]["partial"], true);
        longest = longest.max(elapsed);
    }
    fs::remove_file(stall).unwrap();
    eprintln!("stalled index longest reply={:.3}ms", milliseconds(longest));
}

#[test]
#[ignore = "release benchmark"]
fn measure_tree_read_window() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let root = checkout(&fixture, "own");
    let other = checkout(&fixture, "other");
    let pane = fixture.pane_at(&root);
    let reporter = agent(&fixture, &pane);
    started(&reporter, &pane, &other);
    reporter.stop();
    checkouts(&fixture, &pane);
    let mut window = Vec::new();
    for n in 0..40 {
        let path = format!("folder-{n:02}");
        fs::create_dir(root.join(&path)).unwrap();
        window.push(format!("./{path}/"));
        let path = format!("relative-{n:02}.txt");
        write(&other, &path, "fallback\n");
        window.push(path);
    }
    print(&fixture, &pane, &window.join("\n"));
    let params = json!({"pane_id":pane,"source":"recent","named_files":true,"named_folders":true,"lines":110});
    let (reply, _) = timed(&fixture, "pane.read", &params);
    let window = &reply["result"]["read"];
    let tree = window.get("folders").is_some();
    if tree {
        assert_eq!(
            window["folders"].as_array().map(Vec::len),
            Some(40),
            "{reply}"
        );
        assert_eq!(
            window["files"].as_array().map(Vec::len),
            Some(40),
            "{reply}"
        );
    } else {
        assert_eq!(window["files"], json!([]), "{reply}");
    }
    let label = if tree {
        "pane.read tree"
    } else {
        "pane.read base"
    };
    samples(label, || {
        let (reply, elapsed) = timed(&fixture, "pane.read", &params);
        assert_eq!(reply["result"]["type"], "pane_read", "{reply}");
        elapsed
    });
}

#[test]
#[ignore = "release benchmark"]
fn measure_tree_read_with_two_hundred_misses() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_READ_COUNTS", "1")],
    );
    let own = checkout(&fixture, "own");
    let pane = fixture.pane_at(&own);
    let reporter = agent(&fixture, &pane);
    for n in 0..4 {
        let root = checkout(&fixture, &format!("child-{n}"));
        started(&reporter, &pane, &root);
    }
    reporter.stop();
    checkouts(&fixture, &pane);
    let mut window = String::from("base.txt\n");
    for n in 0..200 {
        window.push_str(&format!("missing-{n:03}.txt\n"));
    }
    print(&fixture, &pane, &window);
    let params = json!({"pane_id":pane,"source":"recent","named_files":true,"lines":240});
    let (reply, cold) = timed(&fixture, "pane.read", &params);
    assert_eq!(reply["result"]["type"], "pane_read", "{reply}");
    let local = reply["result"]["read"]["files"]
        .as_array()
        .map_or(0, Vec::len);
    eprintln!(
        "200 misses, four roots, cold={:.3}ms local_marks={local}",
        milliseconds(cold)
    );
    if let Ok(counts) = fs::read_to_string(fixture.home.join("named-read-counts")) {
        eprintln!(
            "200 misses, four roots, cold probes={}",
            counts.lines().last().unwrap()
        );
    }
    samples("200 misses, four roots", || {
        let (reply, elapsed) = timed(&fixture, "pane.read", &params);
        assert_eq!(
            reply["result"]["read"]["files"].as_array().map(Vec::len),
            Some(local)
        );
        elapsed
    });
}
