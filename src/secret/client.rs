//! Asks the server for a value and waits for a person to give it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::schema::{
    PasswordRequestAskParams, PasswordRequestRunParams, PasswordRequestSaveParams,
    PasswordRequestSecretParams, PasswordRequestSignInClaim, PasswordRequestSignInParams,
    SignInKind,
};
use crate::askpass::{
    open_password_request, open_request, request_password, Call, PasswordRequest,
};
use crate::password_request::Password;

pub(crate) use crate::api::schema::SecretKind as Kind;
pub(crate) use crate::askpass::Failure;

pub(crate) struct Ask<'a> {
    pub(crate) kind: Kind,
    pub(crate) name: &'a str,
    pub(crate) purpose: Option<&'a str>,
    pub(crate) step: Option<(u8, u8)>,
    pub(crate) target: Target<'a>,
}

pub(crate) enum Target<'a> {
    Run {
        path: &'a Path,
        argv: &'a [OsString],
        cwd: &'a Path,
    },
    Save {
        file: &'a Path,
        project: &'a Path,
        replaces: bool,
        creates: bool,
    },
}

pub(crate) fn ask(ask: &Ask<'_>) -> Result<Password, Failure> {
    let socket = std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR).ok_or(Failure::Unavailable)?;
    let socket = Path::new(&socket);
    require_capability(socket, "secret_requests")?;
    let params = ask.params()?;
    let steps = ask
        .step
        .map_or_else(String::new, |(step, steps)| format!(" ({step} of {steps})"));
    request_password(
        &Call::start(None)?,
        socket,
        &params,
        |limit| {
            format!(
                "herdr: waiting for a person to enter {}{steps} (up to {limit})",
                ask.name
            )
        },
        Ok,
    )
}

pub(super) fn sign_in_socket() -> Result<PathBuf, Failure> {
    let socket = std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR).ok_or(Failure::Unavailable)?;
    let socket = PathBuf::from(socket);
    require_capability(&socket, "sign_in_requests")?;
    Ok(socket)
}

pub(super) fn open_sign_in<'a>(
    call: &'a Call,
    socket: &Path,
    purpose: Option<&str>,
    sign_in: PasswordRequestSignInParams,
) -> Result<PasswordRequest<'a>, Failure> {
    let params = PasswordRequestAskParams {
        prompt: String::new(),
        secret: Some(PasswordRequestSignInClaim {
            kind: SignInKind::SignIn,
            purpose: purpose.map(str::to_owned),
            sign_in,
        }),
    };
    open_password_request(call, socket, &params)
}

fn require_capability(socket: &Path, capability: &str) -> Result<(), Failure> {
    #[derive(Deserialize)]
    struct Pong {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        capabilities: Value,
    }

    let call = Call::start(None)?;
    let pong: Pong =
        open_request(&call, socket, "ping", &json!({}))?.reply(&call, Failure::Unavailable)?;
    if pong.kind != "pong" {
        return Err(Failure::Unavailable);
    }
    if pong.capabilities[capability] != true {
        return Err(Failure::OldServer);
    }
    Ok(())
}

impl Ask<'_> {
    fn params(&self) -> Result<PasswordRequestAskParams, Failure> {
        let encode = |path: &Path| path.to_str().map(str::to_owned).ok_or(Failure::Unavailable);
        let (run, save) = match self.target {
            Target::Run { path, argv, cwd } => (
                Some(PasswordRequestRunParams {
                    path: encode(path)?,
                    argv: argv
                        .iter()
                        .map(|arg| arg.to_str().map(str::to_owned).ok_or(Failure::Unavailable))
                        .collect::<Result<_, _>>()?,
                    cwd: encode(cwd)?,
                }),
                None,
            ),
            Target::Save {
                file,
                project,
                replaces,
                creates,
            } => (
                None,
                Some(PasswordRequestSaveParams {
                    file: encode(file)?,
                    project: encode(project)?,
                    replaces,
                    creates,
                }),
            ),
        };
        Ok(PasswordRequestAskParams {
            prompt: String::new(),
            secret: Some(PasswordRequestSecretParams {
                kind: self.kind,
                name: self.name.into(),
                purpose: self.purpose.map(str::to_owned),
                step: self.step.map(|(step, _)| step),
                steps: self.step.map(|(_, steps)| steps),
                run,
                save,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::time::{Duration, Instant};

    struct Socket {
        path: PathBuf,
        listener: UnixListener,
    }

    impl Socket {
        fn new() -> Self {
            let mut random = [0; 8];
            getrandom::fill(&mut random).unwrap();
            let path =
                std::env::temp_dir().join(format!("herdr-ask-{:x}", u64::from_ne_bytes(random)));
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            Self { path, listener }
        }

        fn child(&self, mode: &str) -> Command {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--ignored",
                    "--exact",
                    "secret::client::tests::ask_child",
                    "--nocapture",
                ])
                .env(crate::api::SOCKET_PATH_ENV_VAR, &self.path)
                .env("HERDR_TEST_SECRET_MODE", mode);
            command
        }

        fn request(&self) -> (UnixStream, Value) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (stream, _) = loop {
                match self.listener.accept() {
                    Ok(accepted) => break accepted,
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("could not accept a client request: {err}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            (stream, serde_json::from_str(&line).unwrap())
        }

        fn pong(&self, supported: bool) {
            let (mut stream, request) = self.request();
            assert_eq!(
                request["method"], "ping",
                "the probe must precede any request"
            );
            let capabilities = if supported {
                json!({"live_handoff": true, "password_requests": true, "secret_requests": true})
            } else {
                json!({"live_handoff": true, "password_requests": true})
            };
            writeln!(stream, "{}", json!({
                "id": request["id"], "result": {
                    "type": "pong", "version": "1.0.0", "protocol": 1, "capabilities": capabilities,
                }
            })).unwrap();
        }

        fn answer(&self, mut stream: UnixStream, request: &Value) {
            let id = &request["id"];
            let opened = json!({"id": id, "result": {
                "type": "password_request_opened", "request_id": "pr_fixture", "seconds": 600,
            }});
            let ended = json!({"id": id, "result": {
                "type": "password_request_ended", "request_id": "pr_fixture",
                "outcome": "answered", "password": marker(&self.path),
            }});
            writeln!(stream, "{opened}\n{ended}").unwrap();
        }
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn check_child(output: Output, message: &str) {
        assert!(
            output.status.success(),
            "client child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stderr), message);
    }

    #[test]
    fn old_server_is_detected_before_asking() {
        let socket = Socket::new();
        std::thread::scope(|scope| {
            let child = scope.spawn(|| socket.child("old").output().unwrap());
            socket.pong(false);
            check_child(child.join().unwrap(), "");
            assert!(
                matches!(socket.listener.accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
            );
        });
    }

    #[test]
    fn held_request_polls_split_replies_and_reports_each_end() {
        use crate::askpass::{open_password_request, RequestEnd};

        for outcome in [
            "answered",
            "declined",
            "expired",
            "command_ended",
            "server_ended",
        ] {
            let socket = Socket::new();
            std::thread::scope(|scope| {
                let (advance, gate) = std::sync::mpsc::channel();
                let (ready, ready_to_poll) = std::sync::mpsc::channel();
                let fixture = &socket;
                scope.spawn(move || {
                    let (mut stream, request) = fixture.request();
                    assert_eq!(request["method"], "password_request.ask");
                    let id = &request["id"];
                    writeln!(stream, "{}", json!({"id": id, "result": {
                        "type": "password_request_opened", "request_id": "pr_fixture", "seconds": 600,
                    }})).unwrap();

                    let mut result = json!({
                        "type": "password_request_ended", "request_id": "pr_fixture", "outcome": outcome,
                    });
                    if outcome == "answered" {
                        result["password"] = json!(marker(&fixture.path));
                    }
                    let line = format!("{}\n", json!({"id": id, "result": result}));
                    let (prefix, suffix) = line.as_bytes().split_at(line.len() / 2);
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                    stream.write_all(prefix).unwrap();
                    ready.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                    stream.write_all(suffix).unwrap();
                });

                let call = Call::start(None).unwrap();
                let params: PasswordRequestAskParams = PasswordRequestAskParams {
                    prompt: "fixture".into(),
                    secret: None,
                };
                let mut request = open_password_request(&call, &socket.path, &params).unwrap();
                assert!(request.poll().unwrap().is_none());
                request.assert_nonblocking();
                advance.send(()).unwrap();
                ready_to_poll.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(request.poll().unwrap().is_none());
                advance.send(()).unwrap();

                let deadline = Instant::now() + Duration::from_secs(5);
                let end = loop {
                    if let Some(end) = request.poll().unwrap() {
                        break end;
                    }
                    assert!(Instant::now() < deadline, "missing {outcome} reply");
                    std::thread::sleep(Duration::from_millis(5));
                };
                match (outcome, end) {
                    ("answered", RequestEnd::Answered(value)) => {
                        assert!(value.bytes() == marker(&socket.path).as_bytes());
                    }
                    ("declined", RequestEnd::Declined)
                    | ("expired", RequestEnd::Expired)
                    | ("command_ended", RequestEnd::PaneClosed)
                    | ("server_ended", RequestEnd::ServerEnded) => {}
                    _ => panic!("unexpected end for {outcome}"),
                }
            });
        }
    }

    #[test]
    fn dropping_an_open_request_closes_the_held_connection() {
        use crate::askpass::open_password_request;
        let socket = Socket::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut stream, request) = socket.request();
                writeln!(stream, "{}", json!({"id": request["id"], "result": {
                    "type": "password_request_opened", "request_id": "pr_fixture", "seconds": 600,
                }})).unwrap();
                assert_eq!(std::io::Read::read(&mut stream, &mut [0]).unwrap(), 0);
            });
            let call = Call::start(None).unwrap();
            let params: PasswordRequestAskParams = PasswordRequestAskParams {
                prompt: "fixture".into(),
                secret: None,
            };
            drop(open_password_request(&call, &socket.path, &params).unwrap());
        });
    }

    #[test]
    fn answer_is_returned_from_the_held_connection() {
        for (mode, claim, waiting_for) in [
            (
                "run",
                json!({
                    "kind": "code", "name": "APP_CODE", "purpose": "sign in", "step": 1, "steps": 2,
                    "run": {"path": "/usr/bin/true", "argv": ["true", "two words"], "cwd": "/"}
                }),
                "APP_CODE (1 of 2)",
            ),
            (
                "save",
                json!({
                    "kind": "key", "name": "APP_KEY", "purpose": "sign in",
                    "save": {"file": "/project/.env", "project": "/project", "replaces": false, "creates": true}
                }),
                "APP_KEY",
            ),
        ] {
            let socket = Socket::new();
            std::thread::scope(|scope| {
                let child = scope.spawn(|| socket.child(mode).output().unwrap());
                socket.pong(true);
                let (stream, request) = socket.request();
                assert_eq!(request["method"], "password_request.ask");
                assert_eq!(request["params"], json!({"prompt": "", "secret": claim}));
                socket.answer(stream, &request);
                let output = child.join().unwrap();
                assert!(!String::from_utf8_lossy(&output.stdout).contains(&marker(&socket.path)));
                check_child(
                    output,
                    &format!(
                        "herdr: waiting for a person to enter {waiting_for} (up to 10 minutes)\n"
                    ),
                );
            });
        }
    }

    #[test]
    fn answer_is_returned_when_stderr_cannot_accept_the_notice() {
        let socket = Socket::new();
        let output = std::thread::scope(|scope| {
            let (reader, mut writer) = io::pipe().unwrap();
            let fd = writer.as_raw_fd();
            // SAFETY: fd is the write descriptor of a private pipe.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(flags >= 0);
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
                0
            );
            for bytes in [&[0; 512][..], &[0][..]] {
                loop {
                    match writer.write(bytes) {
                        Ok(count) => assert_eq!(count, bytes.len()),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) => panic!("fill stderr pipe: {error}"),
                    }
                }
            }
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
            let monitor = writer.try_clone().unwrap();
            // Filling a pipe can set kernel-maintained status bits on macOS.
            let filled_flags = unsafe { libc::fcntl(monitor.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(filled_flags & libc::O_NONBLOCK, 0);
            let (done, finished) = std::sync::mpsc::sync_channel(1);
            let fixture = &socket;
            scope.spawn(move || {
                let output = fixture.child("run").stderr(writer).output().unwrap();
                let _ = done.send(output);
            });
            socket.pong(true);
            let (stream, request) = socket.request();
            assert_eq!(request["method"], "password_request.ask");
            socket.answer(stream, &request);
            let output = finished.recv_timeout(Duration::from_secs(2));
            let restored = unsafe { libc::fcntl(monitor.as_raw_fd(), libc::F_GETFL) };
            // Release a blocked child before joining it if the notice regresses.
            drop(reader);
            let output = output.expect("client blocked on an undrained stderr");
            assert_eq!(restored, filled_flags);
            output
        });
        check_child(output, "");
    }

    fn marker(socket: &Path) -> String {
        format!(
            "fixture-{}-é-\"-\\",
            socket.file_name().unwrap().to_string_lossy()
        )
    }

    #[test]
    #[ignore = "run with a private Unix socket"]
    fn ask_child() {
        let mode = std::env::var("HERDR_TEST_SECRET_MODE").unwrap();
        let run = mode == "run";
        let argv = ["true".into(), "two words".into()];
        let result = ask(&Ask {
            kind: if run { Kind::Code } else { Kind::Key },
            name: if run { "APP_CODE" } else { "APP_KEY" },
            purpose: Some("sign in"),
            step: run.then_some((1, 2)),
            target: if !run {
                Target::Save {
                    file: Path::new("/project/.env"),
                    project: Path::new("/project"),
                    replaces: false,
                    creates: true,
                }
            } else {
                Target::Run {
                    path: Path::new("/usr/bin/true"),
                    argv: &argv,
                    cwd: Path::new("/"),
                }
            },
        });
        if mode == "old" {
            assert!(matches!(result, Err(Failure::OldServer)));
        } else {
            let value = result.unwrap_or_else(|failure| panic!("ask failed: {failure:?}"));
            let socket = std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR).unwrap();
            assert!(value.bytes() == marker(Path::new(&socket)).as_bytes());
        }
    }
}
