use super::*;

#[test]
fn work_drops_a_cached_repository_on_the_same_ask_changes_refuses_it() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let root = checkout(fixture, "outside");
    let named = root.join("base.txt").canonicalize().unwrap();
    name_file(fixture, &pane, &named);
    let first = listed_work(fixture, &pane, 1);
    let checkout_id = &section(&first, "outside")["checkout"]["id"];
    let file_id = &section(&first, "outside")["files"][0]["id"];

    fs::write(fixture.home.join("slow-named-walk"), "").unwrap();
    fs::remove_file(named).unwrap();
    let next = work(fixture, &pane, false);
    let changes = fixture.request(
        "pane.changes",
        json!({"pane_id":pane,"checkout_id":checkout_id}),
    );
    let open = fixture.request("pane.change.open", json!({"pane_id":pane,"id":file_id}));
    assert_eq!(code(&changes), "checkout_unknown", "{changes}");
    assert_eq!(code(&open), "change_unknown", "{open}");
    assert_eq!(names(&next), Vec::<&str>::new(), "{next}");
    assert_eq!(next["reason"], "no_checkout");
    assert_eq!(next["partial"], false);
    assert_eq!(next["total"], 0);
}

#[test]
fn work_rechecks_cached_file_rows_before_giving_out_their_ids() {
    let _lock = test_lock();
    let stand_in = stand_in(&[]);
    let fixture = &stand_in.fixture;
    let root = checkout(fixture, "own");
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested/report.txt"), "previous work\n").unwrap();
    fs::write(root.join("safe.txt"), "visible work\n").unwrap();
    let pane = fixture.pane_at(&root);
    let first = listed_work(fixture, &pane, 1);
    let old = &file(section(&first, "own"), "nested/report.txt")["id"];
    let refused = fixture.home.join(".ssh");
    fs::create_dir(&refused).unwrap();
    fs::write(refused.join("report.txt"), "fixture\n").unwrap();
    fs::rename(root.join("nested"), fixture.home.join("former-nested")).unwrap();
    std::os::unix::fs::symlink(refused, root.join("nested")).unwrap();

    let reply = work(fixture, &pane, false);
    let files = section(&reply, "own")["files"].as_array().unwrap();
    assert!(files.iter().all(|row| row["id"] != *old), "{reply}");
    assert_eq!(files.len(), 2, "{reply}");
    assert!(files.iter().any(|row| row["path"] == "safe.txt"));
    let opened = fixture.request("pane.change.open", json!({"pane_id":pane, "id":old}));
    assert_eq!(code(&opened), "change_refused");
}

#[test]
fn work_keeps_480_counted_changes_while_new_names_arrive_during_discovery() {
    let _lock = test_lock();
    let stand_in = stand_in(&[("HERDR_TEST_WORK_NAMED_WALK_DELAY", "1")]);
    let fixture = &stand_in.fixture;
    let pane = fixture.pane();
    let mut paths = Vec::new();
    let mut additions = Vec::new();
    for index in 0..8 {
        let root = fixture.home.join(format!("named-{index}"));
        repo(&root, "main");
        if index == 0 {
            for n in 0..3 {
                let path = root.join(format!("clean-{n}.txt"));
                fs::write(&path, "already committed\n").unwrap();
                additions.push(path);
            }
            commit(&root);
        }
        for n in 0..60 {
            let path = root.join(format!("row-{n}.txt"));
            fs::write(&path, "untracked\n").unwrap();
            paths.push(path.to_str().unwrap().to_owned());
        }
    }
    super::checkouts::name_files(fixture, &pane, &paths);
    assert_eq!(counted(fixture, &pane, 8)["total"], 480);
    fs::write(fixture.home.join("slow-named-walk"), "").unwrap();
    for path in additions {
        name_file(fixture, &pane, &path);
        let reply = work(fixture, &pane, true);
        assert_eq!(reply["total"], 480, "{reply}");
        assert_eq!(sections(&reply).len(), 8, "{reply}");
    }
    assert_eq!(counted(fixture, &pane, 8)["total"], 480);
}
