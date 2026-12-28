use super::harness::*;
use serde_json::{json, Value};

fn spawn_isolated(base: &Path, socket: &Path, config: &str) -> SpawnedHerdr {
    let directory = toml::Value::String(base.join("worktrees").display().to_string());
    spawn_herdr_with_config_and_home(
        &base.join("config"), &base.join("runtime"), socket, None,
        &format!("onboarding = false\n[update]\nversion_check = false\nmanifest_check = false\n[worktrees]\ndirectory = {directory}\n{config}"),
        Some(&base.join("home")),
    )
}

struct Session {
    base: PathBuf,
    socket: PathBuf,
    server: Option<SpawnedHerdr>,
    pane: String,
}

impl Session {
    fn new(config: &str) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = PathBuf::from(format!("{}-{id}", unique_test_dir().display()));
        let socket = base.join("runtime/herdr.sock");
        let server = spawn_isolated(&base, &socket, config);
        wait_for_socket(&socket, Duration::from_secs(10));
        let created = run_cli_json(
            &socket,
            &["workspace", "create", "--cwd", base.to_str().unwrap()],
        );
        Self {
            pane: created["result"]["root_pane"]["pane_id"]
                .as_str()
                .unwrap()
                .into(),
            base,
            socket,
            server: Some(server),
        }
    }

    fn plan(&self) -> Value {
        run_cli_json(&self.socket, &["auto-close", "plan"])["result"]["plan"].clone()
    }

    fn request(&self, method: &str, params: Value) -> Value {
        let response = send_request(
            &self.socket,
            &json!({"id":"auto-close", "method":method, "params":params}).to_string(),
        );
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }

    fn reports(&self) -> Vec<Value> {
        fs::read_to_string(
            self.base
                .join("config")
                .join(app_dir_name())
                .join("logbook.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["type"] == "would_close")
        .collect()
    }

    fn closes(&self) -> Vec<Value> {
        fs::read_to_string(
            self.base
                .join("config")
                .join(app_dir_name())
                .join("logbook.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["type"] == "pane_closed")
        .collect()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.server.take());
        cleanup_test_base(&self.base);
    }
}

#[test]
fn auto_close_reports_at_the_shell_age_without_closing_or_repeating() {
    let session = Session::new(
        "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 3\npass_floor_secs = 1\n",
    );
    let mut plan = Value::Null;
    assert!(
        wait_until(Duration::from_secs(3), Duration::from_millis(50), || {
            plan = session.plan();
            plan["spared"][0]["exemption"] == "too-young"
        }),
        "{plan}"
    );
    assert!(session.reports().is_empty());
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || !session.reports().is_empty()
    ));
    let plan = session.plan();
    let candidate = &plan["candidates"][0];
    assert_eq!(candidate["pane_id"], session.pane);
    assert_eq!(candidate["kind"], "plain-shell");
    assert_eq!(candidate["reason"], "plain-shell");
    assert_eq!(candidate["action"], "close");
    assert!(candidate["age_secs"].as_u64().unwrap() >= 3);
    thread::sleep(Duration::from_secs(3));
    let lines = session.reports();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["by"], "desk");
    assert_eq!(lines[0]["reason"], "plain-shell");
    assert_eq!(
        session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["pane_id"],
        session.pane
    );
    assert_eq!(
        session.request("ping", json!({}))["auto_close"],
        json!({"mode":"report","waiting":0,"closed_24h":1})
    );
}

#[test]
fn auto_close_off_is_silent_and_config_reloads() {
    let session = Session::new("[auto_close]\nplain_shell_age_secs = 0\npass_floor_secs = 1\n");
    assert!(session
        .request("ping", json!({}))
        .get("auto_close")
        .is_none());
    thread::sleep(Duration::from_secs(2));
    assert!(session.reports().is_empty());
    let config = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    fs::write(&config, "onboarding = false\n[auto_close]\nmode = 'report'\nplain_shell_age_secs = 0\npass_floor_secs = 1\n").unwrap();
    session.request("server.reload_config", json!({}));
    assert_eq!(
        session.request("ping", json!({}))["auto_close"]["mode"],
        "report"
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.reports().len() == 1
    ));
    // Invalid durations retain the previous section, rather than silently
    // disabling the rule or interpreting a fractional age.
    fs::write(
        &config,
        "[auto_close]\nmode = 'off'\nplain_shell_age_secs = 1.5\n",
    )
    .unwrap();
    session.request("server.reload_config", json!({}));
    assert_eq!(
        session.request("ping", json!({}))["auto_close"]["mode"],
        "report"
    );
    fs::write(&config, "[auto_close]\nmode = 'off'\n").unwrap();
    session.request("server.reload_config", json!({}));
    assert!(session
        .request("ping", json!({}))
        .get("auto_close")
        .is_none());
}

impl Session {
    fn agent(&self, kind: &str) -> crate::support::InPaneReporter {
        self.agent_in(&self.pane, &self.base, kind)
    }

    /// Starts a stand-in `kind` agent in `pane`, its files under `dir`, and
    /// waits until the pane reports it idle.
    fn agent_in(&self, pane: &str, dir: &Path, kind: &str) -> crate::support::InPaneReporter {
        fs::create_dir_all(dir).unwrap();
        let agent = crate::support::InPaneReporter::write_with_composer(dir, kind, &self.socket);
        let output = run_cli(&self.socket, &["pane", "run", pane, &agent.command()]);
        assert!(output.status.success(), "{output:?}");
        agent.wait_until_started(Duration::from_secs(10));
        assert!(wait_until(
            Duration::from_secs(10),
            Duration::from_millis(50),
            || self.request("pane.get", json!({"pane_id":pane}))["pane"]["agent"] == kind
        ));
        self.request(
            "pane.report_agent",
            json!({"pane_id":pane,"source":"custom:test","agent":kind,"state":"idle","seq":1}),
        );
        assert!(wait_until(
            Duration::from_secs(10),
            Duration::from_millis(50),
            || {
                let pane = self.request("pane.get", json!({"pane_id":pane}));
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                matches!(pane["pane"]["agent_status"].as_str(), Some("done" | "idle"))
                    && pane["pane"]["agent_status_changed_at"]
                        .as_u64()
                        .is_some_and(|at| at <= now)
            }
        ));
        agent
    }
}

#[test]
fn auto_close_dormant_waits_for_a_missing_skill_and_counts_waiting() {
    let session = Session::new("[auto_close]\nmode = 'report'\ndormant_age_secs = 2\npass_floor_secs = 1\ndebrief_skill_path = '/nonexistent/debrief/SKILL.md'\n");
    let agent = session.agent("pi");
    assert_eq!(session.plan()["spared"][0]["exemption"], "too-young");
    let mut candidate = Value::Null;
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || {
            candidate = session.plan()["candidates"][0].clone();
            candidate["kind"] == "dormant"
        }
    ));
    assert_eq!(candidate["action"], "wait");
    assert_eq!(candidate["wait_reason"], "skill-missing");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(100),
        || session.request("ping", json!({}))["auto_close"]["waiting"] == 1
    ));
    assert_eq!(
        session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["agent"],
        "pi"
    );
    agent.stop();
}

#[test]
fn auto_close_gate_exit_status_and_timeout_control_the_plan() {
    let session =
        Session::new("[auto_close]\nmode = 'report'\ndormant_age_secs = 0\npass_floor_secs = 1\n");
    let skill = session.base.join("debrief.md");
    fs::write(&skill, "Record lessons.").unwrap();
    let agent = session.agent("pi");
    let config_path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    for (command, action, reason) in [
        ("exit 0", "debrief", None),
        ("exit 1", "wait", Some("gate-closed")),
        ("exec sleep 30", "wait", Some("gate-timeout")),
        ("command-that-does-not-exist", "wait", Some("gate-closed")),
    ] {
        fs::write(&config_path, format!("[auto_close]\nmode = 'report'\ndormant_age_secs = 0\npass_floor_secs = 1\ndebrief_skill_path = '{}'\ngate_timeout_secs = 1\n[auto_close.pi]\ngate_command = '{}'\ninvocation = '/skill:debrief'\nlimit_secs = 600\n", skill.display(), command)).unwrap();
        session.request("server.reload_config", json!({}));
        let plan = session.plan();
        let candidate = &plan["candidates"][0];
        assert_eq!(candidate["action"], action, "{plan}");
        assert_eq!(candidate["wait_reason"].as_str(), reason, "{plan}");
        assert_eq!(
            session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["agent"],
            "pi"
        );
    }
    agent.stop();
}

#[test]
fn auto_close_ended_age_starts_when_the_agent_leaves() {
    let session = Session::new("[auto_close]\nmode = 'report'\nended_age_secs = 3\ndormant_age_secs = 100\npass_floor_secs = 1\n");
    let agent = session.agent("pi");
    agent.stop();
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["ended_agent"]
            == "pi"
    ));
    assert_eq!(session.plan()["spared"][0]["exemption"], "too-young");
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session.plan()["candidates"][0]["kind"] == "ended"
    ));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(100),
        || session
            .reports()
            .iter()
            .any(|line| line["reason"] == "ended")
    ));
}

#[test]
fn auto_close_background_process_spares_a_plain_shell() {
    let session = Session::new(
        "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 0\npass_floor_secs = 1\n",
    );
    session.request("pane.send_input", json!({"pane_id":session.pane,"text":"sleep 30 & sleep_pid=$! && printf 'CHILD%s\\n' _STARTED","keys":["Enter"]}));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || pane_read_recent_contains(&session.socket, &session.pane, "CHILD_STARTED")
    ));
    assert_eq!(session.plan()["spared"][0]["exemption"], "not-bare-prompt");
    thread::sleep(Duration::from_secs(2));
    assert!(session.reports().is_empty());
    session.request("pane.send_input", json!({"pane_id":session.pane,"text":"kill \"$sleep_pid\" && { wait \"$sleep_pid\"; printf 'CHILD%s\\n' _STOPPED; }","keys":["Enter"]}));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || pane_read_recent_contains(&session.socket, &session.pane, "CHILD_STOPPED")
    ));
    assert_eq!(session.plan()["candidates"][0]["kind"], "plain-shell");
}

#[test]
fn auto_close_pin_flag_and_agent_status_exemptions_are_named() {
    let session = Session::new("[auto_close]\nmode = 'report'\ndormant_age_secs = 0\npass_floor_secs = 1\ndebrief = false\n");
    let agent = session.agent("pi");
    session.request(
        "pane.set_pinned",
        json!({"pane_id":session.pane,"pinned":true}),
    );
    session.request(
        "pane.set_flag",
        json!({"pane_id":session.pane,"note":"review","due_at":1}),
    );
    assert_eq!(session.plan()["spared"][0]["exemption"], "pinned");
    session.request(
        "pane.set_pinned",
        json!({"pane_id":session.pane,"pinned":false}),
    );
    assert_eq!(session.plan()["spared"][0]["exemption"], "flagged");
    session.request("pane.clear_flag", json!({"pane_id":session.pane}));
    for (sequence, state) in ["working", "blocked", "unknown"].into_iter().enumerate() {
        let reported = session.request("pane.report_agent", json!({"pane_id":session.pane,"source":"custom:test","agent":"pi","state":state,"seq":sequence + 2}));
        assert!(
            wait_until(
                Duration::from_secs(5),
                Duration::from_millis(50),
                || session.request("pane.get", json!({"pane_id":session.pane}))["pane"]
                    ["agent_status"]
                    == state
            ),
            "wanted {state}, report {reported}: {}",
            session.request("pane.get", json!({"pane_id":session.pane}))
        );
        assert_eq!(session.plan()["spared"][0]["exemption"], state);
    }
    agent.stop();
}

#[test]
fn auto_close_desk_focus_only_exempts_an_attached_client_target() {
    let session = Session::new("[auto_close]\nplain_shell_age_secs = 0\n");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.plan()["candidates"][0]["kind"] == "plain-shell"
    ));
    let client_socket = session.socket.with_file_name("herdr-client.sock");
    wait_for_socket(&client_socket, Duration::from_secs(5));
    let mut client = UnixStream::connect(client_socket).unwrap();
    let (_, error) = crate::support::client_shell_handshake(
        &mut client,
        crate::support::CURRENT_ENDPOINT_PROTOCOL_GENERATION,
        80,
        24,
    )
    .unwrap();
    assert!(error.is_none(), "{error:?}");
    crate::support::wait_for_client_shell_bootstrap(&mut client, Duration::from_secs(5)).unwrap();
    assert_eq!(session.plan()["spared"][0]["exemption"], "desk-focused");
    drop(client);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.plan()["candidates"][0]["kind"] == "plain-shell"
    ));
}

#[test]
fn auto_close_starter_waits_for_open_kin_including_a_plain_shell() {
    let session = Session::new(
        "[auto_close]\ndormant_age_secs = 0\nplain_shell_age_secs = 0\ndebrief = false\n",
    );
    let agent = session.agent("pi");
    let created: Value = serde_json::from_str(&agent.ok(&["tab", "create"])).unwrap();
    let kin = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.plan()["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pane| pane["pane_id"] == kin)
    ));
    let plan = session.plan();
    assert!(
        plan["spared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pane| pane["pane_id"] == session.pane && pane["exemption"] == "open-kin"),
        "{plan}"
    );
    // The reported-agent path makes the kin live; its starter remains spared.
    let dir = session.base.join("kin");
    fs::create_dir_all(&dir).unwrap();
    let child = crate::support::InPaneReporter::write(&dir, "pi", &session.socket);
    assert!(
        run_cli(&session.socket, &["pane", "run", kin, &child.command()])
            .status
            .success()
    );
    child.wait_until_started(Duration::from_secs(5));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":kin}))["pane"]["agent"] == "pi"
    ));
    let plan = session.plan();
    assert!(
        plan["spared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pane| pane["pane_id"] == session.pane && pane["exemption"] == "open-kin"),
        "{plan}"
    );
    child.stop();
    session.request("pane.close", json!({"pane_id":kin}));
    assert_eq!(session.plan()["candidates"][0]["pane_id"], session.pane);
    agent.stop();
}

#[test]
fn auto_close_typing_resets_dormant_age_but_repeated_idle_reports_do_not() {
    let session = Session::new("[auto_close]\ndormant_age_secs = 3\ndebrief = false\n");
    let agent = session.agent("pi");
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session.plan()["candidates"][0]["kind"] == "dormant"
    ));
    let before = session.request("pane.get", json!({"pane_id":session.pane}))["pane"]
        ["input_or_command_at"]
        .clone();
    // A repeated idle report does not start a new dormant interval.
    session.request(
        "pane.report_agent",
        json!({"pane_id":session.pane,"source":"custom:test","agent":"pi","state":"idle","seq":2}),
    );
    assert_eq!(
        session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["input_or_command_at"],
        before
    );
    assert_eq!(session.plan()["candidates"][0]["kind"], "dormant");
    session.request(
        "pane.send_text",
        json!({"pane_id":session.pane,"text":"operator input"}),
    );
    assert!(wait_until(
        Duration::from_secs(2),
        Duration::from_millis(25),
        || session.plan()["spared"][0]["exemption"] == "too-young"
    ));
    agent.stop();
}

#[test]
fn auto_close_plain_shell_age_ignores_output_and_resets_on_input() {
    let session = Session::new("[auto_close]\nplain_shell_age_secs = 3\n");
    let stop = session.base.join("stop-output");
    let command = format!(
        "while [ ! -f '{}' ]; do printf 'OUTPUT%s\\n' _TICK; sleep 0.1; done &",
        stop.display()
    );
    session.request(
        "pane.send_input",
        json!({"pane_id":session.pane,"text":command,"keys":["Enter"]}),
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || pane_read_recent_contains(&session.socket, &session.pane, "OUTPUT_TICK")
    ));
    let before = session.request("pane.get", json!({"pane_id":session.pane}))["pane"]
        ["input_or_command_at"]
        .clone();
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["input_or_command_at"],
        before
    );
    fs::write(&stop, "stop").unwrap();
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.plan()["candidates"][0]["kind"] == "plain-shell"
    ));
    session.request(
        "pane.send_text",
        json!({"pane_id":session.pane,"text":"typed at the prompt"}),
    );
    assert!(wait_until(
        Duration::from_secs(2),
        Duration::from_millis(25),
        || session.plan()["spared"][0]["exemption"] == "too-young"
    ));
}

impl Session {
    fn stop(&mut self) {
        self.request("server.stop", json!({}));
        if let Some(mut server) = self.server.take() {
            let pid = server.child.process_id();
            assert!(server.child.wait().unwrap().success());
            unregister_spawned_herdr_pid(pid);
        }
    }

    fn start(&mut self, config: &str) {
        self.server = Some(spawn_isolated(&self.base, &self.socket, config));
        wait_for_socket(&self.socket, Duration::from_secs(10));
    }
}

#[test]
fn auto_close_reports_survive_restart_without_duplicates() {
    let config = "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 1\npass_floor_secs = 1\n";
    let mut session = Session::new(config);
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || session.reports().len() == 1
    ));
    session.stop();
    session.start(config);

    assert_eq!(
        session.request("ping", json!({}))["auto_close"]["closed_24h"],
        1
    );
    thread::sleep(Duration::from_secs(2));
    assert_eq!(session.reports().len(), 1);
    assert!(wait_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || session.plan()["candidates"][0]["kind"] == "plain-shell"
    ));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        session.reports().len(),
        1,
        "restart must not duplicate an unchanged candidate"
    );
}

#[test]
fn auto_close_preserves_main_checkout_and_worktree_group_refusals() {
    let session = Session::new(
        "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 0\npass_floor_secs = 1\n",
    );
    // The shell creates a redirect's file before it writes to it, so write
    // under another name and rename: the file appears only once it is whole.
    let observed_home = session.base.join("observed-home");
    let partial = session.base.join("observed-home.partial");
    session.request("pane.send_input", json!({"pane_id":session.pane,"text":format!("printf '%s' \"$HOME\" > '{}' && mv '{}' '{}'", partial.display(), partial.display(), observed_home.display()),"keys":["Enter"]}));
    crate::support::wait_for_file(&observed_home, Duration::from_secs(5));
    assert_eq!(
        fs::read_to_string(&observed_home).unwrap(),
        session.base.join("home").display().to_string()
    );
    let repo = session.base.join("repo");
    create_committed_repo(&repo);
    let root = session.request("workspace.create", json!({"cwd":repo}));
    let root_id = root["root_pane"]["pane_id"].as_str().unwrap();
    let workspace = root["workspace"]["workspace_id"].as_str().unwrap();
    let plan = session.plan();
    assert!(
        plan["spared"].as_array().unwrap().iter().any(
            |pane| pane["pane_id"] == root_id && pane["exemption"] == "last-main-checkout-pane"
        ),
        "{plan}"
    );
    let real_destination =
        PathBuf::from(std::env::var_os("HOME").unwrap()).join(".herdr/worktrees/repo");
    let before_real_home = directory_entries(&real_destination);
    let created = run_cli(
        &session.socket,
        &[
            "worktree",
            "create",
            "--workspace",
            workspace,
            "--branch",
            "test-child",
        ],
    );
    assert!(created.status.success(), "{created:?}");
    assert!(session
        .base
        .join("worktrees/repo/test-child/.git")
        .is_file());
    assert_eq!(
        directory_entries(&real_destination),
        before_real_home,
        "worktree creation must leave the real home unchanged"
    );
    let refusal = send_request(
        &session.socket,
        &json!({"id":"refusal","method":"pane.close","params":{"pane_id":root_id}}).to_string(),
    );
    assert_eq!(
        refusal["error"]["code"], "confirmation_required",
        "{refusal}"
    );
    let plan = session.plan();
    assert!(
        plan["spared"].as_array().unwrap().iter().any(
            |pane| pane["pane_id"] == root_id && pane["exemption"] == "last-main-checkout-pane"
        ),
        "{plan}"
    );
    thread::sleep(Duration::from_secs(2));
    assert!(session.reports().iter().all(|line| line["pane"] != root_id));
    assert_eq!(
        session.request("pane.get", json!({"pane_id":root_id}))["pane"]["pane_id"],
        root_id
    );
    assert_eq!(directory_entries(&real_destination), before_real_home);
}

#[test]
fn auto_close_keeps_one_named_home_per_main_checkout() {
    let session = Session::new(
        "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 0\npass_floor_secs = 1\n",
    );
    let repo = session.base.join("repo");
    create_committed_repo(&repo);
    let mut workspaces = Vec::new();
    for _ in 0..3 {
        let created = session.request("workspace.create", json!({"cwd":repo}));
        workspaces.push((
            created["root_pane"]["pane_id"].as_str().unwrap().to_owned(),
            created["workspace"]["workspace_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        ));
    }
    thread::sleep(Duration::from_millis(1100));
    session.request(
        "pane.send_text",
        json!({"pane_id":workspaces[1].0,"text":"recent activity"}),
    );

    let plan = session.plan();
    let pane_ids = workspaces
        .iter()
        .map(|(pane_id, _)| pane_id.as_str())
        .collect::<Vec<_>>();
    let homes = plan["spared"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|pane| {
            pane_ids.contains(&pane["pane_id"].as_str().unwrap())
                && pane["exemption"] == "last-main-checkout-pane"
        })
        .collect::<Vec<_>>();
    assert_eq!(homes.len(), 1, "{plan}");
    assert_eq!(homes[0]["pane_id"].as_str(), Some(workspaces[1].0.as_str()));
    let checkout = repo.canonicalize().unwrap().display().to_string();
    assert_eq!(homes[0]["main_checkout"].as_str(), Some(checkout.as_str()));
    assert_eq!(
        homes[0]["main_checkout_home"].as_str(),
        Some(workspaces[1].1.as_str())
    );
    for (pane_id, _) in workspaces
        .iter()
        .filter(|(pane_id, _)| pane_id != &workspaces[1].0)
    {
        let candidate = plan["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pane| pane["pane_id"].as_str() == Some(pane_id.as_str()))
            .unwrap_or_else(|| panic!("missing sibling candidate {pane_id}: {plan}"));
        assert_eq!(candidate["main_checkout"].as_str(), Some(checkout.as_str()));
        assert_eq!(
            candidate["main_checkout_home"].as_str(),
            Some(workspaces[1].1.as_str())
        );
    }
}

#[test]
fn auto_close_live_pane_checkout_survives_restart() {
    let config = "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 0\npass_floor_secs = 1\n";
    let mut session = Session::new(config);
    let repo_a = session.base.join("repo-a");
    let repo_b = session.base.join("repo-b");
    create_committed_repo(&repo_a);
    create_committed_repo(&repo_b);
    let first = session.request("workspace.create", json!({"cwd":repo_a}));
    let moved = session.request("workspace.create", json!({"cwd":repo_a}));
    let first_pane = first["root_pane"]["pane_id"].as_str().unwrap().to_owned();
    let first_workspace = first["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let moved_pane = moved["root_pane"]["pane_id"].as_str().unwrap().to_owned();
    let moved_workspace = moved["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let checkout_a = repo_a.canonicalize().unwrap().display().to_string();
    let checkout_b = repo_b.canonicalize().unwrap().display().to_string();
    thread::sleep(Duration::from_millis(1100));
    session.request(
        "pane.send_input",
        json!({"pane_id":moved_pane,"text":format!("cd '{}'", repo_b.display()),"keys":["Enter"]}),
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":moved_pane}))["pane"]["cwd"].as_str()
            == Some(checkout_b.as_str())
    ));

    let assert_homes = |session: &Session| {
        let plan = session.plan();
        for (pane_id, checkout, workspace_id) in [
            (&first_pane, &checkout_a, &first_workspace),
            (&moved_pane, &checkout_b, &moved_workspace),
        ] {
            let spared = plan["spared"]
                .as_array()
                .unwrap()
                .iter()
                .find(|pane| pane["pane_id"].as_str() == Some(pane_id.as_str()))
                .unwrap_or_else(|| panic!("missing spared pane {pane_id}: {plan}"));
            assert_eq!(spared["exemption"], "last-main-checkout-pane", "{plan}");
            assert_eq!(spared["main_checkout"].as_str(), Some(checkout.as_str()));
            assert_eq!(
                spared["main_checkout_home"].as_str(),
                Some(workspace_id.as_str())
            );
        }
    };
    assert_homes(&session);

    session.stop();
    session.start(config);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":moved_pane}))["pane"]["cwd"].as_str()
            == Some(checkout_b.as_str())
    ));
    assert_homes(&session);
}

#[test]
fn auto_close_split_workspace_siblings_name_the_single_pane_home() {
    let session = Session::new(
        "[auto_close]\nmode = 'report'\nplain_shell_age_secs = 0\npass_floor_secs = 1\n",
    );
    let repo = session.base.join("repo");
    create_committed_repo(&repo);
    let home = session.request("workspace.create", json!({"cwd":repo}));
    let sibling = session.request("workspace.create", json!({"cwd":repo}));
    let home_pane = home["root_pane"]["pane_id"].as_str().unwrap().to_owned();
    let home_workspace = home["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sibling_pane = sibling["root_pane"]["pane_id"].as_str().unwrap().to_owned();
    let split = session.request(
        "pane.split",
        json!({"target_pane_id":sibling_pane,"direction":"right","focus":false}),
    );
    let split_pane = split["pane"]["pane_id"].as_str().unwrap().to_owned();
    thread::sleep(Duration::from_millis(1100));
    session.request(
        "pane.send_text",
        json!({"pane_id":split_pane,"text":"recent activity"}),
    );

    let plan = session.plan();
    let spared = plan["spared"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"].as_str() == Some(home_pane.as_str()))
        .unwrap_or_else(|| panic!("missing single-pane home: {plan}"));
    assert_eq!(spared["exemption"], "last-main-checkout-pane", "{plan}");
    let checkout = repo.canonicalize().unwrap().display().to_string();
    for pane_id in [&sibling_pane, &split_pane] {
        let candidate = plan["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pane| pane["pane_id"].as_str() == Some(pane_id.as_str()))
            .unwrap_or_else(|| panic!("missing split sibling {pane_id}: {plan}"));
        assert_eq!(candidate["main_checkout"].as_str(), Some(checkout.as_str()));
        assert_eq!(
            candidate["main_checkout_home"].as_str(),
            Some(home_workspace.as_str())
        );
    }
}

#[test]
fn auto_close_cold_resume_preserves_idle_and_unread_dormant_ages() {
    let config = "[auto_close]\nmode = 'report'\ndormant_age_secs = 259200\npass_floor_secs = 1\ndebrief = false\n";
    let mut session = Session::new(config);
    let second = session.request("workspace.create", json!({"cwd":session.base}))["root_pane"]
        ["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ids = [&session.pane, &second];
    for (index, id) in ids.into_iter().enumerate() {
        let dir = session.base.join(index.to_string());
        let agent = session.agent_in(id, &dir, "pi");
        session.request(
            "pane.report_agent",
            json!({"pane_id":id,"source":"custom:test","agent":"pi","state":"idle","seq":2,
            "resume_argv":["sh", agent.command()]}),
        );
    }
    session.stop();
    let path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("session.json");
    let mut snapshot: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let old = now() - 1_300_000;
    let cases = [("idle", old, old + 100), ("done", old + 200, old)];
    let release = session.base.join("release");
    for (index, (status, at, input)) in cases.iter().enumerate() {
        let pane = snapshot["workspaces"][index]["tabs"][0]["panes"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        pane["agent_status"] = json!(status);
        pane["agent_status_changed_at"] = json!(at);
        pane["input_or_command_at"] = json!(input);
        let dir = session.base.join(index.to_string());
        let script = format!(
            r#"#!/bin/sh
export HERDR_AGENT=pi
printf 'Working...\n'
while [ ! -f '{}' ]; do sleep 0.1; done
printf '\033[2J\033[H%s\n' '{}'
while :; do sleep 1; done
"#,
            release.display(),
            crate::support::empty_composer("pi")
        );
        fs::write(dir.join("pi"), script).unwrap();
    }
    fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    session.start(config);
    // Hold the spinner through the first debounced save. A second save
    // must drop both deadlines even though neither reported pair moves.
    let saved_deadlines = |armed: bool| {
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let workspaces = saved["workspaces"].as_array().unwrap();
        workspaces.len() == 2
            && workspaces.iter().all(|ws| {
                let panes = ws["tabs"][0]["panes"].as_object().unwrap();
                panes.len() == 1
                    && panes
                        .values()
                        .all(|p| p["agent_status_resolve_by"].is_number() == armed)
            })
    };
    assert!(wait_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || saved_deadlines(true)
    ));
    fs::write(&release, "ready").unwrap();
    let mut plan = Value::Null;
    assert!(
        wait_until(Duration::from_secs(12), Duration::from_millis(100), || {
            plan = session.plan();
            plan["candidates"].as_array().unwrap().len() == 2
        }),
        "{plan}"
    );
    assert!(wait_until(
        Duration::from_secs(15),
        Duration::from_millis(100),
        || saved_deadlines(false)
    ));
    let before = now();
    let plan = session.plan();
    let after = now();
    for (id, (status, at, input)) in [&session.pane, &second].into_iter().zip(cases) {
        let pane = session.request("pane.get", json!({"pane_id":id}))["pane"].clone();
        assert_eq!(pane["agent_status"], status, "{pane}");
        assert_eq!(pane["agent_status_changed_at"], at);
        assert_eq!(pane["input_or_command_at"], input);
        let candidate = plan["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["pane_id"] == *id)
            .unwrap();
        assert_eq!(candidate["kind"], "dormant");
        let since = at.max(input);
        assert!(
            (before - since..=after - since).contains(&candidate["age_secs"].as_u64().unwrap()),
            "{plan}"
        );
    }
}

/// A restored agent pane whose resume has not run yet is spared.
///
/// A restore window closes as soon as anything classifies the pane. A pane
/// that comes back as a plain shell is classified by the detector's first
/// reading, a fraction of a second after its shell starts, so asking right
/// after the restart races that reading. Here the pane is held unresolved by
/// its queued resume instead: the first resume after a restart runs at once,
/// a pinned agent in the first workspace takes it, and the restore spacing
/// keeps the agent in the second workspace waiting. The plan is read once the
/// first resume has run.
#[test]
fn auto_close_unresolved_agent_restore_is_exempt() {
    let config = "[auto_close]\nmode = 'report'\ndormant_age_secs = 0\nplain_shell_age_secs = 0\npass_floor_secs = 1\ndebrief = false\n[session]\nstartup_per_agent_delay_ms = 600000\n";
    let mut session = Session::new(config);
    let resumed = session.base.join("first-resumed");
    let first_resume = session.base.join("first-resume.sh");
    fs::write(
        &first_resume,
        format!(
            "echo resumed > '{}'\nexec /bin/sleep 600\n",
            resumed.display()
        ),
    )
    .unwrap();
    let waiting_resume = session.base.join("waiting-resume.sh");
    fs::write(&waiting_resume, "exec /bin/sleep 600\n").unwrap();

    let _first = session.agent("pi");
    session.request(
        "pane.report_agent",
        json!({"pane_id":session.pane,"source":"custom:test","agent":"pi","state":"idle","seq":2,
            "resume_argv":["sh", first_resume.display().to_string()]}),
    );
    session.request(
        "pane.set_pinned",
        json!({"pane_id":session.pane,"pinned":true}),
    );
    let created = run_cli_json(
        &session.socket,
        &[
            "workspace",
            "create",
            "--cwd",
            session.base.to_str().unwrap(),
        ],
    );
    let waiting = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _waiting_agent = session.agent_in(&waiting, &session.base.join("waiting"), "pi");
    session.request(
        "pane.report_agent",
        json!({"pane_id":waiting,"source":"custom:test","agent":"pi","state":"idle","seq":2,
            "resume_argv":["sh", waiting_resume.display().to_string()]}),
    );
    session.stop();
    let before = session.reports().len();

    session.start(config);
    crate::support::wait_for_file(&resumed, Duration::from_secs(60));
    let plan = session.plan();
    let spared = plan["spared"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"].as_str() == Some(waiting.as_str()))
        .unwrap_or_else(|| panic!("the waiting agent pane is not spared: {plan}"));
    assert_eq!(spared["exemption"], "restore-window", "{plan}");
    assert_eq!(session.reports().len(), before);
}

#[test]
fn auto_close_hello_matches_over_websocket_and_socket_and_reports_hosted_session() {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let session = Session::new(&format!("[websocket_api]\nbind = '127.0.0.1:{port}'\ntoken = 'test-token'\n[auto_close]\nmode = 'report'\ndormant_age_secs = 1\npass_floor_secs = 1\ndebrief = false\n"));
    let agent = session.agent("claude");
    let report = agent.ok(&[
        "pane",
        "report-agent-session",
        &session.pane,
        "--source=herdr:claude",
        "--agent=claude",
        "--seq=2",
        "--agent-session-id=report-session",
        "--session-start-source=startup",
    ]);
    let pane = session.request("pane.get", json!({"pane_id":session.pane}));
    assert!(!pane["pane"]["agent_session"].is_null(), "{report}: {pane}");
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || session
            .reports()
            .iter()
            .any(|line| line["session"]["id"] == "report-session")
    ));
    let (mut ws, _) =
        tungstenite::connect(format!("ws://127.0.0.1:{port}/?token=test-token")).unwrap();
    ws.send(tungstenite::Message::Text(
        json!({"id":"hello","method":"ping","params":{}})
            .to_string()
            .into(),
    ))
    .unwrap();
    let response: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        response["result"]["auto_close"],
        session.request("ping", json!({}))["auto_close"]
    );
    let report = session
        .reports()
        .into_iter()
        .find(|line| line["session"]["id"] == "report-session")
        .unwrap();
    assert_eq!(
        report["session"],
        json!({"agent":"claude","id":"report-session"})
    );
    assert_eq!(report["reason"], "dormant");
    assert_eq!(report["by"], "desk");
    agent.stop();
}

fn directory_entries(path: &Path) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
    let mut entries = Vec::new();
    if path.exists() {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            entries.push((entry.path(), metadata.len(), metadata.modified().ok()));
        }
    }
    entries.sort();
    entries
}

#[test]
fn auto_close_gate_keeps_runtime_responsive_and_rechecks_exemptions() {
    let session = Session::new("");
    let agent = session.agent("pi");
    let skill = session.base.join("debrief.md");
    fs::write(&skill, "Record lessons.").unwrap();
    let started = session.base.join("gate-started");
    let released = session.base.join("gate-released");
    let finished = session.base.join("gate-finished");
    let command = format!(
        "printf ready > '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; printf done > '{}'",
        started.display(),
        released.display(),
        finished.display()
    );
    fs::write(session.base.join("config").join(app_dir_name()).join("config.toml"),format!("[auto_close]\nmode = 'report'\ndormant_age_secs = 0\npass_floor_secs = 1\ndebrief_skill_path = '{}'\ngate_timeout_secs = 5\n[auto_close.pi]\ngate_command = {}\n",skill.display(), toml::Value::String(command))).unwrap();
    session.request("server.reload_config", json!({}));
    crate::support::wait_for_file(&started, Duration::from_secs(10));
    // Only a responsive runtime can apply the pin and then let the test
    // release the command before its timeout. No timing threshold is asserted.
    session.request(
        "pane.set_pinned",
        json!({"pane_id":session.pane,"pinned":true}),
    );
    fs::write(&released, "go").unwrap();
    crate::support::wait_for_file(&finished, Duration::from_secs(2));
    thread::sleep(Duration::from_secs(2));
    assert!(session.reports().is_empty());
    assert_eq!(session.plan()["spared"][0]["exemption"], "pinned");
    agent.stop();
}

#[test]
fn auto_close_unknown_agent_exit_starts_a_fresh_ended_age() {
    let session =
        Session::new("[auto_close]\nmode = 'report'\nended_age_secs = 3\npass_floor_secs = 1\n");
    let reporter =
        crate::support::InPaneReporter::write(&session.base, "custom-runner", &session.socket);
    assert!(run_cli(
        &session.socket,
        &["pane", "run", &session.pane, &reporter.command()]
    )
    .status
    .success());
    reporter.wait_until_started(Duration::from_secs(5));
    session.request("pane.report_agent", json!({"pane_id":session.pane,"source":"custom:test","agent":"custom-kind","state":"unknown"}));
    let active = session.request("pane.get", json!({"pane_id":session.pane}))["pane"].clone();
    assert_eq!(active["agent"], "custom-kind");
    assert_eq!(active["agent_status"], "unknown");
    thread::sleep(Duration::from_secs(4));
    let exiting_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    reporter.stop();
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(25),
        || {
            let pane = session.request("pane.get", json!({"pane_id":session.pane}))["pane"].clone();
            pane["agent"].is_null() && pane["ended_agent"] == "custom-kind"
        }
    ));
    let ended = session.request("pane.get", json!({"pane_id":session.pane}))["pane"].clone();
    assert_eq!(
        ended["agent_status_changed_at"],
        active["agent_status_changed_at"]
    );
    let plan = session.plan();
    assert_eq!(plan["spared"][0]["exemption"], "too-young", "{plan}");
    assert!(session.reports().is_empty());
    assert!(wait_until(
        Duration::from_secs(6),
        Duration::from_millis(50),
        || session.plan()["candidates"][0]["kind"] == "ended"
    ));
    assert!(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            >= exiting_at + 3
    );
}

impl Session {
    fn saved_pane(&self) -> Value {
        let snapshot: Value = serde_json::from_slice(
            &fs::read(
                self.base
                    .join("config")
                    .join(app_dir_name())
                    .join("session.json"),
            )
            .unwrap(),
        )
        .unwrap();
        snapshot["workspaces"][0]["tabs"][0]["panes"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone()
    }

    fn wait_for_ended(&self, kind: &str) {
        assert!(wait_until(
            Duration::from_secs(5),
            Duration::from_millis(25),
            || {
                let pane = self.request("pane.get", json!({"pane_id":self.pane}))["pane"].clone();
                pane["agent"].is_null() && pane["ended_agent"] == kind
            }
        ));
    }
}

#[test]
fn auto_close_ended_age_survives_restart_without_restarting_its_clock() {
    let config = "[auto_close]\nmode = 'report'\nended_age_secs = 6\npass_floor_secs = 1\n";
    let mut session = Session::new(config);
    let agent = session.agent("pi");
    let before_exit = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    agent.stop();
    session.wait_for_ended("pi");
    session.stop();
    let ended_at = session.saved_pane()["ended_at"]
        .as_u64()
        .expect("persisted exit time");
    assert!(ended_at >= before_exit);
    session.start(config);
    assert!(wait_until(
        Duration::from_secs(3),
        Duration::from_millis(25),
        || session.plan()["spared"][0]["exemption"] == "too-young"
    ));
    assert!(wait_until(
        Duration::from_secs(8),
        Duration::from_millis(50),
        || session.plan()["candidates"][0]["kind"] == "ended"
    ));
    let before_plan = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let age = session.plan()["candidates"][0]["age_secs"]
        .as_u64()
        .unwrap();
    let after_plan = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!((before_plan - ended_at..=after_plan - ended_at).contains(&age));
    session.stop();
    assert_eq!(session.saved_pane()["ended_at"], ended_at);
}

#[test]
fn auto_close_legacy_ended_pane_ages_from_its_restore() {
    // A pane that ended before ended_at was persisted restores with the restore
    // time as its end date (#732): the ended clock starts no earlier than the
    // truth, and the stamp is saved so a later restore does not restart it.
    let config = "[auto_close]\nmode = 'report'\nended_age_secs = 2\npass_floor_secs = 1\n";
    let mut session = Session::new(config);
    let agent = session.agent("pi");
    agent.stop();
    session.wait_for_ended("pi");
    session.stop();
    let path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("session.json");
    let mut snapshot: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for pane in snapshot["workspaces"][0]["tabs"][0]["panes"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        assert!(pane.as_object_mut().unwrap().remove("ended_at").is_some());
    }
    fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let before_restore = now();
    session.start(config);
    let after_restore = now();
    assert!(wait_until(
        Duration::from_secs(3),
        Duration::from_millis(25),
        || session.plan()["spared"][0]["exemption"] == "too-young"
    ));
    assert!(wait_until(
        Duration::from_secs(8),
        Duration::from_millis(50),
        || session.plan()["candidates"][0]["kind"] == "ended"
    ));
    let before_plan = now();
    let age = session.plan()["candidates"][0]["age_secs"]
        .as_u64()
        .unwrap();
    let after_plan = now();
    assert!((before_plan - after_restore..=after_plan - before_restore).contains(&age));
    session.stop();
    let stamped = session.saved_pane()["ended_at"]
        .as_u64()
        .expect("the restore time is saved as the end date");
    assert!((before_restore..=after_restore).contains(&stamped));
    thread::sleep(Duration::from_millis(1100));
    session.start(config);
    assert!(wait_until(
        Duration::from_secs(3),
        Duration::from_millis(25),
        || session.plan()["candidates"][0]["kind"] == "ended"
    ));
    session.stop();
    assert_eq!(session.saved_pane()["ended_at"], stamped);
}

#[test]
fn auto_close_close_mode_closes_ended_pane_and_plain_shell_and_preserves_resumable_session_search()
{
    let session = Session::new(
        "[auto_close]\nmode = 'close'\nended_age_secs = 2\nplain_shell_age_secs = 5\npass_floor_secs = 1\n",
    );

    let claude_record = session
        .base
        .join("home/.claude/projects/project/session-ended.jsonl");
    fs::create_dir_all(claude_record.parent().unwrap()).unwrap();
    fs::write(
        &claude_record,
        format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": "session-ended",
                "cwd": session.base,
                "gitBranch": "main",
                "timestamp": "2026-10-03T00:00:00Z",
                "message": {"role": "user", "content": "Resumable ended conversation"}
            })
        ),
    )
    .unwrap();

    let agent = session.agent("claude");
    agent.ok(&[
        "pane",
        "report-agent-session",
        &session.pane,
        "--source=herdr:claude",
        "--agent=claude",
        "--seq=2",
        "--agent-session-id=session-ended",
        "--session-start-source=startup",
    ]);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(25),
        || {
            session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["agent_session"]
                ["value"]
                == "session-ended"
        }
    ));
    let split = run_cli_json(
        &session.socket,
        &["pane", "split", &session.pane, "--direction", "right"],
    );
    let shell_pane = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let exiting_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    agent.stop();
    session.wait_for_ended("claude");

    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session
            .closes()
            .iter()
            .any(|line| line["pane"] == session.pane)
    ));
    let ended_close = session
        .closes()
        .into_iter()
        .find(|line| line["pane"] == session.pane)
        .unwrap();
    assert_eq!(ended_close["by"], "desk");
    assert_eq!(ended_close["reason"], "ended");
    assert!(ended_close["age_secs"].as_u64().unwrap() >= 2);
    assert!(ended_close["at"].as_u64().unwrap() / 1000 >= exiting_at + 2);
    let missing = send_request(
        &session.socket,
        &json!({"id":"gone","method":"pane.get","params":{"pane_id":session.pane}}).to_string(),
    );
    assert_eq!(missing["error"]["code"], "pane_not_found", "{missing}");

    let search = session.request("server.search_sessions", json!({"terms": ["Resumable"]}));
    let hits = search["sessions"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{search}");
    assert_eq!(hits[0]["key"]["value"], "session-ended");
    assert_eq!(hits[0]["state"], "ended");
    assert_eq!(hits[0]["closed"]["by"], "desk");
    assert_eq!(hits[0]["closed"]["reason"], "ended");
    assert_eq!(hits[0]["closed"]["age_secs"], ended_close["age_secs"]);
    assert_eq!(hits[0]["closed"]["at_ms"], ended_close["at"]);
    assert_eq!(
        hits[0]["resume"],
        json!({
            "command": "claude --resume session-ended",
            "cwd": session.base
        })
    );

    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session
            .closes()
            .iter()
            .any(|line| line["pane"] == shell_pane)
    ));
    let shell_close = session
        .closes()
        .into_iter()
        .find(|line| line["pane"] == shell_pane)
        .unwrap();
    assert_eq!(shell_close["by"], "desk");
    assert_eq!(shell_close["reason"], "plain-shell");
    assert!(shell_close["age_secs"].as_u64().unwrap() >= 5);
    assert!(session.reports().is_empty());
    assert_eq!(
        session.request("ping", json!({}))["auto_close"],
        json!({"mode":"close","waiting":0,"closed_24h":2})
    );
}

#[test]
fn auto_close_close_mode_closes_ended_kin_before_ended_starter() {
    let session = Session::new(
        "[auto_close]\nmode = 'close'\nended_age_secs = 2\ndormant_age_secs = 100\nplain_shell_age_secs = 100\npass_floor_secs = 1\n",
    );
    let starter = session.agent("pi");
    let created: Value = serde_json::from_str(&starter.ok(&["tab", "create"])).unwrap();
    let kin = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let dir = session.base.join("kin-agent");
    fs::create_dir_all(&dir).unwrap();
    let child = crate::support::InPaneReporter::write(&dir, "pi", &session.socket);
    assert!(
        run_cli(&session.socket, &["pane", "run", &kin, &child.command()])
            .status
            .success()
    );
    child.wait_until_started(Duration::from_secs(10));
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":kin}))["pane"]["agent"] == "pi"
    ));

    // Stop the starter first; while its kin is still open, the starter must wait on open-kin.
    starter.stop();
    session.wait_for_ended("pi");
    thread::sleep(Duration::from_secs(3));
    assert!(
        session.closes().is_empty(),
        "starter must not close while kin is still open: {:?}",
        session.closes()
    );
    assert_eq!(
        session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["pane_id"],
        session.pane
    );

    child.stop();
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":kin}))["pane"]["ended_agent"] == "pi"
    ));

    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session.closes().len() == 2
    ));
    let closes = session.closes();
    assert_eq!(closes[0]["pane"], kin, "{closes:?}");
    assert_eq!(closes[0]["by"], "desk");
    assert_eq!(closes[0]["reason"], "ended");
    assert_eq!(closes[1]["pane"], session.pane, "{closes:?}");
    assert_eq!(closes[1]["by"], "desk");
    assert_eq!(closes[1]["reason"], "ended");
    assert_eq!(
        session.request("ping", json!({}))["auto_close"]["closed_24h"],
        2
    );
}

#[test]
fn auto_close_close_mode_keeps_dormant_agents_waiting_and_logs_confirmation_required_refusal() {
    let session = Session::new("[auto_close]\nmode = 'off'\n");
    let agent = session.agent("pi");

    let repo = session.base.join("repo");
    create_committed_repo(&repo);
    let root = session.request("workspace.create", json!({"cwd":repo}));
    let root_id = root["root_pane"]["pane_id"].as_str().unwrap().to_string();
    let workspace = root["workspace"]["workspace_id"].as_str().unwrap();
    let created_1 = run_cli_json(
        &session.socket,
        &[
            "worktree",
            "create",
            "--workspace",
            workspace,
            "--branch",
            "group-child-1",
        ],
    );
    let child_pane_1 = created_1["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    session.request(
        "pane.set_pinned",
        json!({"pane_id":child_pane_1,"pinned":true}),
    );
    let created_2 = run_cli_json(
        &session.socket,
        &[
            "worktree",
            "create",
            "--workspace",
            workspace,
            "--branch",
            "group-child-2",
        ],
    );
    let child_pane_2 = created_2["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    session.request(
        "pane.set_pinned",
        json!({"pane_id":child_pane_2,"pinned":true}),
    );

    let config_path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    fs::write(
        &config_path,
        "onboarding = false\n[auto_close]\nmode = 'close'\ndormant_age_secs = 0\nplain_shell_age_secs = 0\npass_floor_secs = 1\ndebrief_skill_path = ''\n",
    )
    .unwrap();
    session.request("server.reload_config", json!({}));

    let refusal = send_request(
        &session.socket,
        &json!({"id":"refusal","method":"pane.close","params":{"pane_id":root_id}}).to_string(),
    );
    assert_eq!(
        refusal["error"]["code"], "confirmation_required",
        "{refusal}"
    );

    let plan = session.plan();
    let dormant = plan["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["pane_id"] == session.pane)
        .unwrap();
    assert_eq!(dormant["kind"], "dormant", "{plan}");
    assert_eq!(dormant["action"], "wait", "{plan}");

    let log_path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("herdr-server.log");
    let refusal_log_count = || {
        fs::read_to_string(&log_path).map_or(0, |log| {
            log.lines()
                .filter(|line| {
                    line.contains(
                        "auto-close refused to close pane that would close a worktree group",
                    ) && line.contains(&root_id)
                })
                .count()
        })
    };
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(100),
        || {
            session.request("ping", json!({}))["auto_close"]["waiting"] == 1
                && refusal_log_count() == 1
        }
    ));
    // Several passes with an unchanged refusal must not log it again.
    thread::sleep(Duration::from_millis(2300));
    assert_eq!(refusal_log_count(), 1);
    assert!(session.closes().is_empty());

    // Changing the worktree group (closing a pinned child) lets the refusal be reconsidered.
    session.request("pane.close", json!({"pane_id":child_pane_1}));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(100),
        || refusal_log_count() == 2
    ));
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(refusal_log_count(), 2);

    assert_eq!(
        session.request("pane.get", json!({"pane_id":session.pane}))["pane"]["agent"],
        "pi"
    );
    assert_eq!(
        session.request("pane.get", json!({"pane_id":root_id}))["pane"]["pane_id"],
        root_id
    );
    agent.stop();
}

#[test]
fn auto_close_close_mode_rejects_pending_close_after_new_input_to_ended_pane() {
    let session = Session::new("[auto_close]\nmode = 'off'\n");
    let split = run_cli_json(
        &session.socket,
        &["pane", "split", &session.pane, "--direction", "right"],
    );
    let ended_pane = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Start an agent in the first pane that stays dormant, and an agent in the second pane that exits.
    let dormant_agent = session.agent("pi");
    let ended_dir = session.base.join("ended-agent");
    fs::create_dir_all(&ended_dir).unwrap();
    let ended_agent = crate::support::InPaneReporter::write(&ended_dir, "claude", &session.socket);
    assert!(run_cli(
        &session.socket,
        &["pane", "run", &ended_pane, &ended_agent.command()]
    )
    .status
    .success());
    ended_agent.wait_until_started(Duration::from_secs(10));
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || session.request("pane.get", json!({"pane_id":ended_pane}))["pane"]["agent"] == "claude"
    ));
    ended_agent.stop();
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || {
            let pane = session.request("pane.get", json!({"pane_id":ended_pane}))["pane"].clone();
            pane["agent"].is_null() && pane["ended_agent"] == "claude"
        }
    ));
    // Age the ended pane past ended_age_secs = 2 before starting the pass.
    thread::sleep(Duration::from_millis(2300));

    let skill = session.base.join("debrief.md");
    fs::write(&skill, "Record lessons.").unwrap();
    let started = session.base.join("gate-started");
    let released = session.base.join("gate-released");
    let finished = session.base.join("gate-finished");
    let command = format!(
        "printf ready > '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; printf done > '{}'",
        started.display(),
        released.display(),
        finished.display()
    );
    let config_path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    fs::write(
        &config_path,
        format!(
            "onboarding = false\n[auto_close]\nmode = 'close'\nended_age_secs = 2\ndormant_age_secs = 0\nplain_shell_age_secs = 100\npass_floor_secs = 1\ndebrief_skill_path = '{}'\ngate_timeout_secs = 5\n[auto_close.pi]\ngate_command = {}\n",
            skill.display(),
            toml::Value::String(command)
        ),
    )
    .unwrap();
    session.request("server.reload_config", json!({}));
    crate::support::wait_for_file(&started, Duration::from_secs(10));

    // While asynchronous planning is blocked in the dormant pane's gate, type text without Enter
    // into the eligible ended pane.
    session.request(
        "pane.send_text",
        json!({"pane_id":ended_pane,"text":"ECHO_DRAFT_INPUT"}),
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(25),
        || pane_read_recent_contains(&session.socket, &ended_pane, "ECHO_DRAFT_INPUT")
    ));

    // Release the gate; the pass finishes now and must reject closing `ended_pane`
    // and reset its ended age from the new input.
    fs::write(&released, "go").unwrap();
    crate::support::wait_for_file(&finished, Duration::from_secs(2));
    thread::sleep(Duration::from_millis(400));

    assert!(
        session.closes().is_empty(),
        "ended pane with fresh input must not close when the pending pass finishes: {:?}",
        session.closes()
    );
    assert_eq!(
        session.request("pane.get", json!({"pane_id":ended_pane}))["pane"]["pane_id"],
        ended_pane
    );
    assert!(pane_read_recent_contains(
        &session.socket,
        &ended_pane,
        "ECHO_DRAFT_INPUT"
    ));
    let plan = session.plan();
    assert!(
        plan["spared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pane| pane["pane_id"] == ended_pane && pane["exemption"] == "too-young"),
        "{plan}"
    );

    // Once `ended_age_secs` elapses from the new input, the ended pane becomes eligible again and closes.
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session
            .closes()
            .iter()
            .any(|line| line["pane"] == ended_pane)
    ));
    dormant_agent.stop();
}

#[test]
fn auto_close_switching_close_to_report_stops_closing_on_the_next_pass() {
    let session = Session::new("[auto_close]\nmode = 'off'\n");
    let split = run_cli_json(
        &session.socket,
        &["pane", "split", &session.pane, "--direction", "right"],
    );
    let second = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    session.request("pane.set_pinned", json!({"pane_id":second,"pinned":true}));

    let config_path = session
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    fs::write(
        &config_path,
        "onboarding = false\n[auto_close]\nmode = 'close'\nplain_shell_age_secs = 2\npass_floor_secs = 1\n",
    )
    .unwrap();
    session.request("server.reload_config", json!({}));

    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session.closes().len() == 1
    ));
    assert_eq!(session.closes()[0]["pane"], session.pane);
    assert_eq!(
        session.request("ping", json!({}))["auto_close"],
        json!({"mode":"close","waiting":0,"closed_24h":1})
    );

    fs::write(
        &config_path,
        "onboarding = false\n[auto_close]\nmode = 'report'\nplain_shell_age_secs = 2\npass_floor_secs = 1\n",
    )
    .unwrap();
    session.request("server.reload_config", json!({}));
    session.request("pane.set_pinned", json!({"pane_id":second,"pinned":false}));

    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || session.reports().len() == 1
    ));
    assert_eq!(session.reports()[0]["pane"], second);
    assert_eq!(session.reports()[0]["by"], "desk");
    assert_eq!(session.reports()[0]["reason"], "plain-shell");
    assert_eq!(session.closes().len(), 1);
    assert_eq!(
        session.request("pane.get", json!({"pane_id":second}))["pane"]["pane_id"],
        second
    );
    assert_eq!(
        session.request("ping", json!({}))["auto_close"],
        json!({"mode":"report","waiting":0,"closed_24h":1})
    );
}
