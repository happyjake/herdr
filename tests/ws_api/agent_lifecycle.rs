use super::*;
use serde_json::{json, Value};

struct LifecycleServer {
    child: SpawnedHerdr,
    base: PathBuf,
    socket: PathBuf,
    client_socket: PathBuf,
}

impl LifecycleServer {
    fn start() -> Self {
        let base = unique_test_dir();
        let runtime = base.join("runtime");
        let socket = runtime.join("herdr.sock");
        let client_socket = runtime.join("herdr-client.sock");
        let child = spawn_herdr_with_launch(
            Path::new(env!("CARGO_BIN_EXE_herdr")),
            &base.join("config"),
            &runtime,
            Some(&socket),
            None,
            r#"
[terminal]
shell_mode = "non_login"

[[keys.command]]
key = "prefix+alt+g"
type = "pane"
command = """printf 'custom-ready\n'; IFS= read -r line"""
"#,
            &[("HOME", base.to_str().unwrap()), ("PATH", "/usr/bin:/bin")],
        );
        wait_for_socket(&socket, Duration::from_secs(5));
        let server = Self {
            child,
            base,
            socket,
            client_socket,
        };
        server.call(
            "workspace.create",
            json!({"cwd": server.base, "focus": true}),
        );
        server
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let response = unix_request(
            &self.socket,
            &json!({"id": method, "method": method, "params": params}).to_string(),
        );
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }

    fn argv_pane(&self, argv: &[&str]) -> String {
        self.call(
            "layout.apply",
            json!({"root": {"type": "pane", "command": argv}}),
        )["layout"]["root"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn custom_command_pane(&self) -> String {
        wait_for_socket(&self.client_socket, Duration::from_secs(5));
        let mut stream = UnixStream::connect(&self.client_socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_, error) = support::client_shell_handshake(&mut stream, 1, 80, 24).unwrap();
        assert_eq!(error, None);
        let deadline = Instant::now() + Duration::from_secs(5);
        let command_id = loop {
            assert!(
                Instant::now() < deadline,
                "client did not receive a command manifest"
            );
            let (variant, payload) = support::read_server_message(&mut stream).unwrap();
            if variant != support::SERVER_MESSAGE_ENDPOINT_CONTROL {
                continue;
            }
            let ((codec, data), _): ((String, String), _) =
                bincode::decode_from_slice(&payload, bincode::config::standard()).unwrap();
            if codec == "shell.snapshot.v1" {
                let snapshot: Value = serde_json::from_str(&data).unwrap();
                break snapshot["commands"][0]["command_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            }
        };
        self.call("command.invoke", json!({"command_id": command_id}));
        self.call("pane.current", json!({}))["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn wait_output(&self, pane_id: &str, value: &str) {
        let result = self.call(
            "pane.wait_for_output",
            json!({"pane_id": pane_id, "source": "recent",
                "match": {"type": "substring", "value": value}, "timeout_ms": 4000}),
        );
        assert_eq!(result["type"], "output_matched", "{result}");
    }

    fn report(&self, pane_id: &str) {
        self.call(
            "pane.report_agent",
            json!({"pane_id": pane_id, "source": "custom:fixture",
                "agent": "fixture-agent", "state": "working"}),
        );
        self.assert_active(pane_id);
    }

    fn pane(&self, pane_id: &str) -> Value {
        self.call("pane.get", json!({"pane_id": pane_id}))["pane"].clone()
    }

    fn assert_active(&self, pane_id: &str) {
        let pane = self.pane(pane_id);
        assert_eq!(pane["agent"], "fixture-agent", "{pane}");
        assert_eq!(pane["agent_status"], "working", "{pane}");
    }

    fn enter(&self, pane_id: &str, text: &str) {
        self.call(
            "pane.send_input",
            json!({"pane_id": pane_id, "text": text, "keys": ["Enter"]}),
        );
    }

    fn wait_for_release(&self, pane_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let pane = self.pane(pane_id);
            if pane["agent"].is_null() {
                assert_eq!(pane["ended_agent"], "fixture-agent", "{pane}");
                return;
            }
            assert!(Instant::now() < deadline, "agent still active: {pane}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn check_interactive_shell(&self, pane_id: &str, marker: &str) {
        // The foreground child holds its read until the next Enter. Splitting
        // the marker prevents matching the echoed command line.
        self.enter(
            pane_id,
            &format!(r#"sh -c 'printf "%s-%s\n" {marker} ready; IFS= read -r line'"#),
        );
        self.wait_output(pane_id, &format!("{marker}-ready"));
        self.report(pane_id);
        self.enter(pane_id, "finish");
        self.wait_for_release(pane_id);
    }

    fn handoff(&self) {
        self.call("server.live_handoff", json!({}));
        wait_for_socket(&self.socket, Duration::from_secs(5));
    }

    fn stop(self) {
        self.call("server.stop", json!({}));
        cleanup_spawned_herdr(self.child, self.base);
    }
}

#[test]
fn argv_command_keeps_reported_agent_until_it_returns_to_a_shell() {
    let _lock = test_lock();
    let server = LifecycleServer::start();
    let pane = server.argv_pane(&[
        "/bin/sh",
        "-c",
        "printf 'command-ready\n'; IFS= read -r line",
    ]);
    server.wait_output(&pane, "command-ready");
    server.report(&pane);
    // A command shell has no foreground child while held in its read builtin.
    thread::sleep(Duration::from_secs(3));
    server.assert_active(&pane);
    server.handoff();
    thread::sleep(Duration::from_secs(3));
    server.assert_active(&pane);
    server.enter(&pane, "finish");
    server.wait_for_release(&pane);
    server.check_interactive_shell(&pane, "respawned");
    server.stop();
}

#[test]
fn custom_shell_command_keeps_reported_agent_without_a_foreground_child() {
    let _lock = test_lock();
    let server = LifecycleServer::start();
    let pane = server.custom_command_pane();
    server.wait_output(&pane, "custom-ready");
    server.report(&pane);
    thread::sleep(Duration::from_secs(3));
    server.assert_active(&pane);
    server.handoff();
    thread::sleep(Duration::from_secs(3));
    server.assert_active(&pane);
    server.stop();
}

#[test]
fn bare_shell_argv_releases_reported_agent_on_return_to_prompt() {
    let _lock = test_lock();
    let server = LifecycleServer::start();
    let pane = server.argv_pane(&["/bin/sh"]);
    server.check_interactive_shell(&pane, "initial");
    server.handoff();
    server.check_interactive_shell(&pane, "imported");
    server.stop();
}
