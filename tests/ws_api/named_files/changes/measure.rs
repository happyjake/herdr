use super::*;

fn timed(fixture: &NamedFileServer, method: &str, params: Value) -> (Value, u128) {
    let start = Instant::now();
    let reply = fixture.request(method, params);
    (reply, start.elapsed().as_millis())
}

/// Asks like the app: again 500 ms after each partial reply.
fn complete(stand_in: &StandIn, method: &str, params: Value, label: &str) -> Value {
    let calls = lane_calls(stand_in).len();
    let start = Instant::now();
    let mut replies = Vec::new();
    loop {
        let (reply, ms) = timed(&stand_in.fixture, method, params.clone());
        let partial = reply["result"]["partial"] == true;
        replies.push(format!("{ms}ms{}", if partial { "(partial)" } else { "" }));
        if partial && start.elapsed() >= Duration::from_secs(20) {
            thread::sleep(Duration::from_millis(400));
            let git = lane_calls(stand_in).len() - calls;
            eprintln!(
                "MEASURE {label}: NOT complete after 20 s, {} replies, lane git processes {git}",
                replies.len()
            );
            return reply["result"].clone();
        }
        if !partial {
            // The time is taken when the complete reply arrives; the pause
            // only lets the lane's git processes settle before they are counted.
            let took = start.elapsed().as_millis();
            thread::sleep(Duration::from_millis(400));
            let git = lane_calls(stand_in).len() - calls;
            eprintln!(
                "MEASURE {label}: complete after {took} ms, replies [{}], lane git processes {git}",
                replies.join(", ")
            );
            return reply["result"].clone();
        }
        thread::sleep(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "manual timing sample"]
fn measure_file_search_on_a_big_checkout() {
    let _lock = test_lock();
    let stand_in = StandIn::start();
    let (root, pane) = stand_in.checkout("one");
    for n in 0..22_000 {
        write(
            &root,
            &format!(
                "pkg/mod_{:02}/sub_{}/component_{n:05}.ts",
                n / 1000,
                (n / 100) % 10
            ),
            "tracked\n",
        );
    }
    commit(&root);
    for k in 0..210 {
        write(&root, "pkg/hot.ts", &format!("revision {k}\n"));
        write(
            &root,
            &format!("pkg/peer_{:02}.ts", k % 15),
            &format!("revision {k}\n"),
        );
        git(&root, &["add", "--", "pkg"]);
        git(&root, &["commit", "-qm", "hot"]);
    }
    for n in 0..25 {
        write(
            &root,
            &format!(
                "pkg/mod_{:02}/sub_0/component_{:05}.ts",
                n % 22,
                (n % 22) * 1000
            ),
            "edited\n",
        );
    }
    let fixture = &stand_in.fixture;
    let search = |query: &str, label: &str| {
        complete(
            &stand_in,
            "pane.file.search",
            json!({"pane_id":pane,"query":query}),
            label,
        )
    };
    search("component_00042", "cold search");
    for query in [
        "c",
        "co",
        "com",
        "comp",
        "compo",
        "compon",
        "componen",
        "component",
        "component_1",
        "component_12",
    ] {
        let calls = lane_calls(&stand_in).len();
        let (reply, ms) = timed(
            fixture,
            "pane.file.search",
            json!({"pane_id":pane,"query":query}),
        );
        eprintln!(
            "MEASURE typed {query:?}: {ms} ms partial {} git {}",
            reply["result"]["partial"],
            lane_calls(&stand_in).len() - calls
        );
    }
    write(&root, "pkg/added-later.ts", "new\n");
    git(&root, &["add", "--", "pkg/added-later.ts"]);
    search("added-later", "first search after git add");
    let hot = search("pkg/hot.ts", "hot lookup");
    let id = hot["files"][0]["id"].clone();
    assert!(id.is_string(), "{hot}");
    let related = complete(
        &stand_in,
        "pane.file.related",
        json!({"pane_id":pane,"file_id":id}),
        "related cold",
    );
    eprintln!(
        "MEASURE related cold together entries: {}",
        related["together"].as_array().map_or(0, Vec::len)
    );
    complete(
        &stand_in,
        "pane.file.related",
        json!({"pane_id":pane,"file_id":id}),
        "related warm",
    );
    thread::sleep(Duration::from_secs(31));
    search("component_00043", "search after a routine policy refresh");
}
