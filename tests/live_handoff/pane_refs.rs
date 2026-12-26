use super::*;

const FOREIGN: &str = "beta/w123456789ABCDEFGHJKMNPQRSTVWXYZ0:pZ";

// Generate one valid envelope per pane field, including each alternative of
// nested tagged unions. Leave the other fields bare to catch partial checks.
fn targets(schema: &Value, defs: &Value, stack: &mut Vec<String>) -> Vec<Value> {
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference.rsplit('/').next().unwrap().to_owned();
        if stack.contains(&name) {
            return vec![];
        }
        stack.push(name.clone());
        let values = targets(&defs[&name], defs, stack);
        stack.pop();
        return values;
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(branches) = schema[key].as_array() {
            return branches
                .iter()
                .flat_map(|b| targets(b, defs, stack))
                .collect();
        }
    }
    if let Some(items) = schema.get("items") {
        return targets(items, defs, stack)
            .into_iter()
            .map(|v| json!([v]))
            .collect();
    }
    let mut cases = vec![];
    for (key, field) in schema["properties"].as_object().into_iter().flatten() {
        let values = if key.ends_with("pane_id")
            || key == "for_pane"
            || (key == "target" && field["type"] == "string")
        {
            vec![json!(FOREIGN)]
        } else {
            targets(field, defs, stack)
        };
        for value in values {
            let mut params = sample(
                schema,
                defs,
                "",
                &json!({"pane_id":"w1:p1","workspace_id":"w1","tab_id":"w1:t1"}),
            );
            params[key] = value;
            cases.push(params);
        }
    }
    cases
}

#[test]
fn every_pane_parameter_checks_references_before_dispatch() {
    let home = unique_test_dir();
    let fixture = Fixture::start(&home, unused_local_port());
    let mut ws = device(fixture.address, TOKEN, true);
    let catalog: Value =
        serde_json::from_str(include_str!("../../docs/next/api/herdr-api.schema.json")).unwrap();
    let schema = &catalog["schemas"]["request"];
    let mut count = 0;
    for method in schema["oneOf"].as_array().unwrap() {
        let name = method["properties"]["method"]["const"].as_str().unwrap();
        let mut cases = targets(
            &method["properties"]["params"],
            &schema["$defs"],
            &mut vec![],
        );
        if name == "layout.apply" {
            // The schema walk stops at recursive references to LayoutNode.
            cases.push(json!({"root": {
                "type": "split", "direction": "right", "ratio": 0.5,
                "first": {"type": "pane"},
                "second": {
                    "type": "split", "direction": "down", "ratio": 0.5,
                    "first": {"type": "pane", "pane_id": FOREIGN},
                    "second": {"type": "pane"}
                }
            }}));
        }
        for params in cases {
            let response = device_call(&mut ws, name, params.clone());
            assert_eq!(
                response["error"],
                json!({
                    "code":"pane_on_other_server",
                    "message":"w123456789ABCDEFGHJKMNPQRSTVWXYZ0:pZ is on beta; this server has not declared its own name (websocket_api.reach). Run the command there."
                }),
                "{name} {params}: {response}"
            );
            count += 1;
        }
    }
    assert!(count >= 100, "only {count} pane targets checked");
    drop(ws);
    drop(fixture);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn pane_refs_check_agent_filters_and_interleaved_websocket_requests() {
    let home = unique_test_dir();
    let fixture = Fixture::start(&home, unused_local_port());
    let mut ws = device(fixture.address, TOKEN, true);
    let filter = json!({"op":"all","filters":[
        {"op":"not","filter":{"op":"in","field":"pane_id","values":["w1:p1","beta/w1:p2"]}}
    ]});
    let view = device_call(
        &mut ws,
        "agent.view.set",
        json!({"source":"test","filter":filter}),
    );
    assert_eq!(view["error"]["code"], "pane_on_other_server", "{view}");
    assert_ok(device_call(
        &mut ws,
        "events.subscribe",
        json!({"subscriptions":[{"type":"pane.created"}]}),
    ));
    for (method, params) in [
        (
            "pane.read",
            json!({"pane_id":"beta/w1:p2","source":"recent"}),
        ),
        (
            "agent.wait",
            json!({"target":"beta/w1:p2","timeout_ms":100}),
        ),
    ] {
        let response = device_call(&mut ws, method, params);
        assert_eq!(
            response["error"]["code"], "pane_on_other_server",
            "{response}"
        );
    }
    drop(ws);
    drop(fixture);
    fs::remove_dir_all(home).unwrap();
}
