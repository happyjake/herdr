use super::*;
use std::io::{BufRead as _, BufReader};
use std::os::unix::net::UnixListener;

const GH_OUTPUT: &str = include_str!("gh-web.fixture.stderr");
const CODEX_OUTPUT: &str = include_str!("codex-device.fixture.stdout");

const WAIT_FOR_RELEASE: &str = r#"
    limit=0
    while [ ! -e release ]; do
        [ "$limit" -lt 300 ] || exit 91
        limit=$((limit+1))
        sleep .05
    done
"#;

fn write_fixture(fixture: &Fixture, file: &str, bytes: &str) {
    fs::write(fixture.server().base.join(file), bytes).unwrap();
}

struct RunningTool<'a>(&'a Fixture);

impl Drop for RunningTool<'_> {
    fn drop(&mut self) {
        let cli_finished = !read(self.0, "cli.status").is_empty();
        if cli_finished && !thread::panicking() {
            return;
        }
        if !cli_finished {
            kill_fixture_group(self.0, "detached.pid");
        }
        kill_fixture_group(self.0, "tool.pid");
    }
}

fn kill_fixture_group(fixture: &Fixture, pid_file: &str) {
    if let Ok(pid) = read(fixture, pid_file).trim().parse::<libc::pid_t>() {
        if pid > 1 {
            // Each fixture writes its own process group leader's PID.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

fn write_tool<'a>(fixture: &'a Fixture, script: &str) -> RunningTool<'a> {
    write_fixture(
        fixture,
        "sign-in-tool",
        &format!("printf '%s\\n' \"$$\" >tool.pid\nprintf '%s\\n' \"$PPID\" >cli.pid\n{script}"),
    );
    RunningTool(fixture)
}

fn run_tool<'a>(fixture: &'a Fixture, pane: &str, flags: &str, script: &str) -> RunningTool<'a> {
    let running = write_tool(fixture, script);
    launch(
        fixture,
        pane,
        &format!("sign-in {flags} -- /bin/sh sign-in-tool"),
    );
    running
}

#[test]
fn sign_in_shows_stderr_and_ends_when_the_tool_exits() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    write_fixture(&fixture, "gh-output", GH_OUTPUT);

    let _tool = run_tool(
        &fixture,
        &pane,
        "--for 'publish the build'",
        &format!(
            r#"
                [ -t 0 ] && exit 90
                if ( : </dev/tty ) 2>/dev/null; then exit 90; fi
                cat gh-output >&2
                {WAIT_FOR_RELEASE}
                printf 'done\n'
                exit 37
            "#
        ),
    );

    let opened = request(&fixture, &pane, "github.com");
    assert_eq!(opened["asks"], "sign-in");
    assert_eq!(opened["command"], "/bin/sh sign-in-tool");
    assert_eq!(opened["secret"]["purpose"], "publish the build");
    let sign_in = &opened["secret"]["sign_in"];
    assert_eq!(sign_in["link"], "https://github.com/login/device");
    assert_eq!(sign_in["words"], GH_OUTPUT.trim_matches('\n'));
    assert_eq!(sign_in["code_back"], false);
    assert_eq!(read(&fixture, "cli.err"), GH_OUTPUT);

    write_fixture(&fixture, "release", "");
    finished(
        &fixture,
        37,
        "done\n",
        &format!("{GH_OUTPUT}herdr: the sign-in program exited with status 37\n"),
    );
    wait_for(ASK_TIMEOUT, || {
        fixture
            .get(&pane)
            .get("password_requests")
            .is_none()
            .then_some(())
    });
    let record = record_entries(&mut fixture.ws());
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["id"], opened["id"]);
    assert_eq!(record[0]["outcome"], "command_ended");
}

#[test]
fn sign_in_sends_a_code_once_and_masks_later_output() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    write_fixture(&fixture, "device-output", CODEX_OUTPUT);
    let _tool = run_tool(
        &fixture,
        &pane,
        "--code-back",
        &format!(
            r#"
                cat device-output
                IFS= read -r code && [ "$code" = "fixture-code" ] || exit 92
                if IFS= read -r extra; then exit 93; fi
                printf 'stdout=%s-' "${{code%-*}}"
                printf 'stderr=%s' "$code" >&2
                {WAIT_FOR_RELEASE}
                printf '%s\n' "${{code##*-}}"
                exit 17
            "#
        ),
    );
    let opened = request(&fixture, &pane, "auth.openai.com");
    let sign_in = &opened["secret"]["sign_in"];
    assert_eq!(sign_in["link"], "https://auth.openai.com/codex/device");
    assert_eq!(sign_in["code_back"], true);
    let words = sign_in["words"].as_str().unwrap();
    assert!(words.contains("Welcome to Codex [v0.180.0]"), "{words}");
    assert!(
        words.contains("https://auth.openai.com/codex/device\n\n2. Enter this"),
        "{words}"
    );
    assert!(words.contains("   ABCD-12345\n"), "{words}");
    assert!(!words.contains('\u{1b}'), "{words}");
    assert_eq!(read(&fixture, "cli.out"), CODEX_OUTPUT);

    let mut ws = fixture.ws();
    let reply = ws.request(&call(
        "answer",
        "password_request.answer",
        json!({"request_id": opened["id"], "password": "fixture-code", "with": "typed"}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    assert!(fixture.get(&pane).get("password_requests").is_none());
    wait_for(ASK_TIMEOUT, || {
        assert!(read(&fixture, "cli.status").is_empty());
        read(&fixture, "cli.out").ends_with("stdout=").then_some(())
    });
    write_fixture(&fixture, "release", "");
    finished(
        &fixture,
        17,
        &format!("{CODEX_OUTPUT}stdout=••••\n"),
        "stderr=••••\nherdr: the sign-in program exited with status 17\n",
    );
    let record = record_entries(&mut ws);
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["outcome"], "answered");
    assert_eq!(record[0]["with"], "typed");
    assert!(!fs::read_to_string(fixture.record_path())
        .unwrap()
        .contains("fixture-code"));
}

#[test]
fn sign_in_delivers_later_output_when_the_tool_has_closed_stdin() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let socket = fixture.server().base.join("answer.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _tool = write_tool(
        &fixture,
        r#"
            wait_for_file() {
                limit=0
                while [ ! -e "$1" ]; do
                    [ "$limit" -lt 300 ] || exit 91
                    limit=$((limit+1))
                    sleep .05
                done
            }
            exec 0<&-
            printf 'https://example.com/\n'
            wait_for_file answered
            printf 'important result\n'
            wait_for_file release
            exit 0
        "#,
    );
    send(
        &fixture,
        &pane,
        &format!(
            "HERDR_SOCKET_PATH='{}' {}",
            socket.display(),
            command("sign-in --code-back -- /bin/sh sign-in-tool")
        ),
    );
    let mut ping = accept_fixture_connection(&listener);
    answer_fixture_call(
        &mut ping,
        "ping",
        json!({"type": "pong", "capabilities": {"sign_in_requests": true}}),
    );
    drop(ping);

    let mut held = accept_fixture_connection(&listener);
    let ask = answer_fixture_call(
        &mut held,
        "password_request.ask",
        json!({"type": "password_request_opened", "request_id": "pr_fixture", "seconds": 600}),
    );
    assert_eq!(ask["params"]["secret"]["sign_in"]["code_back"], true);
    writeln!(
        held,
        "{}",
        json!({"id": ask["id"], "result": {
            "type": "password_request_ended", "request_id": "pr_fixture",
            "outcome": "answered", "password": "fixture-code"
        }})
    )
    .unwrap();
    // The CLI drops the held connection after parsing the answer. Keep the
    // tool alive until the resulting write to its closed stdin has been tried
    // and the later output has made it through the same process driver.
    assert_eq!(held.read(&mut [0]).unwrap(), 0);
    write_fixture(&fixture, "answered", "");
    wait_for(ASK_TIMEOUT, || {
        assert!(
            read(&fixture, "cli.status").is_empty(),
            "{}",
            read(&fixture, "cli.err")
        );
        read(&fixture, "cli.out")
            .ends_with("important result\n")
            .then_some(())
    });
    write_fixture(&fixture, "release", "");
    finished(
        &fixture,
        0,
        "https://example.com/\nimportant result\n",
        "herdr: the sign-in program exited with status 0\n",
    );
}

fn answer_fixture_call(stream: &mut UnixStream, method: &str, result: Value) -> Value {
    let request = read_fixture_call(stream, method);
    writeln!(stream, "{}", json!({"id": request["id"], "result": result})).unwrap();
    request
}

fn read_fixture_call(stream: &mut UnixStream, method: &str) -> Value {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    let request: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["method"], method);
    request
}

#[test]
fn sign_in_too_old_does_not_start_the_tool() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let socket = fixture.server().base.join("old.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _tool = write_tool(&fixture, "exit 91");
    send(
        &fixture,
        &pane,
        &format!(
            "HERDR_SOCKET_PATH='{}' {}",
            socket.display(),
            command("sign-in -- /bin/sh sign-in-tool")
        ),
    );
    let mut stream = accept_fixture_connection(&listener);
    answer_fixture_call(
        &mut stream,
        "ping",
        json!({"type": "pong", "capabilities": {"secret_requests": true}}),
    );
    finished(
        &fixture,
        2,
        "",
        "herdr: this herdr server is older than herdr secret; it needs an update\n",
    );
    assert!(!fixture.server().base.join("tool.pid").exists());
}

#[test]
fn sign_in_returns_the_tool_status_when_it_exits_before_printing_a_link() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        r#"
            IFS= read -r input || exit 94
            printf 'got %s\n' "$input"
            printf 'sign-in is unavailable' >&2
            exit 27
        "#,
    );
    // The first run deliberately has terminal stdin. Repeat with a redirected
    // caller to demonstrate the existing run input behavior for sign-in.
    assert_eq!(exit_code(&fixture), 94);
    assert!(record_entries(&mut fixture.ws()).is_empty());
    write_fixture(&fixture, "input", "redirected input\n");
    launch(&fixture, &pane, "sign-in -- /bin/sh sign-in-tool <input");
    finished(
        &fixture,
        27,
        "got redirected input\n",
        "sign-in is unavailable\nherdr: the sign-in program exited with status 27\n",
    );
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
#[cfg(debug_assertions)]
fn sign_in_without_a_link_times_out_before_asking() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_TEST_SIGN_IN_LINK_SECS", "1")]);
    let pane = fixture.pane();
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        &format!("printf 'only http://example.com/\\n'\n{WAIT_FOR_RELEASE}"),
    );
    finished(
        &fixture,
        3,
        "only http://example.com/\n",
        "herdr: the program printed no link in 60 seconds, so nobody was asked; it was stopped\n",
    );
    assert!(fixture.get(&pane).get("password_requests").is_none());
    assert!(record_entries(&mut fixture.ws()).is_empty());
}

#[test]
#[cfg(debug_assertions)]
fn sign_in_stops_when_the_request_expires() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[("HERDR_TEST_PASSWORD_REQUEST_SECS", "2")]);
    let pane = fixture.pane();
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        &format!("printf 'https://example.com/\\n'\n{WAIT_FOR_RELEASE}"),
    );
    let opened = request(&fixture, &pane, "example.com");
    assert_eq!(
        opened["ends_at"].as_u64().unwrap() - opened["asked_at"].as_u64().unwrap(),
        2
    );
    assert_eq!(exit_code(&fixture), 3, "{}", read(&fixture, "cli.err"));
    assert!(
        read(&fixture, "cli.err").ends_with("herdr: nobody answered; the sign-in was stopped\n"),
    );
    let record = record_entries(&mut fixture.ws());
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["outcome"], "expired");
}

#[test]
fn sign_in_decline_stops_even_a_child_that_ignores_term() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (listener, start_descendant) = stubborn_descendant(&fixture);
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        &format!(
            r#"
                trap 'exit 0' TERM
                {start_descendant}
                printf 'https://example.com/\n'
                {WAIT_FOR_RELEASE}
            "#
        ),
    );
    let mut descendant = accept_fixture_connection(&listener);
    let opened = request(&fixture, &pane, "example.com");
    let mut ws = fixture.ws();
    let reply = ws.request(&call(
        "decline",
        "password_request.decline",
        json!({"request_id": opened["id"]}),
    ));
    assert_eq!(reply["result"]["type"], "ok", "{reply}");
    assert_eq!(exit_code(&fixture), 3, "{}", read(&fixture, "cli.err"));
    assert!(
        read(&fixture, "cli.err").ends_with("herdr: the person said no; the sign-in was stopped\n"),
    );
    assert_eq!(descendant.read(&mut [0]).expect("descendant survived"), 0);
    let record = record_entries(&mut ws);
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["outcome"], "declined");
}

fn stubborn_descendant(fixture: &Fixture) -> (UnixListener, String) {
    let socket = fixture.server().base.join("descendant.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let test = std::env::current_exe().unwrap();
    let test = test.to_str().unwrap().replace('\'', "'\"'\"'");
    let command = format!(
        "(trap '' INT TERM HUP; SIGN_IN_DESCENDANT=descendant.sock exec '{test}' --ignored --exact \
         password_requests::secret_cli::sign_in::hold_sign_in_descendant) >/dev/null 2>&1 &"
    );
    (listener, command)
}

fn accept_fixture_connection(listener: &UnixListener) -> UnixStream {
    let stream = wait_for(ASK_TIMEOUT, || match listener.accept() {
        Ok((stream, _)) => Some(stream),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => None,
        Err(err) => panic!("{err}"),
    });
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(ASK_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(ASK_TIMEOUT)).unwrap();
    stream
}

#[test]
#[ignore = "run with the sign-in tool as parent"]
fn hold_sign_in_descendant() {
    let mut stream = UnixStream::connect(std::env::var_os("SIGN_IN_DESCENDANT").unwrap()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    // On a failed test, dropping the test's end releases this process as well.
    let _ = stream.read(&mut [0]);
}

#[test]
fn sign_in_stops_a_leader_and_its_descendant_and_ends_the_request() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let (listener, start_descendant) = stubborn_descendant(&fixture);
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        &format!(
            r#"
                trap 'printf "stopped\n"; printf "ending" >&2; exit 31' TERM
                {start_descendant}
                printf 'https://example.com/\n'
                wait "$!"
            "#
        ),
    );
    let mut descendant = accept_fixture_connection(&listener);
    let opened = request(&fixture, &pane, "example.com");
    signal_cli(&fixture, libc::SIGHUP);
    finished(
        &fixture,
        128 + libc::SIGHUP,
        "https://example.com/\nstopped\n",
        "ending\nherdr: stopped by a signal; the sign-in was stopped\n",
    );
    assert_eq!(descendant.read(&mut [0]).expect("descendant survived"), 0);
    assert_canceled_request(&fixture, &pane, &opened);
}

#[test]
fn sign_in_cancels_on_each_stop_signal_even_when_the_tool_ignores_it() {
    let _lock = test_lock();
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let fixture = Fixture::start(&[]);
        let pane = fixture.pane();
        let _tool = run_tool(
            &fixture,
            &pane,
            "",
            &format!(
                r#"
                    trap '' INT TERM HUP
                    printf 'https://example.com/\n'
                    {WAIT_FOR_RELEASE}
                "#
            ),
        );
        let opened = request(&fixture, &pane, "example.com");
        signal_cli(&fixture, signal);
        finished(
            &fixture,
            128 + signal,
            "https://example.com/\n",
            "herdr: stopped by a signal; the sign-in was stopped\n",
        );
        let tool = read(&fixture, "tool.pid")
            .trim()
            .parse::<libc::pid_t>()
            .unwrap();
        assert!(tool > 1);
        // Herdr should have reaped this exact leader before returning.
        assert_eq!(unsafe { libc::kill(tool, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        assert_canceled_request(&fixture, &pane, &opened);
    }
}

fn signal_cli(fixture: &Fixture, signal: libc::c_int) {
    let pid = read(fixture, "cli.pid")
        .trim()
        .parse::<libc::pid_t>()
        .unwrap();
    assert!(pid > 1);
    // The tool just reported the PID of its Herdr parent.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

fn assert_canceled_request(fixture: &Fixture, pane: &str, opened: &Value) {
    wait_for(ASK_TIMEOUT, || {
        fixture
            .get(pane)
            .get("password_requests")
            .is_none()
            .then_some(())
    });
    let record = record_entries(&mut fixture.ws());
    assert_eq!(record.len(), 1);
    assert_eq!(record[0]["id"], opened["id"]);
    assert_eq!(record[0]["outcome"], "command_ended");
}

#[test]
fn sign_in_stops_when_the_pane_or_server_closes() {
    let _lock = test_lock();
    for (method, reason) in [
        ("pane.close", "the pane was closed"),
        ("server.stop", "the herdr server ended the request"),
    ] {
        let fixture = Fixture::start(&[]);
        let pane = fixture.pane();
        let _tool = write_tool(
            &fixture,
            &format!("printf 'https://example.com/\\n'\n{WAIT_FOR_RELEASE}"),
        );
        launch_detached(&fixture, &pane, "sign-in -- /bin/sh sign-in-tool");
        request(&fixture, &pane, "example.com");
        let params = if method == "pane.close" {
            json!({"pane_id": pane})
        } else {
            json!({})
        };
        let reply = fixture.local(method, params);
        assert_eq!(reply["result"]["type"], "ok", "{reply}");
        assert_eq!(exit_code(&fixture), 3, "{}", read(&fixture, "cli.err"));
        assert!(read(&fixture, "cli.err")
            .ends_with(&format!("herdr: {reason}; the sign-in was stopped\n")));
    }
}

#[test]
fn sign_in_fixture_cleans_up_the_detached_cli_before_the_tool_starts() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let guard = write_tool(&fixture, "exit 91");
    let socket = fixture.server().base.join("pending-ping.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    send(
        &fixture,
        &pane,
        &format!("export HERDR_SOCKET_PATH='{}'", socket.display()),
    );
    launch_detached(&fixture, &pane, "sign-in -- /bin/sh sign-in-tool");
    let mut ping = accept_fixture_connection(&listener);
    read_fixture_call(&mut ping, "ping");
    assert!(!fixture.server().base.join("tool.pid").exists());

    // The CLI was waiting for a pong. Require the guard to close its socket
    // before the five-second open deadline could let the CLI exit on its own.
    ping.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    drop(guard);
    assert_eq!(ping.read(&mut [0]).unwrap(), 0);
    assert!(read(&fixture, "cli.status").is_empty());
}

#[test]
fn sign_in_stops_an_unplaced_tool_after_it_prints_a_link() {
    use std::process::{Child, Command, Stdio};

    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let base = &fixture.server().base;
    let _tool = write_tool(
        &fixture,
        &format!("printf 'https://example.com/\\n'\n{WAIT_FOR_RELEASE}"),
    );
    let mut cli = Reap(
        Command::new(env!("CARGO_BIN_EXE_herdr"))
            .args(["secret", "sign-in", "--", "/bin/sh", "sign-in-tool"])
            .env("HERDR_SOCKET_PATH", &fixture.server().socket_path)
            .current_dir(base)
            .stdin(Stdio::null())
            .stdout(fs::File::create(base.join("cli.out")).unwrap())
            .stderr(fs::File::create(base.join("cli.err")).unwrap())
            .spawn()
            .unwrap(),
    );
    let status = wait_for(ASK_TIMEOUT, || cli.0.try_wait().unwrap());
    assert_eq!(status.code(), Some(2));
    assert_eq!(read(&fixture, "cli.out"), "https://example.com/\n");
    assert!(read(&fixture, "cli.err")
        .ends_with("herdr: this command belongs to no pane herdr knows, so nobody was asked\n"));
    assert!(record_entries(&mut fixture.ws()).is_empty());
    // A completed CLI has already reaped the tool.
    write_fixture(&fixture, "cli.status", "2\n");
}

#[test]
fn sign_in_waits_for_the_tool_to_finish_its_lines() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        &format!(
            r#"
                printf 'ignored https://user@example.com/\n'
                printf 'Open (https:/' >&2
                limit=0
                while [ ! -e next ]; do
                    [ "$limit" -lt 200 ] || exit 91
                    limit=$((limit+1))
                    sleep .05
                done
                printf '/example.com/activate).\nCopy (ABCD-1234)\n' >&2
                {WAIT_FOR_RELEASE}
            "#
        ),
    );
    wait_for(ASK_TIMEOUT, || {
        read(&fixture, "cli.err")
            .ends_with("Open (https:/")
            .then_some(())
    });
    assert!(fixture.get(&pane).get("password_requests").is_none());
    write_fixture(&fixture, "next", "");
    let opened = request(&fixture, &pane, "example.com");
    let sign_in = &opened["secret"]["sign_in"];
    assert_eq!(sign_in["link"], "https://example.com/activate");
    assert_eq!(
        sign_in["words"],
        "ignored https://user@example.com/\nOpen (https://example.com/activate).\nCopy (ABCD-1234)",
    );
    write_fixture(&fixture, "release", "");
    finished(
        &fixture,
        0,
        "ignored https://user@example.com/\n",
        "Open (https://example.com/activate).\nCopy (ABCD-1234)\nherdr: the sign-in program exited with status 0\n",
    );
}

#[test]
fn sign_in_opens_once_while_the_tool_keeps_printing() {
    let _lock = test_lock();
    let fixture = Fixture::start(&[]);
    let pane = fixture.pane();
    let _tool = run_tool(
        &fixture,
        &pane,
        "",
        r#"
            printf 'https://example.com/\nprogress 0\nprogress 1\nprogress 2\nprogress 3\n'
            i=4
            while [ ! -e release ]; do
                [ "$i" -lt 150 ] || exit 91
                printf 'progress %s\n' "$i"
                i=$((i+1))
                sleep .1
            done
        "#,
    );
    let opened = request(&fixture, &pane, "example.com");
    let words = opened["secret"]["sign_in"]["words"].as_str().unwrap();
    assert!(words.contains("progress 3\n"), "{words}");
    // A second snapshot must stay fixed even as more output gets through.
    wait_for(ASK_TIMEOUT, || {
        (read(&fixture, "cli.out").lines().count() > words.lines().count() + 2).then_some(())
    });
    assert_eq!(fixture.get(&pane)["password_requests"], json!([opened]));
    write_fixture(&fixture, "release", "");
    assert_eq!(exit_code(&fixture), 0);
    wait_for(ASK_TIMEOUT, || {
        fixture
            .get(&pane)
            .get("password_requests")
            .is_none()
            .then_some(())
    });
    assert_eq!(record_entries(&mut fixture.ws()).len(), 1);
}
