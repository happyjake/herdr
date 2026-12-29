use super::*;
use std::os::unix::fs::PermissionsExt as _;

const SIGN_IN_TOOL_CODE: &str = "ABCD-1234";

fn claim(cwd: &Path, link: &str, words: &str, code_back: bool) -> Value {
    json!({"prompt": "", "secret": {
        "kind": "sign-in", "purpose": "For the test request",
        "sign_in": {
            "path": "/usr/bin/true", "argv": ["true", "authenticate"], "cwd": cwd,
            "link": link, "words": words, "code_back": code_back
        }
    }})
}

fn launch(fixture: &Fixture, pane: &str, tag: &str, params: &Value) -> (PathBuf, Value) {
    let dir = fixture.launch_with_prompt(pane, "raw", 1, tag, &params.to_string());
    let opened = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
    (dir, opened)
}

fn assert_sign_in_end_record(
    raw: &str,
    params: &Value,
    id: &str,
    pane: &str,
    outcome: &str,
    pane_label: Option<&str>,
) {
    let (raw_line, line) = raw
        .lines()
        .map(|raw_line| (raw_line, serde_json::from_str::<Value>(raw_line).unwrap()))
        .find(|(_, line)| line["id"] == id)
        .unwrap_or_else(|| panic!("missing record for {id}"));
    let input = &params["secret"]["sign_in"];
    let asked_at = line["asked_at"].as_u64().unwrap();
    let ended_at = line["ended_at"].as_u64().unwrap();
    assert!(ended_at >= asked_at);
    let mut expected = json!({
        "id": id, "asks": "sign-in", "checked": true,
        "requester": {"program": "herdr", "path": std::env::current_exe().unwrap(), "system": false},
        "command": "true authenticate", "asked_at": asked_at, "ended_at": ended_at,
        "pane_id": pane, "outcome": outcome,
        "secret": {"name": "example.com", "sign_in": {
            "site": "example.com", "code_back": input["code_back"],
            "path": "/usr/bin/true", "cwd": "~", "project": "~"
        }}
    });
    if let Some(label) = pane_label {
        expected["pane_label"] = json!(label);
    }
    if outcome == "declined" {
        expected["by"] = json!({"tier": "managing"});
    }
    assert_eq!(line, expected);

    let marker = secret_marker(id);
    for text in [
        input["link"].as_str().unwrap(),
        input["words"].as_str().unwrap(),
        params["secret"]["purpose"].as_str().unwrap(),
        SIGN_IN_TOOL_CODE,
        &marker,
    ] {
        let encoded = serde_json::to_string(text).unwrap();
        assert!(!raw_line.contains(&encoded[1..encoded.len() - 1]));
    }
}

#[test]
fn sign_in_request_capability_is_advertised_on_both_transports() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let local = fixture.local("ping", json!({}));
    let remote = fixture.ws().request(&call("ping", "ping", json!({})));
    assert_eq!(local["result"]["capabilities"]["sign_in_requests"], true);
    assert_eq!(remote["result"]["capabilities"]["sign_in_requests"], true);
}

#[test]
fn sign_in_request_site_matches_the_url_host() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    fixture.install_stand_in_helper();
    let cwd = &fixture.server().base;
    let mut ws = fixture.ws();

    for (tag, link, host) in [
        (
            "default-port",
            "https://example.com:443/activate",
            "example.com",
        ),
        (
            "other-port",
            "https://example.com:8443/activate",
            "example.com:8443",
        ),
        (
            "capital-host",
            "https://EXAMPLE.COM/activate",
            "example.com",
        ),
        (
            "unicode-host",
            "https://bücher.example/activate",
            "xn--bcher-kva.example",
        ),
        (
            "ipv6-host",
            "https://[2001:0DB8:0:0::1]/activate",
            "[2001:db8::1]",
        ),
        (
            "pipe-query",
            "https://example.com/oauth/authorize?scope=openid|profile",
            "example.com",
        ),
        (
            "bracket-query",
            "https://example.com/oauth/authorize?redirect_uri=http://[::1]:8080/cb",
            "example.com",
        ),
        (
            "hash-route-fragment",
            "https://example.com/#/activate#code",
            "example.com",
        ),
        (
            "percent-in-query",
            "https://example.com/activate?code=%zz",
            "example.com",
        ),
    ] {
        let params = claim(cwd, link, "Open the link", false);
        let (dir, opened) = launch(&fixture, &pane, tag, &params);
        let id = opened["result"]["request_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{link}: {opened}"));
        let requests = fixture.get(&pane)["password_requests"].clone();
        assert_eq!(requests[0]["id"], id);
        assert_eq!(requests[0]["secret"]["name"], host, "{link}");
        assert_eq!(requests[0]["secret"]["sign_in"]["site"], host, "{link}");
        assert_eq!(requests[0]["secret"]["sign_in"]["link"], link);

        let decline = ws.request(&call(
            "decline",
            "password_request.decline",
            json!({"request_id": id}),
        ));
        assert_eq!(decline["result"]["type"], "ok");
        assert_eq!(
            helper_reply(&dir, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
            "declined"
        );
    }
}

#[test]
fn sign_in_request_projects_the_site_and_records_only_the_allowed_fields() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let mut subscriber = fixture.ws();
    let subscription = subscriber.request(&call(
        "subscribe",
        "events.subscribe",
        json!({"live_only": true, "subscriptions": [
            {"type": "pane.updated"},
            {"type": "pane.agent_status_changed", "pane_id": pane}
        ]}),
    ));
    assert_eq!(subscription["result"]["type"], "subscription_started");
    let cwd = fixture.server().base.join("home").join("project");
    fs::create_dir(&cwd).unwrap();
    let link = "https://BÜCHER.Example:443/activate?ticket=from-tool";
    let words = "Enter DEMO-1234\nThen open the activation page";
    let (dir, opened) = launch(&fixture, &pane, "signin", &claim(&cwd, link, words, true));
    assert_eq!(
        opened["result"]["type"], "password_request_opened",
        "{opened}"
    );
    assert_eq!(opened["result"]["seconds"], 600);
    let id = opened["result"]["request_id"].as_str().unwrap();

    let projected = fixture.get(&pane)["password_requests"].clone();
    let asked_at = projected[0]["asked_at"].as_u64().unwrap();
    let exe = std::env::current_exe().unwrap();
    assert_eq!(
        projected,
        json!([{
            "id": id, "asks": "sign-in", "checked": true,
            "requester": {"program": "herdr", "path": exe, "system": false},
            "command": "true authenticate", "prompt": "", "asked_at": asked_at,
            "ends_at": asked_at + 600, "secret": {
                "name": "xn--bcher-kva.example", "purpose": "For the test request",
                "sign_in": {"site": "xn--bcher-kva.example", "link": link, "words": words,
                    "code_back": true, "path": "/usr/bin/true", "cwd": "~/project", "project": "~/project"}
            }
        }])
    );
    let mut observe = |requests: &Value| {
        for (kind, pointer) in [
            ("pane_updated", "/data/pane"),
            ("pane.agent_status_changed", "/data"),
        ] {
            wait_for_event_matching(
                &mut |timeout| subscriber.read_json(timeout),
                kind,
                ASK_TIMEOUT,
                |event| {
                    let data = event.pointer(pointer).unwrap();
                    data["pane_id"] == pane && data["password_requests"] == *requests
                },
            );
        }
    };
    observe(&projected);
    let marked = fixture.local("password_request.mark_read", json!({"request_id": id}));
    assert_eq!(marked["result"]["type"], "ok");
    let mut expected_read = projected;
    expected_read[0]["read"] = json!(true);
    observe(&expected_read);

    let mut ws = fixture.ws();
    let marker = secret_marker(id);
    let answer = ws.request(&call(
        "answer",
        "password_request.answer",
        json!({
            "request_id": id, "password": marker, "with": "typed"
        }),
    ));
    assert_eq!(answer, json!({"id": "answer", "result": {"type": "ok"}}));
    assert_eq!(
        helper_reply(&dir, "ended-0", ASK_TIMEOUT),
        json!({
            "id": "ask", "result": {"type": "password_request_ended", "request_id": id, "outcome": "answered"}
        })
    );
    assert!(fixture.get(&pane).get("password_requests").is_none());
    assert!(fixture.get(&pane).get("password_graces").is_none());
    observe(&Value::Null);

    let entries = record_entries(&mut ws);
    let record = fs::read_to_string(fixture.record_path()).unwrap();
    assert!(!record.contains(&marker));
    let line: Value = serde_json::from_str(record.trim_end()).unwrap();
    let ended_at = line["ended_at"].as_u64().unwrap();
    assert!(ended_at >= asked_at);
    assert_eq!(
        line,
        json!({
            "id": id, "asks": "sign-in", "checked": true,
            "requester": {"program": "herdr", "path": exe, "system": false},
            "command": "true authenticate", "asked_at": asked_at, "ended_at": ended_at,
            "pane_id": pane, "outcome": "answered", "with": "typed", "by": {"tier": "managing"},
            "secret": {"name": "xn--bcher-kva.example", "sign_in": {
                "site": "xn--bcher-kva.example", "code_back": true,
                "path": "/usr/bin/true", "cwd": "~/project", "project": "~/project"
            }}
        })
    );
    assert_eq!(entries, vec![line]);
}

#[test]
fn plugin_events_omit_sign_in_requests_and_server_stop_ends_them() {
    let _lock = test_lock();
    for code_back in [false, true] {
        assert_sign_in_shutdown(code_back);
    }
}

fn assert_sign_in_shutdown(code_back: bool) {
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    fixture.install_stand_in_helper();
    let plugin = fixture.server().base.join("plugin");
    fs::create_dir(&plugin).unwrap();
    let hooks = plugin.join("hooks.jsonl");
    let command = format!(
        r#"printf '%s\n' "$HERDR_PLUGIN_EVENT_JSON" >> '{}'"#,
        hooks.display()
    );
    fs::write(
        plugin.join("herdr-plugin.toml"),
        format!(
            r#"id = "test.sign-in-events"
name = "Sign-in hook fixture"
version = "0.1.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos"]

[[events]]
on = "pane.agent_status_changed"
command = ["/bin/sh", "-c", {}]
"#,
            json!(command)
        ),
    )
    .unwrap();
    let linked = fixture.local("plugin.link", json!({"path": plugin, "enabled": true}));
    assert_eq!(linked["result"]["type"], "plugin_linked");
    let link = "https://example.com/activate?fixture=one";
    let words = format!("Copy the one-time code {SIGN_IN_TOOL_CODE}");
    let params = claim(&fixture.server().base.join("home"), link, &words, code_back);
    let (dir, opened) = launch(&fixture, &pane, "sign-in-shutdown", &params);
    let id = opened["result"]["request_id"].as_str().unwrap();
    assert_eq!(fixture.get(&pane)["password_requests"][0]["id"], id);

    let label = "Signed-in tool fixture";
    let renamed = fixture.local("pane.rename", json!({"pane_id": pane, "label": label}));
    assert_eq!(renamed["result"]["pane"]["label"], label);
    let hook = wait_for(ASK_TIMEOUT, || {
        fs::read_to_string(&hooks)
            .ok()
            .filter(|text| text.contains(label))
    });
    for private in ["password_requests", id, link, &words] {
        assert!(!hook.contains(private));
    }

    let stop = fixture.local("server.stop", json!({}));
    assert_eq!(stop["result"]["type"], "ok");
    let ended = helper_reply(&dir, "ended-0", ASK_TIMEOUT);
    assert_eq!(
        ended["result"],
        json!({"type": "password_request_ended", "request_id": id, "outcome": "server_ended"})
    );
    wait_for(ASK_TIMEOUT, || {
        (!fixture.server().socket_path.exists()).then_some(())
    });
    let raw = fs::read_to_string(fixture.record_path()).unwrap();
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(record["id"], id);
    assert_eq!(record["outcome"], "server_ended");
    assert!(record.get("by").is_none());
    assert!(record.get("with").is_none());
    assert_sign_in_end_record(&raw, &params, id, &pane, "server_ended", Some(label));
}

#[test]
fn sign_in_claim_refuses_mixed_targets_and_kinds() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let cwd = &fixture.server().base;
    let sign_in = claim(cwd, "https://example.com/", "Open the link", false);
    let run = json!({"path": "/usr/bin/true", "argv": ["true"], "cwd": cwd});
    let save =
        json!({"file": cwd.join(".env"), "project": cwd, "replaces": false, "creates": true});
    let refuse = |tag: &str, params: &Value| {
        let (_, reply) = launch(&fixture, &pane, tag, params);
        assert_eq!(
            reply["error"],
            json!({
                "code": "invalid_params", "message": "invalid password request parameters"
            }),
            "{tag}: {reply}"
        );
        assert!(fixture.get(&pane).get("password_requests").is_none());
    };

    for kind in ["key", "password", "code"] {
        let mut params = sign_in.clone();
        params["secret"]["kind"] = json!(kind);
        params["secret"]["name"] = json!("APP_KEY");
        params["secret"]["run"] = run.clone();
        refuse(kind, &params);
    }
    for (field, value) in [
        ("run", run.clone()),
        ("save", save.clone()),
        ("name", json!("APP_KEY")),
        ("step", json!(1)),
        ("steps", json!(2)),
    ] {
        let mut params = sign_in.clone();
        params["secret"][field] = value;
        refuse(field, &params);
    }
    let mut saved_key = sign_in.clone();
    saved_key["secret"]["kind"] = json!("key");
    saved_key["secret"]["name"] = json!("APP_KEY");
    saved_key["secret"]["save"] = save;
    refuse("key-with-save", &saved_key);

    let null_target = json!({"prompt": "", "secret": {
        "name": "APP_KEY", "kind": "key", "run": run, "sign_in": null
    }});
    refuse("null-target", &null_target);
    assert!(record_entries(&mut fixture.ws()).is_empty());
    assert!(!fixture.record_path().exists());
}

#[test]
fn sign_in_record_reads_unknown_outcomes_and_answer_sources() {
    use std::io::Write as _;

    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(fixture.record_path())
        .unwrap();
    let unknown_outcome = json!({
        "id": "pr_unknown-outcome1", "asks": "sign-in", "checked": true,
        "requester": {"program": "herdr", "path": "/usr/bin/herdr", "system": false},
        "command": "true authenticate", "asked_at": 1, "ended_at": 2,
        "pane_id": "w1:p1", "outcome": "future_outcome",
        "secret": {"name": "example.com", "sign_in": {
            "site": "example.com", "code_back": false, "path": "/usr/bin/true", "cwd": "/project"
        }}
    });
    writeln!(log, "{unknown_outcome}").unwrap();
    let mut unknown_source = unknown_outcome.clone();
    unknown_source["id"] = json!("pr_unknown-source11");
    unknown_source["outcome"] = json!("answered");
    unknown_source["secret"]["sign_in"]["code_back"] = json!(true);
    unknown_source["with"] = json!("future_source");
    writeln!(log, "{unknown_source}").unwrap();
    drop(log);

    assert_eq!(
        record_entries(&mut fixture.ws()),
        vec![unknown_source, unknown_outcome]
    );
}

#[test]
fn sign_in_record_keeps_pane_metadata_and_pages_across_request_kinds() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let mut ws = fixture.ws();
    let mut decline = |dir: &Path, id: &str| {
        let reply = ws.request(&call(
            "decline",
            "password_request.decline",
            json!({"request_id": id}),
        ));
        assert_eq!(reply["result"]["type"], "ok");
        assert_eq!(
            helper_reply(dir, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
            "declined"
        );
    };

    let password_pane = fixture.pane();
    let (password_dir, password_id) = open_one(&fixture, &password_pane, "wait", "record-password");
    decline(&password_dir, &password_id);

    fixture.install_stand_in_helper();
    let sign_in_pane = fixture.pane();
    assert_ne!(password_pane, sign_in_pane);
    let label = "Deployment pane";
    let renamed = fixture.local(
        "pane.rename",
        json!({"pane_id": sign_in_pane, "label": label}),
    );
    assert_eq!(renamed["result"]["pane"]["label"], label);
    let reported = fixture.local("pane.report_agent", json!({
        "pane_id": sign_in_pane, "source": "record-fixture", "agent": "codex", "state": "working"
    }));
    assert_eq!(reported["result"]["type"], "ok", "{reported}");
    let mut params = claim(
        &fixture.server().base,
        "https://example.com/",
        "Open the link",
        false,
    );
    params["secret"]["sign_in"]["argv"] = json!(["true", "authenticate", "x".repeat(4100)]);
    let (sign_in_dir, opened) = launch(&fixture, &sign_in_pane, "record-sign-in", &params);
    let sign_in_id = opened["result"]["request_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"));
    decline(&sign_in_dir, sign_in_id);

    let mut page = |params| {
        let reply = ws.request(&call("record", "password_request.record", params));
        assert_eq!(reply["result"]["type"], "password_request_record");
        reply["result"].clone()
    };
    let filtered = page(json!({"pane_id": sign_in_pane}));
    assert_eq!(filtered["entries"].as_array().unwrap().len(), 1);
    let sign_in = &filtered["entries"][0];
    assert_eq!(sign_in["id"], sign_in_id);
    assert_eq!(sign_in["pane_id"], sign_in_pane);
    assert_eq!(sign_in["asks"], "sign-in");
    assert_eq!(sign_in["pane_label"], label);
    assert_eq!(sign_in["agent"], "codex");
    assert_eq!(sign_in["command_cut"], true);
    let command_prefix = "true authenticate ";
    assert_eq!(
        sign_in["command"],
        format!(
            "{command_prefix}{}",
            "x".repeat(4096 - command_prefix.len())
        )
    );

    let first = page(json!({"limit": 1}));
    assert_eq!(first["entries"], json!([sign_in]));
    let next = first["next"].as_str().unwrap();
    assert_eq!(next, format!("1.{sign_in_id}"));
    let second = page(json!({"limit": 1, "before": next}));
    assert_eq!(second["entries"].as_array().unwrap().len(), 1);
    let password = &second["entries"][0];
    assert_eq!(password["id"], password_id);
    assert_eq!(password["pane_id"], password_pane);
    assert_eq!(password["prompt"], r"Fixture\n\u{202e}prompt");
    assert!(second.get("next").is_none());

    let raw = fs::read_to_string(fixture.record_path()).unwrap();
    let rows: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows, vec![password.clone(), sign_in.clone()]);
}

#[test]
fn sign_in_request_rejects_invalid_claims_and_foreign_callers() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let valid = claim(
        &fixture.server().base,
        "https://example.com/",
        "Open the link",
        true,
    );
    let (_, reply) = launch(&fixture, &pane, "sign-in-foreign", &valid);
    assert_eq!(reply["error"]["code"], "password_request_caller");
    assert_eq!(
        reply["error"]["message"],
        "caller is not the server's Herdr executable"
    );

    fixture.install_stand_in_helper();
    let mut invalid = Vec::new();
    for (label, pointer, bad) in [
        ("http", "/secret/sign_in/link", json!("http://example.com/")),
        ("relative", "/secret/sign_in/link", json!("/activate")),
        (
            "missing-host",
            "/secret/sign_in/link",
            json!("https:///activate"),
        ),
        (
            "invalid-host",
            "/secret/sign_in/link",
            json!("https://[invalid]/"),
        ),
        (
            "username",
            "/secret/sign_in/link",
            json!("https://user@example.com/"),
        ),
        (
            "password",
            "/secret/sign_in/link",
            json!("https://:pass@example.com/"),
        ),
        (
            "empty-user-info",
            "/secret/sign_in/link",
            json!("https://@example.com/"),
        ),
        (
            "invalid-port",
            "/secret/sign_in/link",
            json!("https://example.com:65536/"),
        ),
        (
            "empty-port",
            "/secret/sign_in/link",
            json!("https://example.com:/"),
        ),
        (
            "embedded-space",
            "/secret/sign_in/link",
            json!("https://example.com/a b"),
        ),
        (
            "embedded-tab",
            "/secret/sign_in/link",
            json!("https://example.com/a\tb"),
        ),
        (
            "backslash",
            "/secret/sign_in/link",
            json!(r"https://example.com\activate"),
        ),
        (
            "backslash-in-query",
            "/secret/sign_in/link",
            json!(r"https://example.com/activate?code=a\b"),
        ),
        (
            "invalid-percent-escape-in-host",
            "/secret/sign_in/link",
            json!("https://%zz.example/activate"),
        ),
        (
            "long-link",
            "/secret/sign_in/link",
            json!(format!("https://e.test/{}", "é".repeat(1986))),
        ),
        (
            "long-words",
            "/secret/sign_in/words",
            json!("é".repeat(2001)),
        ),
        (
            "many-lines",
            "/secret/sign_in/words",
            json!(vec!["line"; 21].join("\n")),
        ),
        (
            "carriage-return",
            "/secret/sign_in/words",
            json!("line\r\n"),
        ),
        ("nul", "/secret/sign_in/words", json!("line\0")),
        ("tab", "/secret/sign_in/words", json!("line\t")),
        (
            "escape",
            "/secret/sign_in/words",
            json!("\u{1b}[32mline\u{1b}[0m"),
        ),
        (
            "c1-escape",
            "/secret/sign_in/words",
            json!("\u{009b}32mline"),
        ),
        (
            "unicode-line-separator",
            "/secret/sign_in/words",
            json!("line\u{2028}line"),
        ),
        (
            "bidirectional-override",
            "/secret/sign_in/words",
            json!("code \u{202e}ABCD-1234"),
        ),
        ("relative-program", "/secret/sign_in/path", json!("tool")),
        (
            "parent-cwd",
            "/secret/sign_in/cwd",
            json!("/project/../other"),
        ),
        ("missing-program-name", "/secret/sign_in/argv", json!([])),
        (
            "nul-argument",
            "/secret/sign_in/argv",
            json!(["tool", "a\0b"]),
        ),
        (
            "purpose-too-long",
            "/secret/purpose",
            json!("x".repeat(201)),
        ),
        ("purpose-empty", "/secret/purpose", json!("")),
        ("unexpected-prompt", "/prompt", json!("Enter code")),
    ] {
        let mut params = valid.clone();
        *params.pointer_mut(pointer).unwrap() = bad;
        invalid.push((label, params));
    }
    let mut name = valid.clone();
    name["secret"]["name"] = json!("other.example");
    invalid.push(("caller-name", name));
    let mut site = valid.clone();
    site["secret"]["sign_in"]["site"] = json!("other.example");
    invalid.push(("caller-site", site));
    let mut missing_code_back = valid.clone();
    missing_code_back["secret"]["sign_in"]
        .as_object_mut()
        .unwrap()
        .remove("code_back");
    invalid.push(("missing-code-back", missing_code_back));

    // Validation happens before placement and the executable check.
    for (label, params) in invalid {
        let reply = fixture.local("password_request.ask", params);
        assert_eq!(
            reply["error"],
            json!({
                "code": "invalid_params", "message": "invalid password request parameters"
            }),
            "{label}"
        );
    }
    let (_, reply) = launch(&fixture, &pane, "sign-in-verified", &valid);
    assert_eq!(
        reply["result"]["type"], "password_request_opened",
        "{reply}"
    );
    assert!(!fixture.record_path().exists());
}

#[test]
fn sign_in_refused_answers_leave_the_request_unchanged_until_decline() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let cwd = fixture.server().base.join("home");
    let mut ws = fixture.ws();
    for code_back in [false, true] {
        let prefix = "https://example.com/";
        let link = format!("{prefix}{}", "é".repeat(2000 - prefix.len()));
        let mut lines = ["line"; 19];
        lines[0] = SIGN_IN_TOOL_CODE;
        let mut words = lines.join("\n");
        let remaining = 2000 - words.len() - 1;
        words.push('\n');
        words.push_str(&"é".repeat(remaining));
        let params = claim(&cwd, &link, &words, code_back);
        let (dir, opened) = launch(&fixture, &pane, &format!("code-back-{code_back}"), &params);
        let id = opened["result"]["request_id"].as_str().unwrap();
        let marker = secret_marker(id);
        let before = fixture.get(&pane)["password_requests"].clone();
        assert_eq!(before[0]["secret"]["sign_in"]["site"], "example.com");
        assert_eq!(before[0]["secret"]["sign_in"]["words"], words);
        assert_eq!(before[0]["secret"]["sign_in"]["link"], link);
        let record_before = record_entries(&mut ws);
        let invalid_password = "invalid password request parameters";
        let invalid_source = "sign-in codes must be sent with typed";
        let mut refused = vec![
            (
                json!({"request_id": id, "password": "" , "with": "typed"}),
                invalid_password,
            ),
            (
                json!({"request_id": id, "password": "two\nlines", "with": "typed"}),
                invalid_password,
            ),
            (
                json!({"request_id": id, "password": "é".repeat(501), "with": "typed"}),
                invalid_password,
            ),
            (
                json!({"request_id": id, "password": "code", "with": null}),
                invalid_password,
            ),
            (
                json!({"request_id": id, "password": "code", "with": "grace"}),
                invalid_password,
            ),
        ];
        if code_back {
            refused.extend([
                (
                    json!({"request_id": id, "password": marker, "with": "kept"}),
                    invalid_source,
                ),
                (
                    json!({"request_id": id, "password": marker}),
                    invalid_source,
                ),
                (
                    json!({"request_id": id, "password": marker, "with": "typed", "grace": true}),
                    "this request does not support a password grace",
                ),
            ]);
        } else {
            refused.push((
                json!({"request_id": id, "password": marker, "with": "typed"}),
                "this sign-in request does not accept a code",
            ));
        }
        for (params, message) in refused {
            let reply = ws.request(&call("answer", "password_request.answer", params));
            assert_eq!(
                reply["error"],
                json!({"code": "invalid_params", "message": message})
            );
            assert_eq!(fixture.get(&pane)["password_requests"], before);
            assert_eq!(record_entries(&mut ws), record_before);
            assert!(!dir.join("ended-0").exists());
        }
        let reply = ws.request(&call(
            "decline",
            "password_request.decline",
            json!({"request_id": id}),
        ));
        assert_eq!(reply["result"]["type"], "ok");
        let ended = helper_reply(&dir, "ended-0", ASK_TIMEOUT);
        assert_eq!(
            ended["result"],
            json!({"type": "password_request_ended", "request_id": id, "outcome": "declined"})
        );
        assert!(fixture.get(&pane).get("password_requests").is_none());
        let entries = record_entries(&mut ws);
        assert_eq!(entries.len(), record_before.len() + 1);
        assert_eq!(entries[0]["outcome"], "declined");
        assert_eq!(entries[0]["by"], json!({"tier": "managing"}));
        assert!(entries[0].get("with").is_none());
        let raw = fs::read_to_string(fixture.record_path()).unwrap();
        assert_sign_in_end_record(&raw, &params, id, &pane, "declined", None);
    }
}

#[test]
fn sign_in_request_ends_when_the_caller_closes_its_socket() {
    let _lock = test_lock();
    for code_back in [false, true] {
        assert_sign_in_disconnected(code_back);
    }
}

fn assert_sign_in_disconnected(code_back: bool) {
    let fixture = Fixture::start(&[]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let params = claim(
        &fixture.server().base.join("home"),
        "https://example.com/",
        &format!("Copy {SIGN_IN_TOOL_CODE}, then open the link"),
        code_back,
    );
    let dir = fixture.launch_with_prompt(
        &pane,
        "raw-disconnect",
        1,
        "sign-in-disconnect",
        &params.to_string(),
    );
    let opened = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
    let id = opened["result"]["request_id"].as_str().unwrap();
    assert_eq!(fixture.get(&pane)["password_requests"][0]["id"], id);
    fs::write(dir.join("release"), b"").unwrap();
    wait_for(ASK_TIMEOUT, || {
        fixture
            .get(&pane)
            .get("password_requests")
            .is_none()
            .then_some(())
    });
    let record = record_entries(&mut fixture.ws());
    fs::write(dir.join("finished"), b"").unwrap();
    wait_for(ASK_TIMEOUT, || {
        dir.join("alive-after-disconnect").exists().then_some(())
    });
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["id"], id);
    assert_eq!(record[0]["outcome"], "command_ended");
    assert!(record[0].get("with").is_none());
    assert!(record[0].get("by").is_none());
    let raw = fs::read_to_string(fixture.record_path()).unwrap();
    assert_sign_in_end_record(&raw, &params, id, &pane, "command_ended", None);
}

#[test]
fn sign_in_request_expires_and_closes_the_held_reply() {
    let _lock = test_lock();
    for code_back in [false, true] {
        assert_sign_in_expired(code_back);
    }
}

fn assert_sign_in_expired(code_back: bool) {
    let fixture = Fixture::start(&[("HERDR_TEST_PASSWORD_REQUEST_SECS", "2")]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
    let params = claim(
        &fixture.server().base.join("home"),
        "https://example.com/",
        &format!("Copy {SIGN_IN_TOOL_CODE}, then open the link"),
        code_back,
    );
    let (dir, opened) = launch(&fixture, &pane, "sign-in-expiry", &params);
    assert_eq!(opened["result"]["seconds"], 2);
    let id = opened["result"]["request_id"].as_str().unwrap();
    let ended = helper_reply(&dir, "ended-0", ASK_TIMEOUT);
    assert_eq!(
        ended["result"],
        json!({"type": "password_request_ended", "request_id": id, "outcome": "expired"})
    );
    wait_for(ASK_TIMEOUT, || dir.join("closed-0").exists().then_some(()));
    let record = record_entries(&mut fixture.ws());
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["id"], id);
    assert_eq!(record[0]["outcome"], "expired");
    assert!(fixture.get(&pane).get("password_requests").is_none());
    let raw = fs::read_to_string(fixture.record_path()).unwrap();
    assert_sign_in_end_record(&raw, &params, id, &pane, "expired", None);
}

#[test]
fn private_pane_sign_in_request_opens_and_ends_without_a_record() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let dir = base.join("private-sign-in");
    fs::create_dir_all(&dir).unwrap();
    let params = claim(&dir, "https://example.com/", "Open the link", false);
    fs::write(dir.join("prompt"), params.to_string()).unwrap();

    let exe = std::env::current_exe().unwrap();
    let plan = json!({
        "argv": ["/bin/sh", "-c", "PW_TEST_PATH=\"$PATH\" \"$@\" & wait", "fixture",
            exe.to_str().unwrap(), "--ignored", "--exact", "password_requests::ask_child"],
        "env": {"PW_TEST_DIR": dir, "PW_TEST_SOCKET": base.join("runtime/herdr.sock"),
            "PW_TEST_MODE": "raw", "PW_TEST_COUNT": "1"},
        "stays": []
    });
    let launcher = base.join("launcher");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{}'\n",
            plan.to_string().replace('\'', "'\"'\"'")
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = Fixture::start_with_config(
        base,
        &format!("[private_panes]\nlauncher = {launcher:?}\n"),
        &[],
    );
    fixture.install_stand_in_helper();

    let addr = fixture.server().ws_addr;
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut upgrade = format!("ws://{addr}/?private=1")
        .into_client_request()
        .unwrap();
    upgrade.headers_mut().insert(
        tungstenite::http::header::AUTHORIZATION,
        format!("Bearer {TEST_TOKEN}").parse().unwrap(),
    );
    let mut private_ws = WsClient {
        websocket: complete_client_handshake(upgrade, stream),
    };
    let spawned = private_ws.request(&call(
        "spawn",
        "pane.spawn_private",
        json!({"key": "fixture", "cwd": dir}),
    ));
    let pane = spawned["result"]["pane_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{spawned}"));

    let opened = helper_reply(&dir, "opened-0", ASK_TIMEOUT);
    let id = opened["result"]["request_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"));
    let params = json!({"pane_id": pane});
    let private = private_ws.request(&call("get", "pane.get", params.clone()));
    assert_eq!(private["result"]["pane"]["password_requests"][0]["id"], id);
    assert!(fixture.local("pane.get", params).get("error").is_some());

    let outcome = json!({"request_id": id});
    let mut public_ws = fixture.ws();
    let public_decline = public_ws.request(&call(
        "decline",
        "password_request.decline",
        outcome.clone(),
    ));
    assert_eq!(public_decline["error"]["code"], "password_request_closed");
    let private_decline = private_ws.request(&call("decline", "password_request.decline", outcome));
    assert_eq!(private_decline["result"]["type"], "ok");
    assert_eq!(
        helper_reply(&dir, "ended-0", ASK_TIMEOUT)["result"]["outcome"],
        "declined"
    );
    assert!(record_entries(&mut private_ws).is_empty());
    assert!(!fixture.record_path().exists());
}
