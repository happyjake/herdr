use super::*;
use serde_json::{json, Value};

struct Session {
    base: PathBuf,
    socket: PathBuf,
    server: SpawnedHerdr,
}

impl Session {
    fn start(base: &Path) -> Self {
        Self::named(base, "default")
    }

    fn named(base: &Path, name: &str) -> Self {
        let runtime = base.join("runtime");
        let socket = runtime.join("herdr.sock");
        let server = spawn_server_with_env(
            &base.join("config"),
            &runtime,
            &socket,
            &[
                ("PATH", "/usr/bin:/bin"),
                ("HERDR_TEST_WORKSPACE_IDS", "session"),
                ("HERDR_SESSION", name),
            ],
        );
        register_runtime_dir(&runtime);
        wait_for_api(&socket, Duration::from_secs(10));
        Self {
            base: base.to_owned(),
            socket,
            server,
        }
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let response = request(
            &self.socket,
            json!({"id":"ids", "method":method, "params":params}),
        );
        assert!(response.get("result").is_some(), "{response}");
        response["result"].clone()
    }

    fn stop(mut self) {
        self.call("server.stop", json!({}));
        self.server.child.wait().unwrap();
    }

    fn create(&self) -> String {
        let created = self.call("workspace.create", json!({"cwd":self.base}));
        let id = created["workspace"]["workspace_id"].as_str().unwrap();
        assert_eq!(created["root_pane"]["pane_id"], format!("{id}:p1"));
        id.to_owned()
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        cleanup_test_base(&self.0);
    }
}

#[test]
fn ordinary_ids_use_a_session_prefix_and_bijective_counter() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let session = Session::start(&base.0);
    let path = data_dir(&base.0).join("workspace-ids.json");
    session.call("workspace.list", json!({}));
    let block = fs::read_to_string(&path).expect("the server reserves its first block on startup");
    let first = session.create();
    assert_eq!(first.len(), 5, "{first}");
    assert!(first.starts_with('w') && first.ends_with('1'));
    assert!(first[1..4]
        .chars()
        .all(|c| "123456789ABCDEFGHJKMNPQRSTVWXYZ0".contains(c)));
    assert_eq!(session.create(), format!("{}2", &first[..4]));
    assert_eq!(fs::read_to_string(path).unwrap(), block);
    for alias in ["1-1", "w_1:p1"] {
        let pane = session.call("pane.get", json!({"pane_id":alias}));
        assert_eq!(pane["pane"]["pane_id"], format!("{first}:p1"));
    }
    session.stop();
}

#[test]
fn restart_keeps_the_prefix_but_never_reissues_a_closed_id() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let session = Session::start(&base.0);
    let kept = session.create();
    let closed = session.create();
    session.call("workspace.close", json!({"workspace_id":closed}));
    session.stop();

    let session = Session::start(&base.0);
    let pane = format!("{kept}:p1");
    assert_eq!(
        session.call("pane.get", json!({"pane_id":pane}))["pane"]["pane_id"],
        pane
    );
    let next = session.create();
    assert_eq!(next[..4], kept[..4]);
    assert_ne!(next, closed);
    session.stop();
}

fn data_dir(base: &Path) -> PathBuf {
    base.join("config").join(if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    })
}

#[test]
fn killed_server_cannot_replay_ids_from_an_older_layout() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let session = Session::start(&base.0);
    let kept = session.create();
    session.stop();
    let layout = data_dir(&base.0).join("session.json");
    let old = fs::read(&layout).unwrap();

    let mut session = Session::start(&base.0);
    let lost = session.create();
    let pid = session.server.child.process_id().unwrap();
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    session.server.child.wait().unwrap();
    drop(session);

    fs::write(layout, old).unwrap();
    let session = Session::start(&base.0);
    let next = session.create();
    assert_eq!(kept[..4], lost[..4]);
    assert_eq!(kept[..4], next[..4]);
    assert_ne!(next, lost);
    session.stop();
}

#[test]
fn handoff_keeps_open_panes_and_skips_the_source_block() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let mut session = Session::start(&base.0);
    let pane = format!("{}:p1", session.create());
    let closed = session.create();
    session.call("workspace.close", json!({"workspace_id":closed}));
    let _stop = StopTestServerOnDrop(session.socket.clone());
    session.call("server.live_handoff", json!({}));
    session.server.child.wait().unwrap();
    wait_for_api(&session.socket, Duration::from_secs(10));
    assert_eq!(
        session.call("pane.get", json!({"pane_id":pane}))["pane"]["pane_id"],
        pane
    );
    let next = session.create();
    assert_eq!(next[..4], closed[..4]);
    assert_ne!(next, closed);
    assert_ne!(next, format!("{}3", &closed[..4]));
}

fn check_recovery(damage: impl FnOnce(&Path)) {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let session = Session::start(&base.0);
    let kept = session.create();
    session.stop();

    let dir = data_dir(&base.0);
    let log = dir.join("herdr-server.log");
    fs::remove_file(&log).unwrap();
    damage(&dir.join("workspace-ids.json"));
    let session = Session::start(&base.0);
    let pane = format!("{kept}:p1");
    assert_eq!(
        session.call("pane.get", json!({"pane_id":pane}))["pane"]["pane_id"],
        pane
    );
    let next = session.create();
    assert_ne!(kept, next);
    assert_eq!(next.len(), 5, "{next}");
    assert!(next[1..]
        .chars()
        .all(|c| "123456789ABCDEFGHJKMNPQRSTVWXYZ0".contains(c)));
    session.stop();
    let log = fs::read_to_string(log).unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains("WARN") && line.contains("workspace ID")),
        "{log}"
    );
}

#[test]
fn missing_reservation_is_reported_and_open_ids_survive() {
    check_recovery(|path| fs::remove_file(path).unwrap());
}

#[test]
fn malformed_prefix_is_reported_and_open_ids_survive() {
    check_recovery(|path| {
        let mut state: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        state["prefix"] = json!("IOL");
        fs::write(path, state.to_string()).unwrap();
    });
}

#[test]
fn damaged_counter_is_reported_and_open_ids_survive() {
    check_recovery(|path| {
        let mut state: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        state["next"] = json!(2);
        fs::write(path, state.to_string()).unwrap();
    });
}

#[test]
fn failed_reservation_write_is_reported_and_open_ids_survive() {
    check_recovery(|path| fs::create_dir(path.with_extension("json.tmp")).unwrap());
}

#[test]
fn named_sessions_draw_independent_prefixes() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let mut ids = std::collections::HashSet::new();
    for name in ["alpha", "beta", "gamma"] {
        let session = Session::named(&base.0, name);
        let id = session.create();
        assert_eq!(&id[4..], "1");
        ids.insert(id);
        session.stop();
    }
    // Any pair can collide by chance. Check for a shared prefix across all three.
    assert!(ids.len() > 1);
}

#[test]
fn restore_reserves_saved_ids_before_assigning_missing_ones() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let session = Session::start(&base.0);
    session.create();
    session.create();
    session.create();
    session.stop();
    let dir = data_dir(&base.0);
    let saved: Value =
        serde_json::from_slice(&fs::read(dir.join("workspace-ids.json")).unwrap()).unwrap();
    let path = dir.join("session.json");
    let mut layout: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    layout["workspaces"][0]["id"] = Value::Null;
    layout["workspaces"][1]["id"] = saved["next_id"].clone();
    layout["workspaces"][2]["id"] = json!("w1ZC");
    fs::write(path, layout.to_string()).unwrap();

    let session = Session::start(&base.0);
    let restored = session.call("workspace.list", json!({}));
    let rows = restored["workspaces"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1]["workspace_id"], saved["next_id"]);
    assert_ne!(rows[0]["workspace_id"], saved["next_id"]);
    let pane = session.call("pane.get", json!({"pane_id":"w1ZC:p1"}));
    assert_eq!(pane["pane"]["pane_id"], "w1ZC:p1");
    let next = session.create();
    assert!(rows.iter().all(|row| row["workspace_id"] != next));
    session.stop();
}

#[test]
fn read_only_reservation_is_reported_and_open_ids_survive() {
    check_recovery(|path| {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    });
}

fn restore_through(base: &Scratch, counter: &str) -> (Session, String) {
    let session = Session::start(&base.0);
    let first = session.create();
    session.create();
    session.stop();

    let dir = data_dir(&base.0);
    let layout_path = dir.join("session.json");
    let mut layout: Value = serde_json::from_slice(&fs::read(&layout_path).unwrap()).unwrap();
    let stem = &first[..4];
    layout["workspaces"][0]["id"] = json!(format!("{stem}{counter}"));
    // A temporary workspace from an earlier run survived in this layout.
    layout["workspaces"][1]["id"] = json!("wZZZ1");
    fs::write(layout_path, layout.to_string()).unwrap();
    let session = Session::start(&base.0);
    session.call("workspace.list", json!({}));
    (session, stem.to_owned())
}

#[test]
fn failed_refill_cannot_reissue_an_id_after_restart() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    // The second block runs through 512 (F0). Restore its last ID so
    // the next creation must refill, without spawning hundreds of shells.
    let (session, stem) = restore_through(&base, "F0");
    let dir = data_dir(&base.0);
    let path = dir.join("workspace-ids.json");
    let saved = fs::read(&path).unwrap();
    let tmp = path.with_extension("json.tmp");
    fs::create_dir(&tmp).unwrap();
    let failed = session.create();
    assert_ne!(failed, "wZZZ1");
    fs::remove_dir(&tmp).unwrap();
    let another = session.create();
    assert_eq!(fs::read(&path).unwrap(), saved);
    for id in [&failed, &another] {
        session.call("workspace.close", json!({"workspace_id":id}));
    }
    session.stop();

    let session = Session::start(&base.0);
    let resumed = session.create();
    session.stop();
    assert_ne!(failed, resumed);
    assert_eq!(resumed, format!("{stem}G1"));
    assert_ne!(&failed[..4], stem);
    assert_eq!(&failed[4..], "1");
    assert_eq!(another, format!("{}2", &failed[..4]));
    let log = fs::read_to_string(dir.join("herdr-server.log")).unwrap();
    assert_eq!(log.matches("workspace ID reservation failed").count(), 1);
}

#[test]
fn exhausted_counter_moves_to_a_temporary_prefix_without_overflow() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    // One below usize::MAX leaves no room for another block.
    let last = if usize::BITS == 64 {
        "FZZZZZZZZZZZY"
    } else {
        "3ZZZZZY"
    };
    let (session, stem) = restore_through(&base, last);
    let temporary = session.create();
    assert_ne!(&temporary[..4], stem);
    assert_eq!(&temporary[4..], "1");
    assert_eq!(session.create(), format!("{}2", &temporary[..4]));
    let pane = format!("{stem}{last}:p1");
    assert_eq!(
        session.call("pane.get", json!({"pane_id":pane}))["pane"]["pane_id"],
        pane
    );
    session.stop();
}

#[test]
fn failed_refill_lock_leaves_the_saved_prefix_to_other_processes() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let (session, stem) = restore_through(&base, "F0");
    let lock = data_dir(&base.0).join(".workspace-ids.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(lock).unwrap();
    let temporary = session.create();
    session.stop();
    assert_ne!(&temporary[..4], stem);
    assert_eq!(&temporary[4..], "1");
}

#[test]
fn changed_prefix_leaves_both_disk_prefixes_alone() {
    let _lock = test_lock();
    let base = Scratch(unique_test_dir());
    let (session, stem) = restore_through(&base, "F0");
    let path = data_dir(&base.0).join("workspace-ids.json");
    let replacement = if stem == "wABC" { "XYZ" } else { "ABC" };
    let state = json!({"prefix":replacement, "next":513, "next_id":format!("w{replacement}G1")});
    fs::write(&path, state.to_string()).unwrap();
    let temporary = session.create();
    session.stop();
    assert_ne!(&temporary[..4], stem);
    assert_ne!(&temporary[1..4], replacement);
    assert_eq!(&temporary[4..], "1");
    assert_eq!(fs::read_to_string(path).unwrap(), state.to_string());
}
