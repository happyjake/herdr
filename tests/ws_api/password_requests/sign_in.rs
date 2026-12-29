use super::*;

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

#[test]
fn sign_in_request_projects_the_site_and_records_only_the_allowed_fields() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    fixture.install_stand_in_helper();
    let pane = fixture.pane();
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
                "name": "xn--bcher-kva.example:443", "purpose": "For the test request",
                "sign_in": {"site": "xn--bcher-kva.example:443", "link": link, "words": words,
                    "code_back": true, "path": "/usr/bin/true", "cwd": "~/project", "project": "~/project"}
            }
        }])
    );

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
            "secret": {"name": "xn--bcher-kva.example:443", "sign_in": {
                "site": "xn--bcher-kva.example:443", "code_back": true,
                "path": "/usr/bin/true", "cwd": "~/project", "project": "~/project"
            }}
        })
    );
    assert_eq!(entries, vec![line]);
}
