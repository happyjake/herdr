use super::*;

#[test]
fn scoped_index_alternating_readers_keep_each_panes_name_pass() {
    let _lock = test_lock();
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let log = base.join("names.log");
    let f = NamedFileServer::start_with(
        base,
        "",
        &[
            ("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS", "1"),
            ("HERDR_TEST_SEARCH_PASS_LOG", log.to_str().unwrap()),
        ],
    );
    let root = f.home.join("project");
    repo(&root, "main");
    let external = external(&f, "other");
    let first = f.pane_at(&root);
    let second = f.pane_at(&root);
    let by = agent(&f, &second);
    started(&by, &second, &external);
    by.stop();
    let mut targets = vec![];
    for pane in [first, second] {
        name_files(&f, &pane, &["base.txt".into()]);
        let file = id(&f, &pane, "base.txt");
        let level = complete(&f, "pane.tree", json!({"pane_id":pane}));
        assert_eq!(level["result"]["total"], 1, "{level}");
        targets.push((pane, file));
    }
    for (pane, file) in targets.iter().chain(&targets) {
        for (method, params) in [
            ("pane.tree", json!({"pane_id":pane})),
            ("pane.file.search", json!({"pane_id":pane,"query":"base"})),
            ("pane.file.related", json!({"pane_id":pane,"file_id":file})),
            (
                "pane.name.find",
                json!({"pane_id":pane,"file_id":file,"name":"base_name"}),
            ),
        ] {
            let reply = complete(&f, method, params);
            assert_eq!(reply["result"]["partial"], false, "{method} {reply}");
            assert!(reply["result"].get("reason").is_none(), "{method} {reply}");
        }
    }
    let log = fs::read_to_string(log).unwrap();
    assert_eq!(
        log.lines().filter(|line| *line == "names 1").count(),
        2,
        "{log}"
    );
}
