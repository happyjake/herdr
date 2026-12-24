use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

fn git(fixture: &Fixture) -> Command {
    let mut command = Command::new("git");
    isolate(&mut command, &fixture.dir);
    command
        .arg("-C")
        .arg(&fixture.dir)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_TERMINAL_PROMPT")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .stdin(Stdio::null());
    command
}

fn git_helper_env(command: &mut Command, fixture: &Fixture) {
    command
        .env("SSH_ASKPASS", &fixture.helper)
        .env("DISPLAY", "herdr")
        .env("HERDR_SOCKET_PATH", &fixture.socket);
}

fn configure(fixture: &Fixture, args: &[&str]) {
    let output = Process::spawn(git(fixture).args(args)).output();
    assert!(
        output.status.success(),
        "git setup: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn git_http_preserves_configured_askpass_and_terminal_fallback() {
    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let listener = ssh::loopback();
    let url = format!("http://{}/repo", listener.local_addr().unwrap());
    let user = "fixture";
    let password = ssh::password();
    let askpass = fixture.dir.join("git-credentials");
    fs::write(&askpass, "#!/bin/sh\ncase $1 in Username*) printf '%s\\n' \"$FIXTURE_USER\";; *) printf '%s\\n' \"$FIXTURE_PASSWORD\";; esac\n").unwrap();
    fs::set_permissions(&askpass, fs::Permissions::from_mode(0o700)).unwrap();
    configure(&fixture, &["init", "-q"]);
    configure(&fixture, &["config", "--local", "credential.helper", ""]);

    for configured in [false, true] {
        if configured {
            configure(
                &fixture,
                &[
                    "config",
                    "--local",
                    "core.askPass",
                    askpass.to_str().unwrap(),
                ],
            );
        }
        for has_terminal in [false, true] {
            let run = |helper| {
                let mut command = git(&fixture);
                command
                    .args(["ls-remote", &url])
                    .env("FIXTURE_USER", user)
                    .env("FIXTURE_PASSWORD", &password);
                if helper {
                    git_helper_env(&mut command, &fixture);
                }
                let stopped = AtomicBool::new(false);
                let (code, output, authenticated) = thread::scope(|scope| {
                    let serving = scope.spawn(|| serve_http(&listener, &stopped, user, &password));
                    let (code, output) = if has_terminal {
                        let mut terminal = Terminal::spawn(&command);
                        if !configured {
                            terminal.answer("Username for ", user);
                            terminal.answer("Password for ", &password);
                        }
                        let (code, output) = terminal.finish();
                        (code as i32, output)
                    } else {
                        ssh::detach(&mut command);
                        let output = Process::spawn(&mut command).output();
                        assert!(output.stdout.is_empty());
                        (output.status.code().unwrap(), output.stderr)
                    };
                    stopped.store(true, Ordering::Release);
                    (code, output, serving.join().unwrap())
                });
                assert_ne!(code, 0);
                assert_eq!(authenticated, configured || has_terminal);
                assert_no_ask(&standin);
                (
                    code,
                    String::from_utf8(output).unwrap().replace("\r\n", "\n"),
                )
            };
            let (baseline_code, baseline) = run(false);
            let (helper_code, actual) = run(true);
            assert_eq!(baseline_code, helper_code);
            if configured {
                assert_eq!(actual, baseline);
            } else {
                let extra = format!(
                    "error: unable to read askpass response from '{}'\n",
                    fixture.helper.display()
                );
                // With a terminal Git reaches both the username and password
                // prompts. It reports one failed helper invocation per prompt.
                let calls = if has_terminal { 2 } else { 1 };
                assert_eq!(actual.matches(&extra).count(), calls);
                assert_eq!(actual.replace(&extra, ""), baseline);
            }
        }
    }
}

fn serve_http(listener: &TcpListener, stopped: &AtomicBool, user: &str, password: &str) -> bool {
    use base64::Engine as _;

    let expected = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut authenticated = false;
    while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
        let mut raw = match listener.accept() {
            Ok((raw, _)) => raw,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(err) => panic!("accept Git HTTP request: {err}"),
        };
        raw.set_nonblocking(false).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut lines = BufReader::new(&raw);
        loop {
            let mut line = String::new();
            if lines.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(value) = line.trim_end().strip_prefix("Authorization: Basic ") {
                authenticated = value == expected;
            }
        }
        let status = if authenticated {
            "403 Forbidden"
        } else {
            "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\""
        };
        write!(
            raw,
            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    }
    authenticated
}

#[test]
fn git_over_ssh_reaches_the_helper_through_ssh() {
    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let listener = ssh::loopback();
    let password = ssh::password();
    let url = format!("ssh://fixture@{}/repo", listener.local_addr().unwrap());
    let mut command = git(&fixture);
    git_helper_env(&mut command, &fixture);
    ssh::detach(&mut command);
    command.args(["ls-remote", &url]).env("GIT_SSH_VARIANT", "ssh").env("GIT_SSH_COMMAND",
        "ssh -F /dev/null -o PreferredAuthentications=password -o IdentityAgent=none -o IdentityFile=none -o UserKnownHostsFile=/dev/null -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=no -o LogLevel=ERROR");
    let git = Process::spawn(&mut command);
    let remote = ssh::password_server(&fixture, &listener, &password);
    let stream = accept(&standin);
    OpenAsk::new(&stream, "fixture@127.0.0.1's password: ", 100).end("answered", Some(&password));
    let output = git.output();
    assert!(String::from_utf8_lossy(&output.stderr).contains(WAITING));
    let output = remote.output();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"accepted\n");
    assert_no_ask(&standin);
}
