use std::collections::HashMap;

use super::*;

fn protocol_schema_entry<T: schemars::JsonSchema>(name: &str) -> serde_json::Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
    rewrite_schema_refs(&mut schema, name);
    schema
}

fn rewrite_schema_refs(value: &mut serde_json::Value, schema_name: &str) {
    match value {
        serde_json::Value::Object(object) => {
            if let Some(serde_json::Value::String(reference)) = object.get_mut("$ref") {
                if let Some(path) = reference.strip_prefix("#/") {
                    *reference = format!("#/schemas/{schema_name}/{path}");
                }
            }
            for child in object.values_mut() {
                rewrite_schema_refs(child, schema_name);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_schema_refs(item, schema_name);
            }
        }
        _ => {}
    }
}

fn protocol_schema_document() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Herdr API",
        "schema_version": 1,
        "protocol": crate::protocol::PROTOCOL_VERSION,
        "schemas": {
            "request": protocol_schema_entry::<Request>("request"),
            "success_response": protocol_schema_entry::<SuccessResponse>("success_response"),
            "error_response": protocol_schema_entry::<ErrorResponse>("error_response"),
            "credential_refusal_code": protocol_schema_entry::<CredentialRefusalCode>("credential_refusal_code"),
            "event": protocol_schema_entry::<EventEnvelope>("event"),
            "subscription_event": protocol_schema_entry::<SubscriptionEventEnvelope>("subscription_event"),
        },
    })
}

#[test]
fn request_uses_dot_method_names() {
    let request = Request {
        id: "req_1".into(),
        method: Method::WorkspaceCreate(WorkspaceCreateParams {
            caller_pane_id: None,
            claimed_starter: None,
            peer: None,
            source_workspace_id: None,
            cwd: Some("/tmp".into()),
            focus: true,
            label: Some("api".into()),
            env: Default::default(),
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "workspace.create");
}

#[test]
fn workspace_close_group_intent_defaults_false_and_round_trips() {
    let request: Request = serde_json::from_value(serde_json::json!({
        "id": "close",
        "method": "workspace.close",
        "params": { "workspace_id": "w1" }
    }))
    .unwrap();
    assert!(matches!(
        request.method,
        Method::WorkspaceClose(WorkspaceCloseParams {
            close_group: false,
            ..
        })
    ));

    let explicit = Request {
        id: "close-group".into(),
        method: Method::WorkspaceClose(WorkspaceCloseParams {
            workspace_id: "w1".into(),
            close_group: true,
        }),
    };
    let json = serde_json::to_value(&explicit).unwrap();
    assert_eq!(json["params"]["close_group"], true);
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), explicit);
}

#[test]
fn pane_close_request_defaults_optional_by_and_reason_and_round_trips() {
    let legacy: Request = serde_json::from_value(serde_json::json!({
        "id": "close",
        "method": "pane.close",
        "params": { "pane_id": "w1:p1" }
    }))
    .unwrap();
    assert_eq!(
        legacy.method,
        Method::PaneClose(PaneCloseParams::new("w1:p1"))
    );
    let legacy_json = serde_json::to_value(&legacy).unwrap();
    assert_eq!(
        legacy_json["params"],
        serde_json::json!({"pane_id": "w1:p1"})
    );

    for (by, by_name, reason) in [
        (PaneCloseBy::Desk, "desk", None),
        (PaneCloseBy::Phone, "phone", Some("dormant")),
        (PaneCloseBy::Cli, "cli", Some("ended")),
        (PaneCloseBy::Api, "api", Some("plain-shell")),
    ] {
        let explicit = Request {
            id: "close-explicit".into(),
            method: Method::PaneClose(PaneCloseParams {
                pane_id: "w1:p1".into(),
                by: Some(by),
                reason: reason.map(str::to_owned),
            }),
        };
        let json = serde_json::to_value(&explicit).unwrap();
        assert_eq!(json["params"]["pane_id"], "w1:p1");
        assert_eq!(json["params"]["by"], by_name);
        assert_eq!(json["params"]["reason"].as_str(), reason);
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), explicit);
    }
}

#[test]
fn pane_set_pinned_request_names_both_directions_with_one_method() {
    for pinned in [true, false] {
        let request: Request = serde_json::from_value(serde_json::json!({
            "id": "req_pin",
            "method": "pane.set_pinned",
            "params": { "pane_id": "w1:p1", "pinned": pinned },
        }))
        .unwrap();

        assert_eq!(
            request.method,
            Method::PaneSetPinned(PaneSetPinnedParams {
                pane_id: "w1:p1".into(),
                pinned,
            })
        );
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["method"], "pane.set_pinned");
        assert_eq!(json["params"]["pinned"], pinned);
    }
}

#[test]
fn input_activity_is_optional_in_legacy_pane_info() {
    let mut json = serde_json::json!({
        "pane_id":"w1:p1", "terminal_id":"term_1", "workspace_id":"w1",
        "tab_id":"w1:t1", "focused":false, "agent_status":"unknown", "revision":0
    });
    let legacy: PaneInfo = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(legacy.input_or_command_at, None);
    assert!(serde_json::to_value(legacy)
        .unwrap()
        .get("input_or_command_at")
        .is_none());
    json["input_or_command_at"] = 1_700_000_000_u64.into();
    let current: PaneInfo = serde_json::from_value(json).unwrap();
    assert_eq!(current.input_or_command_at, Some(1_700_000_000));
    assert_eq!(
        serde_json::to_value(current).unwrap()["input_or_command_at"],
        1_700_000_000_u64
    );
}

#[test]
fn pane_info_defaults_a_missing_pin_to_unpinned() {
    let pane: PaneInfo = serde_json::from_value(serde_json::json!({
        "pane_id": "pane_1",
        "terminal_id": "terminal_1",
        "workspace_id": "workspace_1",
        "tab_id": "tab_1",
        "focused": true,
        "agent_status": "unknown",
        "revision": 0
    }))
    .unwrap();

    assert!(
        !pane.pinned,
        "a pane read from a server that predates the pin is not pinned"
    );
    assert_eq!(
        serde_json::to_value(&pane).unwrap()["pinned"],
        false,
        "this server always states it, so a client can tell the two apart"
    );
}

#[test]
fn pane_info_started_by_is_explicit_and_round_trips_closed_chains() {
    let legacy = serde_json::json!({
        "pane_id": "w1:p1", "terminal_id": "term_1", "workspace_id": "w1",
        "tab_id": "w1:t1", "focused": false, "agent_status": "unknown", "revision": 0
    });
    let pane: PaneInfo = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(pane).unwrap().get("started_by"),
        Some(&serde_json::Value::Null)
    );
    for started_by in [
        serde_json::json!({"pane_id":"w2:p3"}),
        serde_json::json!({"closed":{"label":"starter"}}),
        serde_json::json!({"closed":{"label":"helper","started_by":{"closed":{"label":"starter","started_by":{"pane_id":"w2:p3"}}}}}),
    ] {
        let mut input = legacy.clone();
        input["started_by"] = started_by.clone();
        let pane: PaneInfo = serde_json::from_value(input).unwrap();
        assert_eq!(
            serde_json::to_value(pane).unwrap()["started_by"],
            started_by
        );
    }
}

#[test]
fn pane_info_claimed_starter_is_explicit_and_independent_of_started_by() {
    let mut input = serde_json::json!({
        "pane_id": "w1:p1", "terminal_id": "term_1", "workspace_id": "w1",
        "tab_id": "w1:t1", "focused": false, "agent_status": "unknown", "revision": 0,
        "started_by": {"closed": {"label": "launcher"}}
    });
    let pane: PaneInfo = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(pane).unwrap().get("claimed_starter"),
        Some(&serde_json::Value::Null)
    );

    input["claimed_starter"] = serde_json::json!({"pane_ref": "alpha/w2:p3"});
    let pane: PaneInfo = serde_json::from_value(input.clone()).unwrap();
    let output = serde_json::to_value(pane).unwrap();
    assert_eq!(output["claimed_starter"], input["claimed_starter"]);
    assert_eq!(output["started_by"], input["started_by"]);
}

#[test]
fn agent_start_and_prompt_requests_round_trip() {
    let start = Request {
        id: "start".into(),
        method: Method::AgentStart(AgentStartParams {
            name: "reviewer".into(),
            kind: "pi".into(),
            pane_id: "w1:p2".into(),
            args: vec!["--no-session".into()],
            timeout_ms: Some(30_000),
        }),
    };
    let start_json = serde_json::to_value(&start).unwrap();
    assert_eq!(start_json["method"], "agent.start");
    assert_eq!(start_json["params"]["pane_id"], "w1:p2");
    assert_eq!(
        serde_json::from_value::<Request>(start_json).unwrap(),
        start
    );

    let prompt = Request {
        id: "prompt".into(),
        method: Method::AgentPrompt(AgentPromptParams {
            preserve_activity: false,
            target: "reviewer".into(),
            text: "review this".into(),
            expect_terminal: None,
            expect_agent: None,
            expect_session: None,
            if_status: Vec::new(),
            wait: None,
        }),
    };
    let prompt_json = serde_json::to_value(&prompt).unwrap();
    assert_eq!(prompt_json["method"], "agent.prompt");
    assert!(prompt_json["params"].get("expect_terminal").is_none());
    assert!(prompt_json["params"].get("expect_agent").is_none());
    assert!(prompt_json["params"].get("expect_session").is_none());
    assert!(prompt_json["params"].get("if_status").is_none());
    assert_eq!(
        serde_json::from_value::<Request>(prompt_json).unwrap(),
        prompt
    );

    let prompt_and_wait = Request {
        id: "prompt-and-wait".into(),
        method: Method::AgentPrompt(AgentPromptParams {
            preserve_activity: false,
            target: "reviewer".into(),
            text: "review this".into(),
            expect_terminal: Some("term_1".into()),
            expect_agent: Some("claude".into()),
            expect_session: Some("sess-1".into()),
            if_status: vec![AgentStatus::Idle, AgentStatus::Done],
            wait: Some(AgentPromptWaitOptions {
                until: vec![AgentStatus::Idle, AgentStatus::Done],
                timeout_ms: Some(120_000),
                submission_deadline: None,
            }),
        }),
    };
    let prompt_and_wait_json = serde_json::to_value(&prompt_and_wait).unwrap();
    assert_eq!(prompt_and_wait_json["params"]["expect_terminal"], "term_1");
    assert_eq!(prompt_and_wait_json["params"]["expect_agent"], "claude");
    assert_eq!(prompt_and_wait_json["params"]["expect_session"], "sess-1");
    assert_eq!(
        prompt_and_wait_json["params"]["if_status"],
        serde_json::json!(["idle", "done"])
    );
    assert_eq!(
        prompt_and_wait_json["params"]["wait"]["until"],
        serde_json::json!(["idle", "done"])
    );
    assert_eq!(
        prompt_and_wait_json["params"]["wait"]["timeout_ms"],
        120_000
    );
    assert_eq!(
        serde_json::from_value::<Request>(prompt_and_wait_json).unwrap(),
        prompt_and_wait
    );
}

#[test]
fn bundled_protocol_schema_refs_resolve_inside_bundle() {
    fn assert_no_standalone_refs(value: &serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(serde_json::Value::String(reference)) = object.get("$ref") {
                    assert!(
                        !reference.starts_with("#/$defs/"),
                        "schema bundle contains standalone ref {reference}"
                    );
                }
                for child in object.values() {
                    assert_no_standalone_refs(child);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert_no_standalone_refs(item);
                }
            }
            _ => {}
        }
    }

    assert_no_standalone_refs(&protocol_schema_document());
}

#[test]
fn pane_picture_schema_accepts_virtual_and_evicted_placements() {
    let virtual_picture = serde_json::json!({
        "fingerprint": "9f2c4dd683fe9120", "image_px": [100, 50],
        "line": 12, "rows_above": 0, "col": 4, "cols": 10, "rows": 4,
        "crop": [5, 0, 95, 50], "z": 0, "opaque": true, "kind": "virtual"
    });
    let evicted = serde_json::json!({
        "evicted": true, "line": 3, "rows_above": 1, "col": 0, "cols": 5, "rows": 2
    });
    for value in [virtual_picture, evicted.clone()] {
        let entry = serde_json::from_value::<PanePicture>(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(entry).unwrap(), value);
    }
    let mut invalid = evicted;
    invalid["evicted"] = false.into();
    assert!(serde_json::from_value::<PanePicture>(invalid).is_err());
}

#[test]
fn generated_protocol_schema_artifact_is_current() {
    let actual = format!(
        "{}\n",
        serde_json::to_string_pretty(&protocol_schema_document()).unwrap()
    );
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/next/api/herdr-api.schema.json");

    if std::env::var_os("HERDR_UPDATE_API_SCHEMA").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }

    let expected = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "failed to read {}; run `HERDR_UPDATE_API_SCHEMA=1 just test-one generated_protocol_schema_artifact_is_current`: {err}",
            path.display()
        )
    });
    assert_eq!(
        expected, actual,
        "generated API schema artifact is stale; run `HERDR_UPDATE_API_SCHEMA=1 just test-one generated_protocol_schema_artifact_is_current`"
    );
}

#[test]
fn protocol_schema_file_info_keeps_legacy_tree_and_error_envelopes() {
    use serde_json::json;

    // A server predating ordered trees leaves the capability out.
    let capabilities: NamedFilesCapability =
        serde_json::from_value(json!({"chunk_bytes": 32, "max_bytes": 64})).unwrap();
    assert!(!capabilities.info_tree_text);
    let params: PaneFileInfoParams =
        serde_json::from_value(json!({"pane_id":"pane","file_id":"file","version":"version"}))
            .unwrap();
    assert!(!params.tree_text);
    assert!(serde_json::to_value(params)
        .unwrap()
        .get("tree_text")
        .is_none());

    for contents in [json!({"value":null}), json!({"text":"null"})] {
        let mut part = contents;
        part["type"] = "tree".into();
        let typed: InfoPart = serde_json::from_value(part.clone()).unwrap();
        assert_eq!(serde_json::to_value(typed).unwrap(), part);
    }

    let error: ErrorResponse = serde_json::from_value(json!({
        "id": "file",
        "error": {"code": "info_malformed", "message": "invalid file",
                  "data": {"line": 1, "reason": "expected a value"}}
    }))
    .unwrap();
    assert_eq!(error.error.code, "info_malformed");

    let schema = protocol_schema_document();
    let definitions = &schema["schemas"]["error_response"]["$defs"];
    for (name, optional) in [("ErrorBody", "data"), ("FileInfoDiagnostic", "column")] {
        assert!(!definitions[name]["required"]
            .as_array()
            .unwrap()
            .contains(&json!(optional)));
    }
}

#[test]
fn ended_password_request_schema_has_an_optional_string_without_a_default() {
    let schema = serde_json::to_value(schemars::schema_for!(ResponseResult)).unwrap();
    let branch = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| branch["properties"]["type"]["const"] == "password_request_ended")
        .unwrap();
    let password = &branch["properties"]["password"];
    assert_eq!(password["type"], "string");
    assert!(!branch["required"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("password")));
    assert!(password.get("default").is_none(), "{password}");
}

#[test]
fn pane_file_typed_client_accepts_an_unfamiliar_kind() {
    let reply = serde_json::json!({
        "id": "preview",
        "result": {
            "type": "pane_file",
            "file": {
                "name": "report.bin", "path": "~/report.bin", "size": 17, "modified_ms": 10,
                "version": "v_test", "kind": "future_format", "media_type": "application/octet-stream",
                "exportable": true
            }
        }
    });
    let parsed = crate::api::client::parse_response_value(reply.clone()).unwrap();
    let ResponseResult::PaneFile { file, .. } = parsed.result else {
        panic!("expected file metadata");
    };
    assert_eq!(file.kind, PaneFileKind::Unknown);
    assert_eq!(file.name, "report.bin");
    assert_eq!(file.size, 17);
    assert!(file.exportable);
    assert!(serde_json::to_value(file).is_err());

    let mut bad = reply;
    bad["result"]["file"]["kind"] = 42.into();
    assert!(crate::api::client::parse_response_value(bad).is_err());

    let schema = protocol_schema_document();
    let kind = &schema["schemas"]["success_response"]["$defs"]["PaneFileKind"];
    assert_eq!(kind["type"], "string");
    assert!(kind.get("enum").is_none());
    assert_eq!(
        kind["examples"],
        serde_json::json!([
            "text", "image", "svg", "other", "audio", "video", "pdf", "archive", "model"
        ])
    );
}

#[test]
fn named_file_ticket_schema_explains_the_exclusive_inputs() {
    let schema = protocol_schema_document();
    let properties = &schema["schemas"]["request"]["$defs"]["PaneFileTicketParams"]["properties"];
    for field in ["version", "ticket"] {
        let description = properties[field]["description"].as_str().unwrap();
        assert!(
            description.contains("Provide exactly one of version and ticket."),
            "{description}"
        );
    }
}

#[test]
fn file_checkout_path_is_an_optional_wire_string() {
    let schema = protocol_schema_document();
    let checkout = &schema["schemas"]["success_response"]["$defs"]["FileCheckout"];
    assert_eq!(checkout["properties"]["path"]["type"], "string");
    assert!(!checkout["required"]
        .as_array()
        .unwrap()
        .iter()
        .any(|key| key == "path"));

    let legacy = serde_json::json!({"id":"c_test","name":"repo","branch":"main"});
    let mut current = legacy.clone();
    current["path"] = "src/report.txt".into();
    for wire in [legacy, current] {
        let checkout: FileCheckout = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(checkout).unwrap(), wire);
    }
}

#[test]
fn file_search_match_named_id_is_an_optional_wire_string() {
    let schema = protocol_schema_document();
    let entry = &schema["schemas"]["success_response"]["$defs"]["FileSearchMatch"];
    assert_eq!(entry["properties"]["named"]["type"], "string");
    assert!(!entry["required"]
        .as_array()
        .unwrap()
        .iter()
        .any(|key| key == "named"));

    let legacy =
        serde_json::json!({"id":"g_test","path":"src/report.txt","printed":"src/report.txt"});
    let mut current = legacy.clone();
    current["named"] = "f_test".into();
    for wire in [legacy, current] {
        let entry: FileSearchMatch = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(entry).unwrap(), wire);
    }
}

#[test]
fn prompt_picture_wire_fields_round_trip_without_a_path() {
    use serde_json::json;
    let request = json!({"id":"r","method":"pane.read","params":{
        "pane_id":"w1:p1","source":"recent","format":"text","strip_ansi":true,
        "named_files":true,"prompt_pictures":true
    }});
    let parsed: Request = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), request);
    let reply = json!({"id":"r","result":{
        "type":"pane_file","file":{"name":"Image #4.png","path":"","size":78,"modified_ms":12,
            "version":"v_test","kind":"image","media_type":"image/png","exportable":true},
        "prompt_picture":{"index":1,"ids":["pp_first","pp_second"]}
    }});
    let parsed: SuccessResponse = serde_json::from_value(reply.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), reply);
}

#[test]
fn named_file_methods_and_replies_round_trip_in_advertised_order() {
    use serde_json::json;

    let cases = [
        (
            "pane.files",
            json!({"pane_id":"w1:p1"}),
            json!({"type":"pane_files","files":[],"more":false}),
        ),
        (
            "pane.file.open",
            json!({"pane_id":"w1:p1","file_id":"f_test","preview":2,"place":{"from_byte":1}}),
            json!({
                "type":"pane_file","file":{
                    "name":"report.txt","path":"~/report.txt","size":2,"modified_ms":10,
                    "version":"v_test","kind":"text","media_type":"text/plain","exportable":true
                },
                "issue_base":"https://github.com/o/n/issues/",
                "text":{"content":"b","start_byte":1,"end_byte":2,"first_line":1,
                    "more_before":true,"more_after":false}
            }),
        ),
        (
            "pane.file.links",
            json!({"pane_id":"w1:p1","file_id":"f_test","version":"v_test","start_byte":0,"end_byte":8}),
            json!({
                "type":"pane_file_links","version":"v_test","partial":false,
                "links":[{"id":"fl_test","line":0,"start":0,"end":8,"text":"doc.md:2",
                    "at":{"line":2}}]
            }),
        ),
        (
            "pane.file.stat",
            json!({"pane_id":"w1:p1","file_id":"f_test"}),
            json!({
                "type":"pane_file_stat","version":"v_test","size":2,"modified_ms":10
            }),
        ),
        (
            "pane.file.chunk",
            json!({"pane_id":"w1:p1","file_id":"f_test","version":"v_test","offset":0}),
            json!({
                "type":"pane_file_chunk","offset":0,"bytes_b64":"YWI=","eof":true
            }),
        ),
        (
            "pane.file.bytes",
            json!({"pane_id":"w1:p1","file_id":"f_test","version":"v_test","offset":1,"length":2}),
            json!({
                "type":"pane_file_bytes","offset":1,"size":2,"bytes_b64":"Yg=="
            }),
        ),
        (
            "pane.file.info",
            json!({"pane_id":"w1:p1","file_id":"f_test","version":"v_test"}),
            json!({
                "type":"pane_file_info","format":"test","title":"Test file","parts":[
                    {"type":"rows","title":"Facts","rows":[
                        {"label":"Links","value":"14 libraries","to":"links"},
                        {"label":"Build ID","value":"9F2C","mono":true}
                    ]},
                    {"type":"tree","value":{"a":[1,null,"b"]},"cut":true},
                    {"type":"table","columns":["name","rows"],
                        "rows":[["users",12],[null,0.5]],"total":40},
                    {"type":"picture","media_type":"image/png","b64":"YWI=","px":[8,4],"alt":"Aa"}
                ],
                "pages":{"links":{"title":"Links","parts":[
                    {"type":"list","items":["one"],"total":14}
                ]}}
            }),
        ),
        (
            "pane.file.entries",
            json!({"pane_id":"w1:p1","file_id":"f_test","version":"v_test","dir":"fe_test"}),
            json!({
                "type":"pane_file_entries","container":"zip","total":3,"entries":[
                    {"id":"fe_lib","name":"lib","dir":true,"count":38},
                    {"id":"fe_app","name":"app","path":"lib","size":9,"packed":4,"modified_ms":5},
                    {"name":".env","size":412,"secret":true}
                ],
                "more":false,"cut":true
            }),
        ),
        (
            "pane.file.ticket",
            json!({"pane_id":"w1:p1","file_id":"f_test","version":"v_test"}),
            json!({
                "type":"pane_file_ticket","ticket":"t_test","path":"/file/t_test","expires_ms":20
            }),
        ),
        (
            "pane.file.ticket.drop",
            json!({"ticket":"t_test"}),
            json!({"type":"ok"}),
        ),
        (
            "pane.file.search",
            json!({"pane_id":"w1:p1","query":"read view"}),
            json!({
                "type":"pane_file_search","checkout":null,"files":[],"total":0,
                "partial":true,"age_ms":0,"took_ms":0,"retry_ms":500
            }),
        ),
        (
            "pane.tree",
            json!({"pane_id":"w1:p1","folder_id":"d_test"}),
            json!({"type":"pane_tree","partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}),
        ),
        (
            "pane.file.related",
            json!({"pane_id":"w1:p1","file_id":"g_test"}),
            json!({
                "type":"pane_file_related","checkout":null,
                "partial":true,"age_ms":0,"took_ms":0,"retry_ms":500
            }),
        ),
        (
            "pane.file.history",
            json!({"pane_id":"w1:p1","file_id":"g_test"}),
            json!({
                "type":"pane_file_history","partial":true,"age_ms":0,"took_ms":0,
                "retry_ms":500
            }),
        ),
        (
            "pane.name.find",
            json!({"pane_id":"w1:p1","name":"render","file_id":"g_test"}),
            json!({
                "type":"pane_name_find","checkout":null,
                "matches":[{"id":"g_test","path":"src/view.rs","printed":"src/view.rs",
                    "line":12,"text":"pub fn render(","definition":true}],
                "total":10000,"total_capped":true,"partial":false,"age_ms":0,"took_ms":7
            }),
        ),
    ];
    let names = cases.each_ref().map(|(name, ..)| *name);
    let is_named_file_method = |name: &&str| {
        matches!(*name, "pane.files" | "pane.tree")
            || name.starts_with("pane.file.")
            || name.starts_with("pane.name.")
    };
    let operations: Vec<_> = Method::OPERATIONS
        .iter()
        .map(|op| op.name)
        .filter(is_named_file_method)
        .collect();
    assert_eq!(operations, names);

    let docs = include_str!("../../../docs/next/website/src/content/docs/socket-api.mdx");
    let pane_methods = docs
        .lines()
        .find(|line| line.starts_with("| Pane | "))
        .unwrap();
    let documented: Vec<_> = pane_methods
        .split('`')
        .filter(is_named_file_method)
        .collect();
    assert_eq!(documented, names);

    let schema = protocol_schema_document();
    let schemas = schema["schemas"]["request"]["oneOf"].as_array().unwrap();
    let declared: Vec<_> = schemas
        .iter()
        .filter_map(|entry| entry["properties"]["method"]["const"].as_str())
        .filter(is_named_file_method)
        .collect();
    assert_eq!(declared, names);

    let schema_replies = schema["schemas"]["success_response"]["$defs"]["ResponseResult"]["oneOf"]
        .as_array()
        .unwrap();
    let reply_kinds = cases[..7]
        .iter()
        .map(|(_, _, result)| result["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    let ordered_replies = schema_replies
        .iter()
        .filter_map(|entry| entry["properties"]["type"]["const"].as_str())
        .filter(|kind| reply_kinds.contains(kind))
        .collect::<Vec<_>>();
    assert_eq!(ordered_replies, reply_kinds);

    let file_reply = schema_replies
        .iter()
        .find(|entry| entry["properties"]["type"]["const"] == "pane_file")
        .unwrap();
    let fields = file_reply["properties"].as_object().unwrap();
    assert_eq!(fields.len(), 12);
    for field in [
        "type",
        "file",
        "prompt_picture",
        "text",
        "image",
        "original",
        "archive",
        "listing",
        "single",
        "head_b64",
        "checkout",
        "issue_base",
    ] {
        assert!(fields.contains_key(field), "missing {field}");
    }
    assert_eq!(fields["issue_base"]["type"], "string");
    let named_file_docs = docs.split_once("**Named files.**").unwrap().1;
    for field in [
        "original",
        "archive",
        "head_b64",
        "from_byte",
        "before_byte",
    ] {
        assert!(
            named_file_docs.contains(&format!("`{field}`")),
            "undocumented {field}"
        );
    }
    assert!(named_file_docs.contains("`type: \"pane_file_stat\"`"));
    for (method, params, result) in cases {
        let wire = json!({"id":"named-file","method":method,"params":params});
        let parsed: Request = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            crate::api::server::api_method_name_for_test(&parsed.method),
            method
        );
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire);

        let kind = result["type"].as_str().unwrap();
        assert_eq!(
            schema_replies
                .iter()
                .filter(|entry| entry["properties"]["type"]["const"] == kind)
                .count(),
            1,
            "{kind}"
        );
        let wire = json!({"id":"named-file","result":result});
        let parsed = crate::api::client::parse_response_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
    }
}

#[test]
fn change_review_methods_and_replies_round_trip_in_advertised_order() {
    use serde_json::json;

    let checkout = json!({
        "id":"c_test","name":"work","branch":"feature","default_branch":"main","on_default":false
    });
    let cases = [
        (
            "pane.changes",
            json!({"pane_id":"w1:p1","count_only":true,"checkout_id":"c_test"}),
            json!({
                "type":"pane_changes","checkout":checkout,"total":2,"hidden":0,
                "partial":false,"age_ms":0,"took_ms":3
            }),
        ),
        (
            "pane.change.open",
            json!({"pane_id":"w1:p1","id":"g_test"}),
            json!({"type":"pane_change","id":"g_test","pending":true,"retry_ms":500}),
        ),
        (
            "pane.change.hunks",
            json!({"pane_id":"w1:p1","id":"g_test"}),
            json!({"type":"pane_change_hunks","id":"g_test","pending":true,"retry_ms":500}),
        ),
        (
            "pane.checkouts",
            json!({"pane_id":"w1:p1"}),
            json!({
                "type":"pane_checkouts","checkouts":[
                    {"id":"c_test","repo":"repo","name":"work","branch":"feature",
                     "default_branch":"main","on_default":false,"own":true,"ahead":1,
                     "total":2,"hidden":0},
                    {"id":"c_main","repo":"repo","name":"repo","branch":null,
                     "default_branch":null,"on_default":false,"main":true}
                ],
                "more":0,"partial":true,"age_ms":0,"took_ms":4,"retry_ms":500
            }),
        ),
        (
            "pane.work",
            json!({"pane_id":"w1:p1","count_only":true}),
            json!({"type":"pane_work","partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}),
        ),
        (
            "pane.work.search",
            json!({"pane_id":"w1:p1","query":"needle"}),
            json!({"type":"pane_work_search","partial":true,"age_ms":0,"took_ms":0,"retry_ms":500}),
        ),
        (
            "pane.commits",
            json!({"pane_id":"w1:p1","checkout_id":"c_test"}),
            json!({
                "type":"pane_commits","checkout":checkout,"landed":[
                    {"id":"k_1","short":"abc1234","subject":"first","at":1700000000}
                ],
                "more":false,"partial":false,"age_ms":0,"took_ms":5
            }),
        ),
        (
            "pane.commits.named",
            json!({"pane_id":"w1:p1"}),
            json!({"type":"pane_named_commits","groups":[],"pending":1,"retry_ms":500,"age_ms":0}),
        ),
        (
            "pane.commit.card",
            json!({"pane_id":"w1:p1","id":"k_1"}),
            json!({
                "type":"pane_commit","id":"k_1","short":"abc1234","subject":"first",
                "message":"first\n\nbody\n","truncated":true,"at":1700000000,"landed":true,
                "issue_base":"https://github.com/o/n/issues/"
            }),
        ),
        (
            "pane.commit.files",
            json!({"pane_id":"w1:p1","id":"k_1"}),
            json!({"type":"pane_commit_files","files":[],"total":0,"hidden":0,"more":false}),
        ),
        (
            "pane.commit.change",
            json!({"pane_id":"w1:p1","id":"k_1","file_id":"g_test"}),
            json!({
                "type":"pane_commit_change","id":"k_1","path":"tale.txt","kind":"renamed",
                "from":"story.txt","patch":"diff --git a/story.txt b/tale.txt\n","bytes":34,
                "truncated":false
            }),
        ),
        (
            "pane.line.change",
            json!({"pane_id":"w1:p1","file_id":"g_test","line":3,"version":"v_test"}),
            json!({
                "type":"pane_line_change","line":3,
                "commit":{"id":"k_1","short":"abc1234","subject":"first","at":1700000000,
                    "landed":true},
                "line_then":1
            }),
        ),
    ];
    let names = cases.each_ref().map(|(name, ..)| *name);
    let is_change_review_method = |name: &&str| {
        matches!(
            *name,
            "pane.changes"
                | "pane.checkouts"
                | "pane.work"
                | "pane.work.search"
                | "pane.commits"
                | "pane.commits.named"
        ) || name.starts_with("pane.change.")
            || name.starts_with("pane.commit.")
            || name.starts_with("pane.line.")
    };
    let operations: Vec<_> = Method::OPERATIONS
        .iter()
        .map(|op| op.name)
        .filter(is_change_review_method)
        .collect();
    assert_eq!(operations, names);

    let docs = include_str!("../../../docs/next/website/src/content/docs/socket-api.mdx");
    let pane_methods = docs
        .lines()
        .find(|line| line.starts_with("| Pane | "))
        .unwrap();
    let documented: Vec<_> = pane_methods
        .split('`')
        .filter(is_change_review_method)
        .collect();
    assert_eq!(documented, names);

    let schema = protocol_schema_document();
    let schemas = schema["schemas"]["request"]["oneOf"].as_array().unwrap();
    let declared: Vec<_> = schemas
        .iter()
        .filter_map(|entry| entry["properties"]["method"]["const"].as_str())
        .filter(is_change_review_method)
        .collect();
    assert_eq!(declared, names);

    let schema_replies = schema["schemas"]["success_response"]["$defs"]["ResponseResult"]["oneOf"]
        .as_array()
        .unwrap();
    for (method, params, result) in cases {
        let wire = json!({"id":"change-review","method":method,"params":params});
        let parsed: Request = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            crate::api::server::api_method_name_for_test(&parsed.method),
            method
        );
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire);

        let kind = result["type"].as_str().unwrap();
        assert_eq!(
            schema_replies
                .iter()
                .filter(|entry| entry["properties"]["type"]["const"] == kind)
                .count(),
            1,
            "{kind}"
        );
        let wire = json!({"id":"change-review","result":result});
        let parsed = crate::api::client::parse_response_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire, "{kind}");
    }
}

#[test]
fn pane_file_typed_client_accepts_an_unfamiliar_archive_format() {
    let reply = serde_json::json!({
        "id": "preview",
        "result": {
            "type": "pane_file",
            "file": {
                "name": "data.arc", "path": "~/data.arc", "size": 17, "modified_ms": 10,
                "version": "v_test", "kind": "archive", "media_type": "application/octet-stream",
                "exportable": true
            },
            "archive": {
                "format": "future_format", "entries": [{"name": "file", "size": 3, "dir": false}],
                "more": true
            }
        }
    });
    let parsed = crate::api::client::parse_response_value(reply.clone()).unwrap();
    let ResponseResult::PaneFile {
        file,
        archive: Some(archive),
        ..
    } = parsed.result
    else {
        panic!("expected file metadata and archive index");
    };
    assert_eq!(file.kind, PaneFileKind::Archive);
    assert_eq!(file.name, "data.arc");
    assert_eq!(
        serde_json::to_value(&archive.entries).unwrap(),
        reply["result"]["archive"]["entries"]
    );
    assert!(archive.more);
    assert!(serde_json::to_value(archive.format).is_err());

    let mut listed = reply.clone();
    listed["result"].as_object_mut().unwrap().remove("archive");
    listed["result"]["listing"] = "future_listing".into();
    let parsed = crate::api::client::parse_response_value(listed.clone()).unwrap();
    let ResponseResult::PaneFile { file, listing, .. } = parsed.result else {
        panic!("expected file metadata");
    };
    assert_eq!(file.name, "data.arc");
    assert_eq!(listing, Some(PaneFileListing::Unknown));
    assert!(serde_json::to_value(listing).is_err());
    listed["result"]["listing"] = "names".into();
    let parsed = crate::api::client::parse_response_value(listed.clone()).unwrap();
    let ResponseResult::PaneFile { listing, .. } = parsed.result else {
        panic!("expected file metadata");
    };
    assert_eq!(listing, Some(PaneFileListing::Names));
    assert_eq!(serde_json::to_value(listing).unwrap(), "names");
    listed["result"]["listing"] = 42.into();
    assert!(crate::api::client::parse_response_value(listed).is_err());

    let mut bad = reply;
    bad["result"]["archive"]["format"] = 42.into();
    assert!(crate::api::client::parse_response_value(bad).is_err());

    let schema = protocol_schema_document();
    let format = &schema["schemas"]["success_response"]["$defs"]["PaneFileArchiveFormat"];
    assert_eq!(format["type"], "string");
    assert!(format.get("enum").is_none());
    assert_eq!(
        format["examples"],
        serde_json::json!(["zip", "tar", "tar.gz"])
    );
    let listing = &schema["schemas"]["success_response"]["$defs"]["PaneFileListing"];
    assert_eq!(listing["type"], "string");
    assert!(listing.get("enum").is_none() && listing.get("oneOf").is_none());
}

#[test]
fn request_round_trips_for_server_stop() {
    let request = Request {
        id: "req_stop".into(),
        method: Method::ServerStop(EmptyParams::default()),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "server.stop");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn pane_send_mouse_request_parses_actions_and_optional_lines() {
    let request: Request = serde_json::from_value(serde_json::json!({
        "id": "req_mouse",
        "method": "pane.send_mouse",
        "params": {
            "pane_id": "pane_1",
            "action": "scroll_down",
            "row": 0,
            "col": 0,
            "lines": 4
        }
    }))
    .unwrap();

    assert_eq!(
        request.method,
        Method::PaneSendMouse(PaneSendMouseParams {
            pane_id: "pane_1".into(),
            action: PaneMouseAction::ScrollDown,
            row: 0,
            col: 0,
            lines: Some(4),
        })
    );
}

#[test]
fn pane_info_defaults_missing_mouse_tracking_and_alternate_screen_to_false_and_serializes_boole() {
    let pane: PaneInfo = serde_json::from_value(serde_json::json!({
        "pane_id": "pane_1",
        "terminal_id": "terminal_1",
        "workspace_id": "workspace_1",
        "tab_id": "tab_1",
        "focused": true,
        "agent_status": "unknown",
        "revision": 0
    }))
    .unwrap();

    assert!(!pane.mouse_tracking);
    assert!(!pane.alternate_screen);
    let encoded = serde_json::to_value(pane).unwrap();
    assert_eq!(encoded["mouse_tracking"], false);
    assert_eq!(encoded["alternate_screen"], false);
}

#[test]
fn request_round_trips_for_server_reload_config() {
    let request = Request {
        id: "req_reload".into(),
        method: Method::ServerReloadConfig(EmptyParams::default()),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "server.reload_config");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn request_round_trips_for_server_reload_agent_manifests() {
    let request = Request {
        id: "req_reload_agent_manifests".into(),
        method: Method::ServerReloadAgentManifests(EmptyParams::default()),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "server.reload_agent_manifests");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn request_round_trips_for_server_agent_manifests() {
    let request = Request {
        id: "req_agent_manifests".into(),
        method: Method::ServerAgentManifests(EmptyParams::default()),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "server.agent_manifests");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn request_round_trips_for_attachment_create() {
    let request = Request {
        id: "req_attach".into(),
        method: Method::AttachmentCreate(AttachmentCreateParams {
            for_pane: None,
            bytes_b64: "aGVyZHI=".into(),
            name: None,
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "attachment.create");
    assert_eq!(json["params"]["bytes_b64"], "aGVyZHI=");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn attachment_created_response_round_trips() {
    let response = SuccessResponse {
        id: "req_attach".into(),
        result: ResponseResult::AttachmentCreated {
            path: "/tmp/herdr-attachments-501/attachment-17-0.png".into(),
            expires_at: 1_800_000_000,
        },
    };

    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"type\":\"attachment_created\""));
    assert!(json.contains("\"expires_at\":1800000000"));
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn request_round_trips_for_attachment_create_with_a_name() {
    let request = Request {
        id: "req_attach_named".into(),
        method: Method::AttachmentCreate(AttachmentCreateParams {
            for_pane: None,
            bytes_b64: "aGVyZHI=".into(),
            name: Some("crash log.txt".into()),
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "attachment.create");
    assert_eq!(json["params"]["name"], "crash log.txt");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn an_attachment_create_without_a_name_carries_no_name_field() {
    // The photo contract's request stays byte-identical to what clients
    // that predate files already send.
    let request = Request {
        id: "req_attach".into(),
        method: Method::AttachmentCreate(AttachmentCreateParams {
            for_pane: None,
            bytes_b64: "aGVyZHI=".into(),
            name: None,
        }),
    };

    let json = serde_json::to_string(&request).unwrap();
    assert_eq!(
        json,
        r#"{"id":"req_attach","method":"attachment.create","params":{"bytes_b64":"aGVyZHI="}}"#
    );
}

#[test]
fn request_round_trips_for_the_chunked_upload_verbs() {
    let begin = Request {
        id: "req_attach_begin".into(),
        method: Method::AttachmentBegin(AttachmentBeginParams {
            for_pane: None,
            name: "session.log".into(),
            size: 52_428_800,
        }),
    };
    let json = serde_json::to_value(&begin).unwrap();
    assert_eq!(json["method"], "attachment.begin");
    assert_eq!(json["params"]["name"], "session.log");
    assert_eq!(json["params"]["size"], 52_428_800);
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), begin);

    let append = Request {
        id: "req_attach_append".into(),
        method: Method::AttachmentAppend(AttachmentAppendParams {
            upload_id: "upload-17-0".into(),
            offset: 783_360,
            bytes_b64: "aGVyZHI=".into(),
        }),
    };
    let json = serde_json::to_value(&append).unwrap();
    assert_eq!(json["method"], "attachment.append");
    assert_eq!(json["params"]["upload_id"], "upload-17-0");
    assert_eq!(json["params"]["offset"], 783_360);
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), append);

    let commit = Request {
        id: "req_attach_commit".into(),
        method: Method::AttachmentCommit(AttachmentCommitParams {
            upload_id: "upload-17-0".into(),
            size: 52_428_800,
        }),
    };
    let json = serde_json::to_value(&commit).unwrap();
    assert_eq!(json["method"], "attachment.commit");
    assert_eq!(json["params"]["upload_id"], "upload-17-0");
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), commit);
}

#[test]
fn chunked_upload_responses_round_trip() {
    let started = SuccessResponse {
        id: "req_attach_begin".into(),
        result: ResponseResult::AttachmentUploadStarted {
            upload_id: "upload-17-0".into(),
        },
    };
    let json = serde_json::to_string(&started).unwrap();
    assert!(json.contains(r#""type":"attachment_upload_started""#));
    assert!(json.contains(r#""upload_id":"upload-17-0""#));
    assert_eq!(
        serde_json::from_str::<SuccessResponse>(&json).unwrap(),
        started
    );

    let appended = SuccessResponse {
        id: "req_attach_append".into(),
        result: ResponseResult::AttachmentAppended { received: 783_360 },
    };
    let json = serde_json::to_string(&appended).unwrap();
    assert!(json.contains(r#""type":"attachment_appended""#));
    assert!(json.contains(r#""received":783360"#));
    assert_eq!(
        serde_json::from_str::<SuccessResponse>(&json).unwrap(),
        appended
    );
}

#[test]
fn the_file_attachments_capability_is_additive_for_older_peers() {
    // A pong from a server that takes photos only carries no
    // `file_attachments`, and must still parse.
    let old_pong = r#"{"id":"req_old","result":{"type":"pong","version":"0.1.0","protocol":6,"capabilities":{"live_handoff":true}}}"#;
    let restored: SuccessResponse = serde_json::from_str(old_pong).unwrap();
    match restored.result {
        ResponseResult::Pong { capabilities, .. } => {
            let capabilities = capabilities.expect("capabilities must parse");
            assert_eq!(capabilities.file_attachments, None);
        }
        other => panic!("expected pong, got {other:?}"),
    }

    // And this build declares both numbers, with the chunk size derived
    // from the message cap rather than retyped.
    let declared = crate::api::server_capabilities()
        .file_attachments
        .expect("this build stores file attachments");
    assert_eq!(declared.max_bytes, 67_108_864);
    assert_eq!(declared.chunk_bytes, 783_360);
}

#[test]
fn request_round_trips_for_server_lookup_place() {
    let request = Request {
        id: "req_place".into(),
        method: Method::ServerLookupPlace(ServerLookupPlaceParams {
            query: "rocket".into(),
            limit: Some(4),
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "server.lookup_place");
    assert_eq!(json["params"]["query"], "rocket");
    assert_eq!(json["params"]["limit"], 4);
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn a_lookup_without_a_limit_carries_no_limit_field() {
    let request = Request {
        id: "req_place".into(),
        method: Method::ServerLookupPlace(ServerLookupPlaceParams {
            query: "rocket".into(),
            limit: None,
        }),
    };

    let json = serde_json::to_string(&request).unwrap();
    assert_eq!(
        json,
        r#"{"id":"req_place","method":"server.lookup_place","params":{"query":"rocket"}}"#
    );
}

#[test]
fn search_sessions_request_round_trips_optional_filters_and_reserved_embedding() {
    for params in [
        serde_json::json!({}),
        serde_json::json!({
            "terms": ["keyboard", "sim"],
            "since_ms": 1791000000000_u64,
            "until_ms": 1791600000000_u64,
            "place": "project",
            "agent": "claude",
            "include_headless": false,
            "limit": 50,
            "embedding": [0.1, 0.2]
        }),
    ] {
        let wire = serde_json::json!({
            "id": "req_search", "method": "server.search_sessions", "params": params
        });
        let request: Request = serde_json::from_value(wire.clone()).expect("search request");
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        assert_eq!(
            crate::api::server::api_method_name_for_test(&request.method),
            "server.search_sessions"
        );
    }
}

#[test]
fn pane_history_wire_round_trips() {
    for params in [
        serde_json::json!({}),
        serde_json::json!({
            "pane_id": "p1", "label": "build", "agent_session": "session-a", "limit": 10
        }),
    ] {
        let wire = serde_json::json!({"id": "history", "method": "pane.history", "params": params});
        let request: Request = serde_json::from_value(wire.clone()).expect("history request");
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        let operation = request.method.operation();
        assert_eq!(operation.name, "pane.history");
        assert!(!operation.changes_ui);
        assert!(!operation.client_shell);
    }
    let wire = serde_json::json!({
        "id": "history",
        "result": {"type": "pane_history", "events": [
            {"type": "pane_closed", "pane": "p1", "session": {"agent": "claude", "id": "session-a"}, "at": 42},
            {"type": "label_worn", "pane": "p2", "label": null,
             "key": {"agent": "claude", "kind": "id", "value": "session-b"}, "source": "person", "at": 43}
        ]}
    });
    let response: SuccessResponse = serde_json::from_value(wire.clone()).expect("history response");
    assert_eq!(serde_json::to_value(response).unwrap(), wire);
}

#[test]
fn search_sessions_response_round_trips_nulls_and_optional_fields() {
    let wire = serde_json::json!({
        "id": "req_search",
        "result": {
            "type": "server_search_sessions", "scanned": 3, "partial": false,
            "sessions": [{
                "key": {"agent": "claude", "kind": "id", "value": "session-a"},
                "agent": "claude", "cwd": "/workspace/project", "place_state": "present",
                "branch": "feature/search", "title": "Keyboard focus",
                "first_prompt": "Fix the keyboard", "recent_prompts": ["Check focus"],
                "started_at_ms": 1791000000000_u64, "last_active_at_ms": 1791003600000_u64,
                "labels": [], "state": "ended",
                "resume": {"command": "claude --resume session-a", "cwd": "/workspace/project"},
                "headless": false, "subagent_count": 0,
                "why": {"field": "title", "line": "Keyboard focus", "terms": ["keyboard"]},
                "score": 1.0
            }, {
                "key": {"agent": "claude", "kind": "day", "value": "/workspace/project|2026-10-03"},
                "agent": "claude", "cwd": null, "place_state": "gone",
                "first_prompt": "Older prompt", "recent_prompts": ["Older prompt"],
                "started_at_ms": 1791000000000_u64, "last_active_at_ms": 1791000000000_u64,
                "labels": [], "state": "record_gone", "resume": null,
                "resume_blocked": "record_gone", "headless": false,
                "subagent_count": 0, "why": null, "score": 0.0
            }]
        }
    });
    let response: SuccessResponse = serde_json::from_value(wire.clone()).expect("search result");
    assert_eq!(serde_json::to_value(response).unwrap(), wire);
}

#[test]
fn search_sessions_optional_metadata_keeps_its_wire_shape() {
    let row = serde_json::json!({
        "key": {"agent": "pi", "kind": "path", "value": "/workspace/session.jsonl"},
        "agent": "pi", "cwd": "/workspace/removed", "place_state": "gone",
        "nearest_existing": "/workspace", "first_prompt": "Check layout", "recent_prompts": [],
        "started_at_ms": 1791000000000_u64, "last_active_at_ms": 1791003600000_u64,
        "labels": [
            {"label": "Layout", "source": "editor", "pane_id": "w1:p1", "from_ms": 1791000000000_u64, "to_ms": 1791003600000_u64},
            {"label": "Layout check", "source": "person", "pane_id": "w1:p1", "from_ms": 1791003600000_u64}
        ],
        "state": "outside", "outside": {"pid": 20914, "detail": "pi pid 20914"},
        "resume": null, "resume_blocked": "outside", "headless": true,
        "parent": {"agent": "claude", "kind": "id", "value": "parent-session"},
        "subagent_count": 2, "why": null, "score": 0.0
    });
    let decoded: SessionHit = serde_json::from_value(row.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), row);
}

#[test]
fn search_sessions_nullable_keys_are_required_in_schema_and_round_trips() {
    let row = serde_json::json!({
        "key": {"agent": "codex", "kind": "id", "value": "history-a"},
        "agent": "codex", "cwd": null, "place_state": "gone",
        "first_prompt": "An old prompt", "recent_prompts": [],
        "started_at_ms": 1791000000000_u64, "last_active_at_ms": 1791000000000_u64,
        "labels": [], "state": "record_gone", "resume": null, "resume_blocked": "record_gone",
        "headless": false, "subagent_count": 0, "why": null, "score": 0.0
    });
    let response: SessionHit = serde_json::from_value(row.clone()).unwrap();
    assert_eq!(serde_json::to_value(response).unwrap(), row);
    let schema = protocol_schema_document();
    let hit = &schema["schemas"]["success_response"]["$defs"]["SessionHit"];
    for key in ["cwd", "resume", "why"] {
        assert!(
            hit["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(key)),
            "schema made {key} optional"
        );
        let property = &hit["properties"][key];
        let nullable = property["type"]
            .as_array()
            .is_some_and(|types| types.contains(&serde_json::json!("null")))
            || property["anyOf"]
                .as_array()
                .is_some_and(|types| types.iter().any(|entry| entry["type"] == "null"));
        assert!(nullable, "schema forbids null for {key}");
        let mut omitted = row.clone();
        omitted.as_object_mut().unwrap().remove(key);
        assert!(
            serde_json::from_value::<SessionHit>(omitted).is_err(),
            "round-trip accepted omitted {key}"
        );
    }
}

#[test]
fn search_sessions_identity_request_is_not_a_wire_method() {
    for method in ["internal.active_sessions", "InternalActiveSessions"] {
        let request = serde_json::json!({"id": "request", "method": method, "params": {}});
        assert!(serde_json::from_value::<Request>(request).is_err());
        assert!(!protocol_schema_document().to_string().contains(method));
    }
    assert!(serde_json::to_value(Request {
        id: "internal".into(),
        method: Method::InternalActiveSessions {
            deadline: std::time::Instant::now()
        }
    })
    .is_err());
}

#[test]
fn the_lookup_result_names_every_place_and_the_memory_it_came_from() {
    let response = SuccessResponse {
        id: "req_place".into(),
        result: ResponseResult::ServerLookupPlace {
            places: vec![
                PlaceInfo {
                    path: "/workspace/example".into(),
                    source: PlaceSource::Workspace,
                },
                PlaceInfo {
                    path: "/workspace/example-app".into(),
                    source: PlaceSource::Z,
                },
            ],
        },
    };

    let json = serde_json::to_value(&response).unwrap();
    assert_eq!(json["result"]["type"], "server_lookup_place");
    assert_eq!(json["result"]["places"][0]["path"], "/workspace/example");
    assert_eq!(json["result"]["places"][0]["source"], "workspace");
    assert_eq!(json["result"]["places"][1]["source"], "z");
    let restored: SuccessResponse = serde_json::from_value(json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn every_place_source_keeps_its_wire_name() {
    for (source, name) in [
        (PlaceSource::Workspace, "workspace"),
        (PlaceSource::Z, "z"),
        (PlaceSource::Claude, "claude"),
        (PlaceSource::Tmux, "tmux"),
        (PlaceSource::Session, "session"),
    ] {
        assert_eq!(serde_json::to_value(source).unwrap(), name);
        assert_eq!(
            serde_json::from_value::<PlaceSource>(serde_json::json!(name)).unwrap(),
            source
        );
    }
}

#[test]
fn request_round_trips_for_agent_explain() {
    let request = Request {
        id: "req_agent_explain".into(),
        method: Method::AgentExplain(AgentTarget {
            target: "agent-1".into(),
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "agent.explain");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn integration_list_request_and_response_round_trip() {
    let request = Request {
        id: "req_integrations".into(),
        method: Method::IntegrationList(EmptyParams::default()),
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "integration.list");
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);

    let response = SuccessResponse {
        id: "req_integrations".into(),
        result: ResponseResult::IntegrationList {
            integrations: vec![IntegrationInfo {
                target: IntegrationTarget::Codex,
                label: "codex".into(),
                command: "codex".into(),
                available: true,
                state: IntegrationState::Outdated,
            }],
        },
    };
    let json = serde_json::to_value(&response).unwrap();
    assert_eq!(json["result"]["type"], "integration_list");
    assert_eq!(json["result"]["integrations"][0]["state"], "outdated");
    assert_eq!(
        serde_json::from_value::<SuccessResponse>(json).unwrap(),
        response
    );
}

#[test]
fn command_invoke_request_round_trips_without_command_text() {
    let request = Request {
        id: "req_command".into(),
        method: Method::CommandInvoke(CommandInvokeParams {
            command_id: "cmd_0123456789abcdef0123456789abcdef".into(),
            workspace_id: Some("w1".into()),
            tab_id: Some("w1:t1".into()),
            pane_id: Some("w1:p1".into()),
            selection: None,
        }),
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "command.invoke");
    assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);
}

#[test]
fn notification_show_request_parses() {
    let json = r#"{"id":"req_1","method":"notification.show","params":{"title":"build failed","body":"api workspace","position":"top-left","sound":"request"}}"#;
    let request: Request = serde_json::from_str(json).unwrap();
    let Method::NotificationShow(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert_eq!(params.title, "build failed");
    assert_eq!(params.body.as_deref(), Some("api workspace"));
    assert_eq!(
        params.position,
        Some(crate::config::ToastHerdrPosition::TopLeft)
    );
    assert_eq!(params.sound, NotificationShowSound::Request);
}

#[test]
fn notification_show_sound_defaults_to_none() {
    let json = r#"{"id":"req_1","method":"notification.show","params":{"title":"build failed"}}"#;
    let request: Request = serde_json::from_str(json).unwrap();
    let Method::NotificationShow(params) = request.method else {
        panic!("wrong method parsed");
    };

    assert_eq!(params.sound, NotificationShowSound::None);
}

#[test]
fn client_window_title_requests_round_trip() {
    let set = Request {
        id: "req_title_set".into(),
        method: Method::ClientWindowTitleSet(ClientWindowTitleSetParams {
            title: "herdr api".into(),
        }),
    };
    let json = serde_json::to_value(&set).unwrap();
    assert_eq!(json["method"], "client.window_title.set");
    assert_eq!(json["params"]["title"], "herdr api");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, set);

    let clear = Request {
        id: "req_title_clear".into(),
        method: Method::ClientWindowTitleClear(EmptyParams::default()),
    };
    let json = serde_json::to_value(&clear).unwrap();
    assert_eq!(json["method"], "client.window_title.clear");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, clear);
}

#[test]
fn agent_view_requests_round_trip() {
    let set_json = serde_json::json!({
        "id": "view-set",
        "method": "agent.view.set",
        "params": {
            "source": "example.views",
            "label": "current + attention",
            "filter": {
                "op": "any",
                "filters": [
                    {
                        "op": "eq",
                        "field": "workspace_id",
                        "value": {"context": "current_workspace_id"}
                    },
                    {
                        "op": "in",
                        "field": "status",
                        "values": ["blocked", "done"]
                    }
                ]
            },
            "sort": [
                {"field": "attention", "order": "desc"},
                {"field": "state_change_seq", "order": "desc"}
            ]
        }
    });
    let request: Request = serde_json::from_value(set_json.clone()).unwrap();
    assert!(matches!(request.method, Method::AgentViewSet(_)));
    assert_eq!(serde_json::to_value(request).unwrap(), set_json);

    let clear_json = serde_json::json!({
        "id": "view-clear",
        "method": "agent.view.clear",
        "params": {"source": "example.views"}
    });
    let request: Request = serde_json::from_value(clear_json.clone()).unwrap();
    assert!(matches!(request.method, Method::AgentViewClear(_)));
    assert_eq!(serde_json::to_value(request).unwrap(), clear_json);
}

#[test]
fn a_rename_says_nothing_about_a_source_unless_it_has_one() {
    let plain: Request = serde_json::from_value(serde_json::json!({
        "id": "req_rename",
        "method": "pane.rename",
        "params": { "pane_id": "wG4:p1", "label": "beacon relay" },
    }))
    .unwrap();
    assert_eq!(
        plain.method,
        Method::PaneRename(PaneRenameParams {
            pane_id: "wG4:p1".into(),
            label: Some("beacon relay".into()),
            source: None,
            kept_through: None,
        })
    );
    let json = serde_json::to_value(&plain).unwrap();
    assert!(
        json["params"].get("source").is_none(),
        "a rename with nobody behind it serializes no key: {json}"
    );

    let from_a_namer = Request {
        id: "req_rename".into(),
        method: Method::PaneRename(PaneRenameParams {
            pane_id: "wG4:p1".into(),
            label: Some("beacon relay".into()),
            source: Some(LabelSource::Editor),
            kept_through: None,
        }),
    };
    let json = serde_json::to_value(&from_a_namer).unwrap();
    assert_eq!(json["params"]["source"], "editor");
    assert_eq!(
        serde_json::from_value::<Request>(json).unwrap(),
        from_a_namer
    );
}

#[test]
fn completion_seq_is_nullable_and_legacy_payloads_remain_readable() {
    for completion_seq in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!(42)),
    ] {
        let mut json = serde_json::json!({
            "pane_id": "pane_1",
            "terminal_id": "terminal_1",
            "workspace_id": "workspace_1",
            "tab_id": "tab_1",
            "focused": false,
            "agent_status": "idle",
            "revision": 0,
        });
        if let Some(value) = &completion_seq {
            json["completion_seq"] = value.clone();
        }
        let expected = completion_seq.unwrap_or(serde_json::Value::Null);
        let pane: PaneInfo = serde_json::from_value(json.clone()).unwrap();
        let agent: AgentInfo = serde_json::from_value(json.clone()).unwrap();
        let subscription: PaneAgentStatusChangedEvent =
            serde_json::from_value(json.clone()).unwrap();
        json["type"] = serde_json::json!("pane_agent_status_changed");
        let event: EventEnvelope = serde_json::from_value(serde_json::json!({
            "event": "pane_agent_status_changed", "data": json,
        }))
        .unwrap();
        let pane = serde_json::to_value(pane).unwrap();
        let agent = serde_json::to_value(agent).unwrap();
        let subscription = serde_json::to_value(subscription).unwrap();
        let event = serde_json::to_value(event).unwrap();
        for payload in [&pane, &agent, &subscription, &event["data"]] {
            assert_eq!(payload.get("completion_seq"), Some(&expected));
        }
    }
}

#[test]
fn pane_info_always_states_whose_the_label_is_and_when_it_was_written() {
    let pane: PaneInfo = serde_json::from_value(serde_json::json!({
        "pane_id": "pane_1",
        "terminal_id": "terminal_1",
        "workspace_id": "workspace_1",
        "tab_id": "tab_1",
        "focused": true,
        "agent_status": "unknown",
        "revision": 0
    }))
    .unwrap();

    assert_eq!(
        (pane.label_source, pane.label_at),
        (None, None),
        "a pane read from a server that keeps no provenance has none"
    );
    let json = serde_json::to_value(&pane).unwrap();
    assert!(
        json["label_source"].is_null() && json["label_at"].is_null(),
        "both keys stay present and null, so their absence can only mean a \
         server that keeps no provenance at all: {json}"
    );

    let named = PaneInfo {
        label: Some("beacon relay".into()),
        label_source: Some(LabelSource::Editor),
        label_at: Some(1_700_000_000),
        name_kept_through: None,
        ..pane
    };
    let json = serde_json::to_value(&named).unwrap();
    assert_eq!(json["label_source"], "editor");
    assert_eq!(json["label_at"], 1_700_000_000u64);
    assert_eq!(serde_json::from_value::<PaneInfo>(json).unwrap(), named);
}

#[test]
fn the_status_event_carries_the_labels_provenance_beside_the_label() {
    let event = PaneAgentStatusChangedEvent {
        privacy: Default::default(),
        password_requests: Vec::new(),
        pane_id: "pane_1".into(),
        workspace_id: "workspace_1".into(),
        agent_status: AgentStatus::Working,
        completion_seq: None,
        agent_status_changed_at: None,
        agent: Some("pi".into()),
        title: None,
        display_agent: None,
        state_labels: HashMap::new(),
        label: Some("beacon relay".into()),
        label_source: Some(LabelSource::Editor),
        label_at: Some(1_700_000_000),
        name_kept_through: None,
        pinned: false,
        flag: None,
    };

    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["label_source"], "editor");
    assert_eq!(json["label_at"], 1_700_000_000u64);
    assert_eq!(
        serde_json::from_value::<PaneAgentStatusChangedEvent>(json).unwrap(),
        event
    );

    let nobodys = PaneAgentStatusChangedEvent {
        privacy: Default::default(),
        label_source: None,
        label_at: None,
        name_kept_through: None,
        ..event
    };
    let json = serde_json::to_value(&nobodys).unwrap();
    assert!(
        json["label_source"].is_null() && json["label_at"].is_null(),
        "both keys stay present and null, as the label and the pin do: {json}"
    );
}

#[test]
fn the_status_event_date_is_optional_in_both_event_forms() {
    let legacy = serde_json::json!({
        "pane_id": "pane_1",
        "workspace_id": "workspace_1",
        "agent_status": "blocked",
    });
    let mut legacy_envelope = serde_json::json!({
        "event": "pane_agent_status_changed", "data": legacy.clone(),
    });
    legacy_envelope["data"]["type"] = "pane_agent_status_changed".into();

    // A payload from a server that predates the field reads as undated and
    // writes back without the key.
    let subscription: PaneAgentStatusChangedEvent = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(subscription.agent_status_changed_at, None);
    let envelope: EventEnvelope = serde_json::from_value(legacy_envelope.clone()).unwrap();
    let EventData::PaneAgentStatusChanged {
        agent_status_changed_at,
        ..
    } = &envelope.data
    else {
        panic!("status event");
    };
    assert_eq!(*agent_status_changed_at, None);
    assert!(serde_json::to_value(&subscription)
        .unwrap()
        .get("agent_status_changed_at")
        .is_none());
    assert!(serde_json::to_value(&envelope).unwrap()["data"]
        .get("agent_status_changed_at")
        .is_none());

    // A dated payload keeps its date through both forms.
    let mut dated = legacy;
    dated["agent_status_changed_at"] = 1_700_000_042u64.into();
    let subscription: PaneAgentStatusChangedEvent = serde_json::from_value(dated.clone()).unwrap();
    assert_eq!(subscription.agent_status_changed_at, Some(1_700_000_042));
    assert_eq!(
        serde_json::to_value(&subscription).unwrap()["agent_status_changed_at"],
        1_700_000_042u64
    );
    let mut dated_envelope = legacy_envelope;
    dated_envelope["data"]["agent_status_changed_at"] = 1_700_000_042u64.into();
    let envelope: EventEnvelope = serde_json::from_value(dated_envelope).unwrap();
    assert_eq!(
        serde_json::to_value(&envelope).unwrap()["data"]["agent_status_changed_at"],
        1_700_000_042u64
    );

    // The published schema never requires it, so a validating client that
    // knows the field accepts an undated payload from an older server.
    let schema = protocol_schema_document();
    let event = &schema["schemas"]["subscription_event"]["$defs"]["PaneAgentStatusChangedEvent"];
    assert!(event["properties"]["agent_status_changed_at"].is_object());
    assert!(!event["required"]
        .as_array()
        .unwrap()
        .contains(&"agent_status_changed_at".into()));
}

#[test]
fn prompt_trail_request_names_the_pane_and_can_ask_for_pictures() {
    let json = serde_json::json!({
        "id": "req_trail",
        "method": "pane.prompt_trail",
        "params": { "pane_id": "wG4:p1" },
    });

    let request: Request = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(
        request.method,
        Method::PanePromptTrail(PanePromptTrailParams {
            pane_id: "wG4:p1".into(),
            pictures: false,
        })
    );
    assert_eq!(serde_json::to_value(request).unwrap(), json);

    let mut json = json;
    json["params"]["pictures"] = true.into();
    let request: Request = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(
        request.method,
        Method::PanePromptTrail(PanePromptTrailParams {
            pane_id: "wG4:p1".into(),
            pictures: true,
        })
    );
    assert_eq!(serde_json::to_value(request).unwrap(), json);
}

#[test]
fn a_prompt_trail_result_keeps_every_field_it_has_nothing_to_say_about() {
    let answered = SuccessResponse {
        id: "req_trail".into(),
        result: ResponseResult::PromptTrail {
            pane_id: "wG4:p1".into(),
            terminal_id: "term_beacon".into(),
            trail: Some(PromptTrail {
                agent: PromptTrailAgent::Claude,
                first: Some(TrailPrompt {
                    text: "why does the beacon relay drop frames".into(),
                    at: Some(1772615700),
                }),
                opening: Some(TrailOpening {
                    head: "why does the beacon relay drop frames".into(),
                    tail: None,
                    omitted: 0,
                }),
                pictures: None,
                recent: vec![TrailPrompt {
                    text: "pin it to the encoder".into(),
                    at: None,
                }],
                earlier: vec![],
                summary: None,
                title: None,
                count: 2,
                newest_at: Some(1772617212),
            }),
            reason: None,
        },
    };

    let json = serde_json::to_value(&answered).unwrap();
    assert_eq!(json["result"]["type"], "prompt_trail");
    // A null is a real absence, never a key a reader has to guess at.
    assert!(json["result"]["trail"]["title"].is_null());
    assert!(json["result"]["trail"]["recent"][0]["at"].is_null());
    assert!(json["result"]["reason"].is_null());
    assert_eq!(
        json["result"]["trail"].get("earlier"),
        Some(&serde_json::json!([]))
    );
    assert_eq!(
        json["result"]["trail"].get("summary"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        json["result"]["trail"].get("pictures"),
        Some(&serde_json::Value::Null)
    );
    let mut legacy = json.clone();
    let legacy_trail = legacy["result"]["trail"].as_object_mut().unwrap();
    legacy_trail.remove("earlier");
    legacy_trail.remove("summary");
    legacy_trail.remove("opening");
    legacy_trail.remove("pictures");
    let restored: SuccessResponse = serde_json::from_value(legacy).unwrap();
    let mut expected = json.clone();
    expected["result"]["trail"]["opening"] = serde_json::Value::Null;
    assert_eq!(serde_json::to_value(restored).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<SuccessResponse>(json).unwrap(),
        answered
    );
}

#[test]
fn a_pane_with_no_trail_answers_the_reason_on_the_wire() {
    for (reason, wire) in [
        (PromptTrailReason::NoSession, "no_session"),
        (PromptTrailReason::UnsupportedAgent, "unsupported_agent"),
        (PromptTrailReason::NoRecord, "no_record"),
        (PromptTrailReason::Unreadable, "unreadable"),
    ] {
        let answered = SuccessResponse {
            id: "req_trail".into(),
            result: ResponseResult::PromptTrail {
                pane_id: "wG4:p1".into(),
                terminal_id: "term_beacon".into(),
                trail: None,
                reason: Some(reason),
            },
        };
        let json = serde_json::to_value(&answered).unwrap();
        assert_eq!(json["result"]["reason"], wire);
        assert!(json["result"]["trail"].is_null());
        assert_eq!(
            serde_json::from_value::<SuccessResponse>(json).unwrap(),
            answered
        );
    }
}

#[test]
fn a_reported_record_path_rides_with_the_session_and_is_absent_without_one() {
    let bare: AgentSessionInfo = serde_json::from_value(serde_json::json!({
        "source": "herdr:claude",
        "agent": "claude",
        "kind": "id",
        "value": "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22",
    }))
    .unwrap();
    assert_eq!(bare.record_path, None);
    assert!(
        serde_json::to_value(&bare)
            .unwrap()
            .get("record_path")
            .is_none(),
        "a session with no reported record must serialize no key"
    );

    let reported = AgentSessionInfo {
        record_path: Some("/invented/records/beacon.jsonl".into()),
        ..bare
    };
    let json = serde_json::to_value(&reported).unwrap();
    assert_eq!(json["record_path"], "/invented/records/beacon.jsonl");
    assert_eq!(
        serde_json::from_value::<AgentSessionInfo>(json).unwrap(),
        reported
    );
}

#[test]
fn unknown_method_is_rejected() {
    let json = r#"{"id":"req_1","method":"nope","params":{}}"#;
    let err = serde_json::from_str::<Request>(json)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown variant"));
}

#[test]
fn missing_required_params_are_rejected() {
    let json = r#"{"id":"req_1","method":"pane.send_text","params":{"pane_id":"p_1"}}"#;
    let err = serde_json::from_str::<Request>(json)
        .unwrap_err()
        .to_string();
    assert!(err.contains("text"));
}

#[test]
fn pane_send_input_defaults_to_empty_text_and_keys() {
    let json = r#"
    {
        "id": "req_1",
        "method": "pane.send_input",
        "params": {
            "pane_id": "p_1"
        }
    }
    "#;

    let request: Request = serde_json::from_str(json).unwrap();
    let Method::PaneSendInput(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert_eq!(params.pane_id, "p_1");
    assert!(params.text.is_empty());
    assert!(params.keys.is_empty());
}

#[test]
fn pane_wait_for_output_defaults_strip_ansi_to_true() {
    let json = r#"
    {
        "id": "req_1",
        "method": "pane.wait_for_output",
        "params": {
            "pane_id": "p_1",
            "source": "recent",
            "match": { "type": "substring", "value": "ready" }
        }
    }
    "#;

    let request: Request = serde_json::from_str(json).unwrap();
    let Method::PaneWaitForOutput(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert!(params.strip_ansi);
}

#[test]
fn pane_read_defaults_to_text_format() {
    let json = r#"
    {
        "id": "req_1",
        "method": "pane.read",
        "params": {
            "pane_id": "p_1",
            "source": "visible"
        }
    }
    "#;

    let request: Request = serde_json::from_str(json).unwrap();
    let serialized = serde_json::to_value(&request).unwrap();
    assert!(serialized["params"].get("intent").is_none());
    let Method::PaneRead(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert_eq!(params.format, ReadFormat::Text);
    assert_eq!(params.intent, ReadIntent::Interactive);
}

#[test]
fn pane_current_request_round_trips() {
    let request = Request {
        id: "req_current".into(),
        method: Method::PaneCurrent(PaneCurrentParams {
            caller_pane_id: Some("w1-1".into()),
            ..Default::default()
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "pane.current");
    assert_eq!(json["params"]["caller_pane_id"], "w1-1");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn pane_process_info_request_round_trips() {
    let request = Request {
        id: "req_process_info".into(),
        method: Method::PaneProcessInfo(PaneProcessInfoParams {
            pane_id: Some("w1-1".into()),
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "pane.process_info");
    assert_eq!(json["params"]["pane_id"], "w1-1");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn event_envelope_round_trips() {
    let events = [
        EventEnvelope {
            event: EventKind::PaneOutputChanged,
            data: EventData::PaneOutputChanged {
                privacy: Default::default(),
                pane_id: "p_1".into(),
                workspace_id: "w_1".into(),
                revision: 42,
            },
        },
        EventEnvelope {
            event: EventKind::WorkspaceMoved,
            data: EventData::WorkspaceMoved {
                privacy: Default::default(),
                workspace_id: "w_1".into(),
                insert_index: 2,
                workspaces: vec![],
            },
        },
        EventEnvelope {
            event: EventKind::WorkspaceReordered,
            data: EventData::WorkspaceReordered {
                privacy: Default::default(),
                workspace_ids: vec!["w_1".into(), "w_2".into()],
                before_workspace_id: Some("w_3".into()),
                workspaces: vec![],
            },
        },
        EventEnvelope {
            event: EventKind::TabMoved,
            data: EventData::TabMoved {
                privacy: Default::default(),
                tab_id: "w_1:1".into(),
                workspace_id: "w_1".into(),
                insert_index: 1,
                tabs: vec![],
            },
        },
        EventEnvelope {
            event: EventKind::LayoutUpdated,
            data: EventData::LayoutUpdated {
                layout: PaneLayoutSnapshot {
                    privacy: Default::default(),
                    workspace_id: "w_1".into(),
                    tab_id: "w_1:1".into(),
                    zoomed: false,
                    area: PaneLayoutRect {
                        x: 0,
                        y: 0,
                        width: 100,
                        height: 24,
                    },
                    focused_pane_id: "w_1-1".into(),
                    panes: vec![PaneLayoutPane {
                        privacy: Default::default(),
                        pane_id: "w_1-1".into(),
                        focused: true,
                        rect: PaneLayoutRect {
                            x: 0,
                            y: 0,
                            width: 100,
                            height: 24,
                        },
                    }],
                    splits: vec![],
                },
            },
        },
    ];

    for event in events {
        let json = serde_json::to_string(&event).unwrap();
        let restored: EventEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, event);
    }
}

#[test]
fn subscribe_request_parses_parameterized_subscriptions() {
    let json = r#"
    {
        "id": "sub_1",
        "method": "events.subscribe",
        "params": {
            "subscriptions": [
                {
                    "type": "pane.output_matched",
                    "pane_id": "p_1_1",
                    "source": "recent",
                    "lines": 200,
                    "match": { "type": "substring", "value": "auth: received" }
                },
                {
                    "type": "pane.agent_status_changed",
                    "pane_id": "p_1_1",
                    "agent_status": "done"
                },
                {
                    "type": "pane.scroll_changed",
                    "pane_id": "p_1_1"
                }
            ]
        }
    }
    "#;

    let request: Request = serde_json::from_str(json).unwrap();
    let Method::EventsSubscribe(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert!(!params.live_only);
    assert_eq!(params.subscriptions.len(), 3);
    assert!(matches!(
        &params.subscriptions[0],
        Subscription::PaneOutputMatched {
            pane_id,
            source: ReadSource::Recent,
            lines: Some(200),
            r#match: OutputMatch::Substring { value },
            strip_ansi: true,
        } if pane_id == "p_1_1" && value == "auth: received"
    ));
    assert!(matches!(
        &params.subscriptions[1],
        Subscription::PaneAgentStatusChanged {
            pane_id,
            agent_status: Some(AgentStatus::Done),
        } if pane_id == "p_1_1"
    ));
    assert!(matches!(
        &params.subscriptions[2],
        Subscription::PaneScrollChanged { pane_id } if pane_id == "p_1_1"
    ));
}

#[test]
fn subscribe_request_parses_live_only_replay_opt_out() {
    let json = r#"
    {
        "id": "sub_1",
        "method": "events.subscribe",
        "params": {
            "subscriptions": [
                { "type": "workspace.created" }
            ],
            "live_only": true
        }
    }
    "#;

    let request: Request = serde_json::from_str(json).unwrap();
    let Method::EventsSubscribe(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert!(params.live_only);
    assert_eq!(
        params.subscriptions,
        vec![Subscription::WorkspaceCreated {}]
    );
}

#[test]
fn pane_read_width_is_optional_for_legacy_responses() {
    let mut value = serde_json::json!({
        "pane_id": "w1:p1",
        "workspace_id": "w1",
        "tab_id": "w1:t1",
        "source": "recent",
        "format": "text",
        "text": "prompt",
        "revision": 0,
        "truncated": false
    });
    let legacy: PaneReadResult = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(legacy.cols, None);
    assert!(serde_json::to_value(legacy).unwrap().get("cols").is_none());

    value["cols"] = serde_json::json!(73);
    let current: PaneReadResult = serde_json::from_value(value).unwrap();
    assert_eq!(current.cols, Some(73));
    assert_eq!(serde_json::to_value(current).unwrap()["cols"], 73);
}

#[test]
fn subscription_event_envelope_round_trips() {
    let event = SubscriptionEventEnvelope {
        event: SubscriptionEventKind::PaneOutputMatched,
        data: SubscriptionEventData::PaneOutputMatched(PaneOutputMatchedEvent {
            privacy: Default::default(),
            pane_id: "p_1_1".into(),
            matched_line: "auth: received".into(),
            read: PaneReadResult {
                privacy: Default::default(),
                cols: None,
                pane_id: "p_1_1".into(),
                workspace_id: "w_1".into(),
                tab_id: "t_1_1".into(),
                source: ReadSource::Recent,
                format: ReadFormat::Text,
                text: "auth: received\n".into(),
                files: None,
                commits: None,
                folders: None,
                prompt_pictures: None,
                issue_base: None,
                revision: 0,
                truncated: false,
                effective_offset: None,
                has_more: None,
                alternate_screen: None,
                continuity: None,
                continued: None,
                pictures: None,
                cell_px: None,
            },
        }),
    };

    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("\"event\":\"pane.output_matched\""));
    let restored: SubscriptionEventEnvelope = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, event);
}

#[test]
fn scroll_changed_subscription_event_round_trips() {
    let event = SubscriptionEventEnvelope {
        event: SubscriptionEventKind::ScrollChanged,
        data: SubscriptionEventData::ScrollChanged(PaneScrollChangedEvent {
            privacy: Default::default(),
            pane_id: "p_1_1".into(),
            workspace_id: "w_1".into(),
            scroll: PaneScrollInfo {
                offset_from_bottom: 12,
                max_offset_from_bottom: 240,
                viewport_rows: 30,
            },
        }),
    };

    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("\"event\":\"pane.scroll_changed\""));
    let restored: SubscriptionEventEnvelope = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, event);
}

#[test]
fn agent_status_request_values_remain_strict() {
    assert!(serde_json::from_str::<AgentStatus>(r#""working""#).is_ok());
    assert!(serde_json::from_str::<AgentStatus>(r#""future_status""#).is_err());
}

#[test]
fn pane_report_agent_cancelled_is_optional_and_omitted_when_false() {
    let request: Request = serde_json::from_str(
        r#"{"id":"r","method":"pane.report_agent","params":{"pane_id":"w1:p1","source":"herdr:pi","agent":"pi","state":"idle"}}"#,
    )
    .unwrap();
    let Method::PaneReportAgent(mut params) = request.method else {
        panic!("expected pane.report_agent");
    };
    assert!(!params.cancelled);
    assert!(!serde_json::to_string(&params)
        .unwrap()
        .contains("cancelled"));

    params.cancelled = true;
    let json = serde_json::to_value(&params).unwrap();
    assert_eq!(json["cancelled"], true);
}

#[test]
fn server_advertises_cancelled_agent_reports() {
    assert!(crate::api::server_capabilities().agent_report_cancelled);
    let predating: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert!(!predating.agent_report_cancelled);
}

#[test]
fn server_advertises_name_keep_verdicts() {
    let current = serde_json::to_value(crate::api::server_capabilities()).unwrap();
    assert_eq!(current["pane_name_keep_verdicts"], true);
    let legacy: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert_eq!(
        serde_json::to_value(legacy).unwrap()["pane_name_keep_verdicts"],
        false
    );
}

#[test]
fn server_advertises_new_only_output_waits() {
    let current = serde_json::to_value(crate::api::server_capabilities()).unwrap();
    assert_eq!(current["wait_for_output_new_only"], true);
    let older: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert!(!older.wait_for_output_new_only);
}

#[test]
fn server_advertises_agent_prompt_expectations() {
    assert!(crate::api::server_capabilities().agent_prompt_expectations);
    let predating: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert!(!predating.agent_prompt_expectations);
}

#[test]
fn sign_in_request_capability_defaults_to_false_in_older_pongs() {
    let legacy: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert!(!legacy.sign_in_requests);
    assert!(serde_json::to_value(legacy)
        .unwrap()
        .get("sign_in_requests")
        .is_none());
}

#[test]
fn agent_prompt_rejects_unknown_fields() {
    let err = serde_json::from_value::<Request>(serde_json::json!({
        "id": "req_1",
        "method": "agent.prompt",
        "params": {
            "target": "w1:p1",
            "text": "hello",
            "expect_term": "term_1"
        }
    }))
    .unwrap_err();
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn success_response_round_trips() {
    let response = SuccessResponse {
        id: "req_1".into(),
        result: ResponseResult::Pong {
            version: "0.1.2".into(),
            protocol: 6,
            build_committed_at: std::num::NonZeroU64::new(1700000000),
            capabilities: Some(ServerCapabilities {
                password_requests: false,
                secret_requests: false,
                sign_in_requests: false,
                password_keep: false,
                password_prompts: false,
                input_activity: false,
                live_handoff: true,
                detached_server_daemon: true,
                endpoint_protocol_generation: Some(1),
                surface_interest: true,
                health_check: true,
                ssh_agent_registration: false,
                send_affirm: true,
                stream_multiplex: true,
                credential_registry: true,
                named_files: None,
                private_panes: false,
                file_attachments: Some(FileAttachmentsCapability {
                    max_bytes: 67_108_864,
                    chunk_bytes: 783_360,
                }),
                agent_report_cancelled: false,
                agent_prompt_expectations: true,
                pane_name_keep_verdicts: false,
                turn_index: true,
                agent_settings: true,
                preface: true,
                read_continuity: true,
                read_alternate_screen: true,
                wait_for_output_new_only: true,
                claimed_starters: false,
                pane_pictures: true,
            }),
            name: Some("test-server".into()),
            reach: Some("test-server".into()),
            advertised_endpoint: Some("wss://a-host.example.net:8443".into()),
            session: Some("mobile".into()),
            exe: Some("/opt/herdr".into()),
            auto_close: None,
        },
    };

    let json = serde_json::to_string(&response).unwrap();
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn pong_declarations_are_additive_for_older_peers() {
    // A pong from a server that predates the declaration fields must still
    // parse — the fields are additive and the protocol version did not bump.
    let old_pong = r#"{"id":"req_old","result":{"type":"pong","version":"0.1.0","protocol":6}}"#;
    let restored: SuccessResponse = serde_json::from_str(old_pong).unwrap();
    match restored.result {
        ResponseResult::Pong {
            build_committed_at,
            name,
            reach,
            advertised_endpoint,
            session,
            exe,
            ..
        } => {
            assert_eq!(build_committed_at, None);
            assert_eq!(name, None);
            assert_eq!(reach, None);
            assert_eq!(advertised_endpoint, None);
            assert_eq!(session, None);
            assert_eq!(exe, None);
        }
        other => panic!("expected pong, got {other:?}"),
    }
}

#[test]
fn session_snapshot_request_and_response_round_trip() {
    let request = Request {
        id: "req_snapshot".into(),
        method: Method::SessionSnapshot(EmptyParams::default()),
    };
    let json = serde_json::to_string(&request).unwrap();
    assert!(json.contains("\"method\":\"session.snapshot\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, request);

    let response = SuccessResponse {
        id: "req_snapshot".into(),
        result: ResponseResult::SessionSnapshot {
            snapshot: Box::new(SessionSnapshot {
                version: "0.1.2".into(),
                protocol: 16,
                build_committed_at: std::num::NonZeroU64::new(1700000000),
                focused_workspace_id: None,
                focused_tab_id: None,
                focused_pane_id: None,
                workspaces: Vec::new(),
                tabs: Vec::new(),
                panes: Vec::new(),
                layouts: Vec::new(),
                agents: Vec::new(),
            }),
        },
    };
    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"type\":\"session_snapshot\""));
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn worktree_request_and_response_round_trip() {
    let request = Request {
        id: "req_worktree".into(),
        method: Method::WorktreeCreate(WorktreeCreateParams {
            workspace_id: Some("1".into()),
            branch: Some("worktree/api".into()),
            base: Some("HEAD".into()),
            focus: true,
            trust_repository: true,
            ..WorktreeCreateParams::default()
        }),
    };
    let json = serde_json::to_string(&request).unwrap();
    assert!(json.contains("\"trust_repository\":true"));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, request);

    let response = SuccessResponse {
        id: "req_worktree".into(),
        result: ResponseResult::WorktreeCreated {
            workspace: WorkspaceInfo {
                private: false,
                workspace_id: "w_1".into(),
                number: 2,
                label: "herdr".into(),
                focused: true,
                pane_count: 1,
                tab_count: 1,
                active_tab_id: "w_1:1".into(),
                agent_status: AgentStatus::Unknown,
                tokens: HashMap::new(),
                worktree: Some(WorkspaceWorktreeInfo {
                    repo_key: "/repo/herdr/.git".into(),
                    repo_name: "herdr".into(),
                    repo_root: "/repo/herdr".into(),
                    checkout_path: "/worktrees/herdr/worktree-api".into(),
                    is_linked_worktree: true,
                }),
            },
            tab: TabInfo {
                private: false,
                tab_id: "w_1:1".into(),
                workspace_id: "w_1".into(),
                number: 1,
                label: "herdr".into(),
                focused: true,
                pane_count: 1,
                agent_status: AgentStatus::Unknown,
            },
            root_pane: PaneInfo {
                private: false,
                private_instance: None,
                private_rig: None,
                password_requests: Vec::new(),
                password_graces: Vec::new(),
                far_shell: None,
                ended_agent: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                pane_ref: None,
                pane_id: "w_1-1".into(),
                terminal_id: "term_1".into(),
                workspace_id: "w_1".into(),
                tab_id: "w_1:1".into(),
                focused: true,
                cwd: Some("/worktrees/herdr/worktree-api".into()),
                foreground_cwd: None,
                restore_error: None,
                label: None,
                agent: None,
                title: None,
                terminal_title: None,
                terminal_title_stripped: None,
                display_agent: None,
                agent_status: AgentStatus::Unknown,
                state_labels: HashMap::new(),
                tokens: HashMap::new(),
                agent_session: None,
                scroll: None,
                mouse_tracking: false,
                alternate_screen: false,
                completion_seq: None,
                agent_status_changed_at: Some(1_700_000_000),
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
                revision: 0,
            },
            worktree: WorktreeInfo {
                path: "/worktrees/herdr/worktree-api".into(),
                branch: Some("worktree/api".into()),
                is_bare: false,
                is_detached: false,
                is_prunable: false,
                is_linked_worktree: true,
                open_workspace_id: Some("w_1".into()),
                label: "herdr".into(),
            },
        },
    };
    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"type\":\"worktree_created\""));
    assert!(json.contains("\"worktree\""));
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn worktree_lifecycle_events_round_trip() {
    let subscription = Request {
        id: "sub_worktrees".into(),
        method: Method::EventsSubscribe(EventsSubscribeParams {
            subscriptions: vec![
                Subscription::WorktreeCreated {},
                Subscription::WorktreeOpened {},
                Subscription::WorktreeRemoved {},
            ],
            live_only: false,
        }),
    };
    let json = serde_json::to_string(&subscription).unwrap();
    assert!(json.contains("\"type\":\"worktree.created\""));
    assert!(json.contains("\"type\":\"worktree.opened\""));
    assert!(json.contains("\"type\":\"worktree.removed\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, subscription);

    let workspace = WorkspaceInfo {
        private: false,
        workspace_id: "w_2".into(),
        number: 2,
        label: "herdr".into(),
        focused: true,
        pane_count: 1,
        tab_count: 1,
        active_tab_id: "w_2:1".into(),
        agent_status: AgentStatus::Unknown,
        tokens: HashMap::new(),
        worktree: Some(WorkspaceWorktreeInfo {
            repo_key: "/repo/herdr/.git".into(),
            repo_name: "herdr".into(),
            repo_root: "/repo/herdr".into(),
            checkout_path: "/worktrees/herdr/worktree-api".into(),
            is_linked_worktree: true,
        }),
    };
    let worktree = WorktreeInfo {
        path: "/worktrees/herdr/worktree-api".into(),
        branch: Some("worktree/api".into()),
        is_bare: false,
        is_detached: false,
        is_prunable: false,
        is_linked_worktree: true,
        open_workspace_id: Some("w_2".into()),
        label: "herdr".into(),
    };

    for event in [
        EventEnvelope {
            event: EventKind::WorktreeCreated,
            data: EventData::WorktreeCreated {
                workspace: workspace.clone(),
                worktree: worktree.clone(),
            },
        },
        EventEnvelope {
            event: EventKind::WorktreeOpened,
            data: EventData::WorktreeOpened {
                workspace: workspace.clone(),
                worktree: worktree.clone(),
                already_open: false,
            },
        },
        EventEnvelope {
            event: EventKind::WorktreeRemoved,
            data: EventData::WorktreeRemoved {
                privacy: Default::default(),
                workspace_id: "w_2".into(),
                workspace: Some(workspace.clone()),
                worktree: WorktreeInfo {
                    open_workspace_id: None,
                    ..worktree.clone()
                },
                forced: false,
            },
        },
        EventEnvelope {
            event: EventKind::WorkspaceClosed,
            data: EventData::WorkspaceClosed {
                privacy: Default::default(),
                workspace_id: "w_2".into(),
                workspace: Some(workspace.clone()),
            },
        },
    ] {
        let json = serde_json::to_string(&event).unwrap();
        let restored: EventEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, event);
    }
}

#[test]
fn plugin_link_list_unlink_round_trip() {
    let link = Request {
        id: "plugin_link".into(),
        method: Method::PluginLink(PluginLinkParams {
            path: "/plugins/worktree-bootstrap".into(),
            enabled: true,
            source: None,
        }),
    };
    let json = serde_json::to_string(&link).unwrap();
    assert!(json.contains("\"method\":\"plugin.link\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, link);

    let list = Request {
        id: "plugin_list".into(),
        method: Method::PluginList(PluginListParams {
            plugin_id: Some("example.worktree-bootstrap".into()),
        }),
    };
    let json = serde_json::to_string(&list).unwrap();
    assert!(json.contains("\"method\":\"plugin.list\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, list);

    let unlink = Request {
        id: "plugin_unlink".into(),
        method: Method::PluginUnlink(PluginUnlinkParams {
            plugin_id: "example.worktree-bootstrap".into(),
        }),
    };
    let json = serde_json::to_string(&unlink).unwrap();
    assert!(json.contains("\"method\":\"plugin.unlink\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, unlink);

    let plugin = InstalledPluginInfo {
        plugin_id: "example.worktree-bootstrap".into(),
        name: "Worktree Bootstrap".into(),
        version: "0.1.0".into(),
        min_herdr_version: crate::build_info::BASE_VERSION.into(),
        description: Some("Prepare new worktrees".into()),
        manifest_path: "/plugins/worktree-bootstrap/herdr-plugin.toml".into(),
        plugin_root: "/plugins/worktree-bootstrap".into(),
        enabled: true,
        platforms: None,
        build: vec![PluginManifestBuild {
            platforms: None,
            command: vec!["bun".into(), "install".into()],
        }],
        startup: vec![],
        actions: vec![PluginManifestAction {
            id: "bootstrap".into(),
            title: "Bootstrap worktree".into(),
            description: None,
            contexts: vec![PluginActionContext::Workspace],
            platforms: None,
            command: vec!["bun".into(), "run".into(), "bootstrap.ts".into()],
        }],
        events: vec![PluginManifestEventHook {
            on: "worktree.created".into(),
            platforms: None,
            command: vec!["bun".into(), "run".into(), "bootstrap.ts".into()],
        }],
        panes: vec![PluginManifestPane {
            id: "board".into(),
            title: "Board".into(),
            description: None,
            platforms: None,
            placement: PluginPanePlacement::Overlay,
            width: None,
            height: None,
            command: vec!["bun".into(), "run".into(), "board.ts".into()],
        }],
        link_handlers: vec![PluginManifestLinkHandler {
            id: "github-pr".into(),
            title: "Open GitHub PR".into(),
            pattern: "^https://github.com/[^/]+/[^/]+/(issues|pull)/[0-9]+$".into(),
            action: "bootstrap".into(),
            platforms: None,
        }],
        source: Default::default(),
        warnings: vec![],
    };

    for response in [
        SuccessResponse {
            id: "plugin_link".into(),
            result: ResponseResult::PluginLinked {
                plugin: plugin.clone(),
            },
        },
        SuccessResponse {
            id: "plugin_list".into(),
            result: ResponseResult::PluginList {
                plugins: vec![plugin.clone()],
            },
        },
        SuccessResponse {
            id: "plugin_unlink".into(),
            result: ResponseResult::PluginUnlinked {
                plugin_id: plugin.plugin_id.clone(),
                removed: true,
            },
        },
    ] {
        let json = serde_json::to_string(&response).unwrap();
        let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, response);
    }
}

#[test]
fn layout_export_apply_round_trip() {
    let root = LayoutNode::Split {
        direction: SplitDirection::Right,
        ratio: 0.6,
        first: Box::new(LayoutNode::Pane {
            pane: LayoutPane {
                label: Some("editor".into()),
                cwd: Some("/repo".into()),
                ..Default::default()
            },
        }),
        second: Box::new(LayoutNode::Pane {
            pane: LayoutPane {
                label: Some("tests".into()),
                command: Some(vec!["sh".into(), "-c".into(), "just test".into()]),
                env: HashMap::from([("HERDR_ROLE".into(), "tests".into())]),
                ..Default::default()
            },
        }),
    };

    let export = Request {
        id: "layout_export".into(),
        method: Method::LayoutExport(LayoutExportParams {
            tab_id: Some("w1:1".into()),
            pane_id: None,
        }),
    };
    let json = serde_json::to_string(&export).unwrap();
    assert!(json.contains("\"method\":\"layout.export\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, export);

    let apply = Request {
        id: "layout_apply".into(),
        method: Method::LayoutApply(LayoutApplyParams {
            workspace_id: Some("w1".into()),
            tab_id: None,
            tab_label: Some("dev".into()),
            focus: true,
            root: root.clone(),
        }),
    };
    let json = serde_json::to_string(&apply).unwrap();
    assert!(json.contains("\"method\":\"layout.apply\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, apply);

    let response = SuccessResponse {
        id: "layout_export".into(),
        result: ResponseResult::LayoutExport {
            layout: LayoutDescription {
                workspace_id: "w1".into(),
                tab_id: "w1:1".into(),
                zoomed: false,
                focused_pane_id: "w1-1".into(),
                root,
            },
        },
    };
    let json = serde_json::to_string(&response).unwrap();
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);

    let response = SuccessResponse {
        id: "layout_ratio".into(),
        result: ResponseResult::LayoutSplitRatioSet {
            layout: LayoutDescription {
                workspace_id: "w1".into(),
                tab_id: "w1:1".into(),
                zoomed: false,
                focused_pane_id: "w1-1".into(),
                root: LayoutNode::Pane {
                    pane: LayoutPane {
                        pane_id: Some("w1-1".into()),
                        ..Default::default()
                    },
                },
            },
        },
    };
    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"type\":\"layout_split_ratio_set\""));
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn authority_mutation_requests_round_trip() {
    let workspace_move = Request {
        id: "move_ws".into(),
        method: Method::WorkspaceMove(WorkspaceMoveParams {
            workspace_id: "w1".into(),
            insert_index: 2,
        }),
    };
    let json = serde_json::to_value(&workspace_move).unwrap();
    assert_eq!(json["method"], "workspace.move");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, workspace_move);

    let workspace_move_block = Request {
        id: "move_ws_block".into(),
        method: Method::WorkspaceMoveBlock(WorkspaceMoveBlockParams {
            workspace_ids: vec!["w1".into(), "w2".into()],
            before_workspace_id: Some("w3".into()),
        }),
    };
    let json = serde_json::to_value(&workspace_move_block).unwrap();
    assert_eq!(json["method"], "workspace.move_block");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, workspace_move_block);

    let tab_move = Request {
        id: "move_tab".into(),
        method: Method::TabMove(TabMoveParams {
            tab_id: "w1:1".into(),
            insert_index: 1,
        }),
    };
    let json = serde_json::to_value(&tab_move).unwrap();
    assert_eq!(json["method"], "tab.move");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, tab_move);

    let pane_focus = Request {
        id: "focus_pane".into(),
        method: Method::PaneFocus(PaneTarget {
            pane_id: "w1:1".into(),
        }),
    };
    let json = serde_json::to_value(&pane_focus).unwrap();
    assert_eq!(json["method"], "pane.focus");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, pane_focus);

    let split_ratio = Request {
        id: "set_ratio".into(),
        method: Method::LayoutSetSplitRatio(LayoutSetSplitRatioParams {
            tab_id: Some("w1:1".into()),
            pane_id: None,
            path: vec![false, true],
            ratio: 0.6,
        }),
    };
    let json = serde_json::to_value(&split_ratio).unwrap();
    assert_eq!(json["method"], "layout.set_split_ratio");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, split_ratio);

    let subscription = Request {
        id: "sub_moves".into(),
        method: Method::EventsSubscribe(EventsSubscribeParams {
            subscriptions: vec![
                Subscription::WorkspaceMoved {},
                Subscription::WorkspaceReordered {},
                Subscription::TabMoved {},
                Subscription::LayoutUpdated {},
            ],
            live_only: false,
        }),
    };
    let json = serde_json::to_string(&subscription).unwrap();
    assert!(json.contains("\"type\":\"workspace.moved\""));
    assert!(json.contains("\"type\":\"workspace.reordered\""));
    assert!(json.contains("\"type\":\"tab.moved\""));
    assert!(json.contains("\"type\":\"layout.updated\""));
    let restored: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, subscription);
}

#[test]
fn create_response_round_trips_with_root_pane() {
    let response = SuccessResponse {
        id: "req_2".into(),
        result: ResponseResult::TabCreated {
            tab: TabInfo {
                private: false,
                tab_id: "w_1:2".into(),
                workspace_id: "w_1".into(),
                number: 2,
                label: "review".into(),
                focused: false,
                pane_count: 1,
                agent_status: AgentStatus::Unknown,
            },
            root_pane: PaneInfo {
                private: false,
                private_instance: None,
                private_rig: None,
                password_requests: Vec::new(),
                password_graces: Vec::new(),
                far_shell: None,
                ended_agent: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                pane_ref: None,
                pane_id: "w_1-3".into(),
                terminal_id: "term_example".into(),
                workspace_id: "w_1".into(),
                tab_id: "w_1:2".into(),
                focused: false,
                cwd: Some("/tmp/review".into()),
                foreground_cwd: None,
                restore_error: None,
                label: None,
                agent: None,
                title: None,
                terminal_title: None,
                terminal_title_stripped: None,
                display_agent: None,
                agent_status: AgentStatus::Unknown,
                state_labels: HashMap::new(),
                tokens: HashMap::new(),
                agent_session: None,
                scroll: None,
                mouse_tracking: false,
                alternate_screen: false,
                completion_seq: None,
                agent_status_changed_at: None,
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
                revision: 0,
            },
        },
    };

    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"type\":\"tab_created\""));
    assert!(json.contains("\"root_pane\""));
    let restored: SuccessResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn error_response_round_trips() {
    let response = ErrorResponse {
        id: "req_1".into(),
        error: ErrorBody {
            code: "pane_not_found".into(),
            message: "pane p_1 not found".into(),
        },
    };

    let json = serde_json::to_string(&response).unwrap();
    let restored: ErrorResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn event_wait_parses_typed_match() {
    let json = r#"
    {
        "id": "req_9",
        "method": "events.wait",
        "params": {
            "match_event": {
                "event": "pane_agent_status_changed",
                "pane_id": "p_1",
                "agent_status": "done"
            },
            "timeout_ms": 30000
        }
    }
    "#;

    let request: Request = serde_json::from_str(json).unwrap();
    let Method::EventsWait(params) = request.method else {
        panic!("wrong method parsed");
    };
    assert_eq!(
        params.match_event,
        EventMatch::PaneAgentStatusChanged {
            pane_id: "p_1".into(),
            agent_status: AgentStatus::Done,
        }
    );
}

#[test]
fn pane_link_activate_round_trips() {
    let request = Request {
        id: "req_pane_link".into(),
        method: Method::PaneLinkActivate(PaneLinkActivateParams {
            pane_id: "w1:p1".into(),
            viewport_row: 3,
            col: 7,
            content_revision: Some(42),
            offset_from_bottom: Some(5),
        }),
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "pane.link.activate");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);

    let response = ResponseResult::PaneLinkActivated {
        url: Some("https://example.test".into()),
        handled: false,
    };
    let json = serde_json::to_string(&response).unwrap();
    let restored: ResponseResult = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, response);
}

#[test]
fn plugin_action_list_and_invoke_round_trips() {
    let list = Request {
        id: "req_plugin_action_list".into(),
        method: Method::PluginActionList(PluginActionListParams {
            plugin_id: Some("example.issue-flow".into()),
        }),
    };
    let json = serde_json::to_value(&list).unwrap();
    assert_eq!(json["method"], "plugin.action.list");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, list);

    let invoke = Request {
        id: "req_plugin_action_invoke".into(),
        method: Method::PluginActionInvoke(PluginActionInvokeParams {
            plugin_id: Some("example.issue-flow".into()),
            action_id: "assign-issue".into(),
            context: None,
        }),
    };
    let json = serde_json::to_value(&invoke).unwrap();
    assert_eq!(json["method"], "plugin.action.invoke");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, invoke);

    let action_info = PluginActionInfo {
        plugin_id: "example.issue-flow".into(),
        action_id: "assign-issue".into(),
        title: "Assign Issue".into(),
        description: Some("Open the issue assignment UI".into()),
        contexts: vec![PluginActionContext::Workspace, PluginActionContext::Pane],
        command: vec!["assign".into(), "--issue".into()],
        platforms: Some(vec![PluginPlatform::Linux, PluginPlatform::Macos]),
    };
    assert_eq!(
        action_info.qualified_id(),
        "example.issue-flow.assign-issue"
    );
    let json = serde_json::to_string(&action_info).unwrap();
    let restored: PluginActionInfo = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, action_info);
}

#[test]
fn plugin_pane_open_request_round_trips() {
    let request = Request {
        id: "req_plugin_pane".into(),
        method: Method::PluginPaneOpen(PluginPaneOpenParams {
            plugin_id: "example.board".into(),
            entrypoint: "board".into(),
            placement: Some(PluginPanePlacement::Popup),
            width: Some(crate::popup_size::PopupSize::Cells(90)),
            height: Some(crate::popup_size::PopupSize::Percent(80)),
            workspace_id: None,
            target_pane_id: None,
            direction: None,
            cwd: Some("/tmp".into()),
            focus: true,
            env: [("HERDR_ROLE".to_string(), "board".to_string())].into(),
        }),
    };

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["method"], "plugin.pane.open");
    assert_eq!(json["params"]["placement"], "popup");
    assert_eq!(json["params"]["width"], 90);
    assert_eq!(json["params"]["height"], "80%");
    assert_eq!(json["params"]["env"]["HERDR_ROLE"], "board");
    let restored: Request = serde_json::from_value(json).unwrap();
    assert_eq!(restored, request);
}

#[test]
fn popup_close_request_round_trips() {
    let request = Request {
        id: "popup-close".into(),
        method: Method::PopupClose(EmptyParams::default()),
    };

    let json = serde_json::to_value(request).unwrap();

    assert_eq!(json["method"], "popup.close");
    assert_eq!(json["params"], serde_json::json!({}));
}

#[test]
fn pane_link_resolve_round_trips() {
    let request: Request = serde_json::from_value(serde_json::json!({
        "id": "hover", "method": "pane.link.resolve",
        "params": {"pane_id": "pane-1", "viewport_row": 2, "col": 3}
    }))
    .unwrap();
    assert!(matches!(request.method, Method::PaneLinkResolve(_)));
    let result = ResponseResult::PaneLinkResolved {
        regions: vec![PaneLinkRegion {
            row: 2,
            start_col: 3,
            end_col: 9,
        }],
    };
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["type"], "pane_link_resolved");
    assert_eq!(json["regions"][0]["end_col"], 9);
    assert_eq!(
        serde_json::from_value::<ResponseResult>(json).unwrap(),
        result
    );
}

#[test]
fn read_choices_cover_every_api_value() {
    crate::cli::projection::assert_choices_cover_api_enum(READ_SOURCES);
    crate::cli::projection::assert_choices_cover_api_enum(READ_FORMATS);
}

#[test]
fn turn_index_request_and_response_round_trip() {
    let request =
        serde_json::json!({"id":"req", "method":"pane.turn_index", "params":{"pane_id":"p"}});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert!(matches!(decoded.method, Method::PaneTurnIndex(_)));
    assert!(!crate::api::request_changes_ui(&decoded));
    assert!(!crate::server::client_commands::supports_client_shell_method(&decoded.method));
    assert!(!crate::server::client_commands::supports_client_shell_method_name("pane.turn_index"));
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let response = serde_json::json!({"id":"req", "result": {
        "type":"turn_index", "pane_id":"p", "terminal_id":"t", "reason":null,
        "index":{"agent":"pi", "session_id":"session", "leaf_id":"a", "revision":"opaque", "partial":false,
            "turns":[{"id":"u", "at":1772615700, "start":"prompt", "prompt":"Explain", "end":"answered", "answer":"Ready", "answer_id":"a"}]}
    }});
    let decoded: SuccessResponse = serde_json::from_value(response.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), response);
    for reason in ["no_session", "unsupported_agent", "no_record", "unreadable"] {
        let response = serde_json::json!({"id":"req", "result":{"type":"turn_index", "pane_id":"p", "terminal_id":"t", "index":null, "reason":reason}});
        let decoded: SuccessResponse = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), response);
    }
}

#[test]
fn turn_index_capability_is_advertised_and_defaults_to_absent() {
    assert!(crate::api::server_capabilities().turn_index);
    let old: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert!(!old.turn_index);
}

#[test]
fn agent_settings_request_and_response_round_trip() {
    let request = serde_json::json!({"id":"req", "method":"server.agent_settings", "params":{}});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert!(matches!(decoded.method, Method::ServerAgentSettings(_)));
    assert!(!crate::api::request_changes_ui(&decoded));
    assert!(!crate::server::client_commands::supports_client_shell_method(&decoded.method));
    assert!(
        !crate::server::client_commands::supports_client_shell_method_name("server.agent_settings")
    );
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    for reason in ["no_settings", "unreadable"] {
        let response = serde_json::json!({"id":"req", "result": {
            "type":"server_agent_settings",
            "pi":{"default":{"model":"provider/model", "effort":"high", "permissions":null}, "reason":null, "models":["provider/second", "provider/first"]},
            "claude":{"default":null, "reason":reason, "models":["fable", "opus", "sonnet", "haiku"]},
            "codex":{"default":{"model":null, "effort":"high", "permissions":{"approval":"custom-policy", "sandbox":null, "mode":null}},
                     "reason":null, "models":[{"id":"model-id", "name":"Model Name", "efforts":["low","high"]}]},
            "agy":{"models":[{"id":"model-id", "name":"Model Name"}]}
        }});
        let decoded: SuccessResponse = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), response);
    }
}

#[test]
fn agent_settings_older_and_current_clients_accept_additive_fields() {
    #[derive(Debug, Deserialize, Serialize)]
    struct LegacyAgentDefault {
        model: Option<String>,
        effort: Option<String>,
    }

    #[derive(Debug, Deserialize, Serialize)]
    struct LegacyAgentSettings {
        default: Option<LegacyAgentDefault>,
        reason: Option<AgentSettingsReason>,
    }

    #[derive(Debug, Deserialize, Serialize)]
    struct LegacyPiAgentSettings {
        #[serde(flatten)]
        settings: LegacyAgentSettings,
        models: Vec<String>,
    }

    #[derive(Debug, Deserialize, Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum LegacyResult {
        ServerAgentSettings {
            pi: LegacyPiAgentSettings,
            claude: LegacyAgentSettings,
            codex: LegacyAgentSettings,
            agy: AgyAgentSettings,
        },
    }

    let old = serde_json::json!({
        "type":"server_agent_settings",
        "pi":{"default":{"model":null, "effort":null}, "reason":null, "models":[]},
        "claude":{"default":{"model":"sonnet", "effort":null}, "reason":null},
        "codex":{"default":{"model":"chosen", "effort":"high"}, "reason":null},
        "agy":{"models":[]}
    });
    let mut new = old.clone();
    new["pi"]["default"]["permissions"] = serde_json::Value::Null;
    new["claude"]["default"]["permissions"] =
        serde_json::json!({"approval":null, "sandbox":null, "mode":"custom-mode"});
    new["claude"]["models"] = serde_json::json!(["fable", "opus", "sonnet", "haiku"]);
    new["codex"]["default"]["permissions"] = serde_json::Value::Null;
    new["codex"]["models"] = serde_json::json!([{"id":"chosen", "name":"Chosen", "efforts":[]}]);
    let legacy: LegacyResult = serde_json::from_value(new).unwrap();
    assert_eq!(serde_json::to_value(legacy).unwrap(), old);

    let current: ResponseResult = serde_json::from_value(old).unwrap();
    let normalized = serde_json::to_value(current).unwrap();
    for agent in ["pi", "claude", "codex"] {
        assert_eq!(normalized[agent]["models"], serde_json::json!([]));
        assert_eq!(
            normalized[agent]["default"].get("permissions"),
            Some(&serde_json::Value::Null)
        );
    }
}

#[test]
fn agent_settings_capability_is_advertised_and_defaults_to_absent() {
    let current = serde_json::to_value(crate::api::server_capabilities()).unwrap();
    assert_eq!(current["agent_settings"], true);
    let old: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert_eq!(serde_json::to_value(old).unwrap()["agent_settings"], false);
}

#[test]
fn agent_settings_schema_requires_nullable_keys() {
    let schema = protocol_schema_document();
    let definitions = &schema["schemas"]["success_response"]["$defs"];
    for (name, keys) in [
        ("AgentDefault", &["model", "effort"][..]),
        (
            "AgentPermissionsDefault",
            &["approval", "sandbox", "mode"][..],
        ),
        ("PiAgentSettings", &["default", "reason"][..]),
        ("ClaudeAgentSettings", &["default", "reason"][..]),
        ("CodexAgentSettings", &["default", "reason"][..]),
    ] {
        for &key in keys {
            let definition = &definitions[name];
            assert!(
                definition["required"]
                    .as_array()
                    .is_some_and(|keys| keys.contains(&serde_json::json!(key))),
                "schema made {name}.{key} optional"
            );
            let property = &definition["properties"][key];
            let nullable = property["type"]
                .as_array()
                .is_some_and(|types| types.contains(&serde_json::json!("null")))
                || property["anyOf"]
                    .as_array()
                    .is_some_and(|types| types.iter().any(|entry| entry["type"] == "null"));
            assert!(nullable, "schema forbids null for {name}.{key}");
        }
    }
}

#[test]
fn preface_request_and_response_round_trip() {
    let request = serde_json::json!({"id":"req", "method":"pane.preface", "params":{
        "pane_id":"p", "top_offset":412, "top_lines":["a line", "", "the next line"], "max_turns":40}});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert!(matches!(&decoded.method, Method::PanePreface(params)
        if params.top_offset == Some(412) && params.max_turns == 40));
    assert!(!crate::api::request_changes_ui(&decoded));
    assert!(!crate::server::client_commands::supports_client_shell_method(&decoded.method));
    assert!(!crate::server::client_commands::supports_client_shell_method_name("pane.preface"));
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let held_top = serde_json::json!({"id":"req", "method":"pane.preface", "params":{
        "pane_id":"p", "top_offset":null, "top_lines":null, "max_turns":40}});
    let decoded: Request = serde_json::from_value(held_top.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), held_top);

    let response = serde_json::json!({"id":"req", "result": {
        "type":"preface", "pane_id":"p", "terminal_id":"t", "reason":null,
        "preface":{"agent":"claude", "session_id":"s", "revision":"opaque", "omitted":3, "turns":[
            {"id":"u1", "at":1772615700, "start":"prompt", "prompt":"Explain", "end":"answered",
             "answer":"Ready", "answer_cut":true},
            {"id":"u2", "at":1772615760, "start":"task", "prompt":null, "end":"open", "answer":null},
            {"id":"u3", "at":1772615820, "start":"wake", "prompt":null, "end":"aborted", "answer":null},
            {"id":"u4", "at":1772615880, "start":"prompt", "prompt":"More", "end":"error",
             "answer":null, "prompt_cut":true}]}
    }});
    let decoded: SuccessResponse = serde_json::from_value(response.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), response);
    for reason in [
        "no_session",
        "unsupported_agent",
        "no_record",
        "unreadable",
        "seam_not_found",
        "nothing_above",
    ] {
        let response = serde_json::json!({"id":"req", "result":{"type":"preface", "pane_id":"p",
            "terminal_id":"t", "preface":null, "reason":reason}});
        let decoded: SuccessResponse = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), response);
    }
}

#[test]
fn preface_capability_is_advertised_and_defaults_to_absent() {
    assert!(crate::api::server_capabilities().preface);
    let old: ServerCapabilities = serde_json::from_str(r#"{"live_handoff":true}"#).unwrap();
    assert!(!old.preface);
}

#[test]
fn an_info_keeps_the_parts_it_knows_beside_an_unknown_one() {
    use serde_json::json;

    let known = json!({"type":"list","items":["one"]});
    let later = json!({"type":"later","items":{"any":[1, null]}});
    let info: FormatInfo = serde_json::from_value(json!({
        "format":"test","title":"Test","parts":[later, known],
        "pages":{"more":{"title":"More","parts":[known, later]}}
    }))
    .unwrap();
    let known: InfoPart = serde_json::from_value(known).unwrap();
    assert_eq!(info.parts.len(), 2);
    assert_eq!(info.parts[1], known);
    assert_eq!(info.pages["more"].parts.len(), 2);
    assert_eq!(info.pages["more"].parts[0], known);
}

#[test]
fn a_list_and_a_table_say_when_an_unknown_number_was_left_out() {
    use serde_json::json;

    for whole in [
        json!({"type":"list","items":["one"]}),
        json!({"type":"table","columns":["a"],"rows":[[1]]}),
    ] {
        let part: InfoPart = serde_json::from_value(whole.clone()).unwrap();
        assert_eq!(serde_json::to_value(&part).unwrap(), whole);
        let mut cut = whole;
        cut["cut"] = true.into();
        let cut_part: InfoPart = serde_json::from_value(cut.clone()).unwrap();
        assert_ne!(cut_part, part);
        assert_eq!(serde_json::to_value(&cut_part).unwrap(), cut);
    }
}
