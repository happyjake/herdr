use std::io::{BufRead, BufReader};
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::os::unix::net::UnixListener;
use std::process::{Child as ProcessChild, Command, Output, Stdio};

use serde_json::{json, Value};

use super::*;

#[path = "askpass_git.rs"]
mod git;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "askpass_real.rs"]
mod real;
#[path = "askpass_ssh.rs"]
mod ssh;

const WAITING: &str = "herdr: waiting for a person to enter the password (up to 100 seconds)";
const UNAVAILABLE: &str = "herdr: the herdr server could not be asked; no password was given";
const DECLINED: &str = "herdr: the person said no; no password was given";

struct Fixture {
    dir: PathBuf,
    helper: PathBuf,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = unique_test_dir();
        fs::create_dir(&dir).unwrap();
        let fixture = Self {
            helper: dir.join("herdr-askpass"),
            socket: dir.join("pane.sock"),
            dir,
        };
        symlink(env!("CARGO_BIN_EXE_herdr"), &fixture.helper).unwrap();
        fixture
    }

    fn helper(&self, prompt: &str) -> Command {
        let mut command = Command::new(&self.helper);
        isolate(&mut command, &self.dir);
        command
            .arg(prompt)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .stdin(Stdio::null());
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Process(Option<ProcessChild>);

impl Process {
    fn spawn(command: &mut Command) -> Self {
        Self(Some(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }

    fn output(mut self) -> Output {
        let child = self.0.as_mut().unwrap();
        assert!(
            support::wait_until(Duration::from_secs(10), Duration::from_millis(10), || {
                child.try_wait().unwrap().is_some()
            }),
            "process {} remained running",
            child.id()
        );
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

struct Terminal {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    output: Vec<u8>,
}

impl Terminal {
    fn spawn(command: &Command) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                pixel_height: 0,
                pixel_width: 0,
            })
            .unwrap();
        let mut pty = CommandBuilder::new(command.get_program());
        for arg in command.get_args() {
            pty.arg(arg);
        }
        for (key, value) in command.get_envs() {
            if let Some(value) = value {
                pty.env(key, value);
            } else {
                pty.env_remove(key);
            }
        }
        let child = pair.slave.spawn_command(pty).unwrap();
        let reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        Self {
            master: pair.master,
            child,
            reader,
            writer,
            output: Vec::new(),
        }
    }

    fn read(&mut self, deadline: Instant) -> bool {
        let mut fd = libc::pollfd {
            fd: self.master.as_raw_fd().unwrap(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        // SAFETY: `fd` describes the terminal owned by this fixture, and poll
        // reads and writes only that record.
        let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as libc::c_int) };
        assert!(ready > 0, "terminal timed out");
        let mut buffer = [0; 4096];
        match self.reader.read(&mut buffer) {
            Ok(0) => false,
            Ok(count) => {
                self.output.extend_from_slice(&buffer[..count]);
                true
            }
            Err(err) if err.raw_os_error() == Some(libc::EIO) => false,
            Err(err) => panic!("terminal read: {err}"),
        }
    }

    fn answer(&mut self, prompt: &str, answer: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self
            .output
            .windows(prompt.len())
            .any(|bytes| bytes == prompt.as_bytes())
        {
            assert!(self.read(deadline), "terminal closed before it asked");
        }
        writeln!(self.writer, "{answer}").unwrap();
    }

    fn finish(mut self) -> (u32, Vec<u8>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.read(deadline) {}
        assert!(support::wait_until(
            deadline.saturating_duration_since(Instant::now()),
            Duration::from_millis(10),
            || self.child.try_wait().unwrap().is_some()
        ));
        (
            self.child.wait().unwrap().exit_code(),
            std::mem::take(&mut self.output),
        )
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            if child.try_wait().unwrap().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn accept(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                return stream;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("helper did not connect to its pane socket: {err}"),
        }
    }
}

fn read_ask(stream: &UnixStream, prompt: Option<&str>) -> Value {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    let request: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["method"], "password_request.ask");
    assert!(request["id"].as_str().is_some());
    let params = request["params"].as_object().unwrap();
    assert_eq!(params.len(), 1);
    assert!(params["prompt"].is_string());
    if let Some(prompt) = prompt {
        assert_eq!(params["prompt"], prompt);
    }
    request["id"].clone()
}

fn reply(mut stream: &UnixStream, id: &Value, result: Value) {
    writeln!(stream, "{}", json!({"id": id, "result": result})).unwrap();
}

struct OpenAsk<'a> {
    stream: &'a UnixStream,
    id: Value,
    request_id: String,
}

impl<'a> OpenAsk<'a> {
    fn new(stream: &'a UnixStream, prompt: &str, seconds: u64) -> Self {
        use base64::Engine as _;

        let id = read_ask(stream, Some(prompt));
        let mut random = [0; 12];
        getrandom::fill(&mut random).unwrap();
        let request_id = format!(
            "pr_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random)
        );
        reply(
            stream,
            &id,
            json!({"type":"password_request_opened", "request_id":request_id, "seconds":seconds}),
        );
        Self {
            stream,
            id,
            request_id,
        }
    }

    fn end(self, outcome: &str, password: Option<&str>) {
        let mut result = json!({"type":"password_request_ended", "request_id":self.request_id, "outcome":outcome});
        if let Some(password) = password {
            result["password"] = json!(password);
        }
        reply(self.stream, &self.id, result);
    }
}

fn assert_no_ask(listener: &UnixListener) {
    listener.set_nonblocking(true).unwrap();
    assert!(matches!(listener.accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn helper_routes_to_pane_socket_and_writes_only_the_answer() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let marker = format!(
        "{}-\"-\\-🦎",
        unique_test_dir().file_name().unwrap().to_string_lossy()
    );
    let child = Process::spawn(&mut fixture.helper("Password:"));
    let stream = accept(&listener);
    OpenAsk::new(&stream, "Password:", 100).end("answered", Some(&marker));
    drop(stream);
    let output = child.output();
    assert!(output.status.success());
    assert!(output.stdout == format!("{marker}\n").as_bytes());
    assert_eq!(output.stderr, format!("{WAITING}\n").as_bytes());
}

#[test]
fn helper_rejects_a_mismatched_request_or_invalid_password() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let marker = ssh::password();
    for (wrong_id, value) in [
        (true, marker.clone()),
        (false, format!("{marker}\n")),
        (false, "ü".repeat(501)),
    ] {
        let child = Process::spawn(&mut fixture.helper("Password:"));
        let stream = accept(&listener);
        let mut ask = OpenAsk::new(&stream, "Password:", 600);
        if wrong_id {
            ask.request_id.push('A');
        }
        ask.end("answered", Some(&value));
        let output = child.output();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, format!("herdr: waiting for a person to enter the password (up to 10 minutes)\n{UNAVAILABLE}\n").as_bytes());
    }
}

#[test]
fn helper_does_not_fall_back_to_default_socket() {
    let fixture = Fixture::new();
    let app = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    let default = fixture.dir.join(app).join("herdr.sock");
    fs::create_dir(default.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&default).unwrap();
    for missing in [false, true] {
        let mut command = fixture.helper("Password:");
        if missing {
            command.env_remove("HERDR_SOCKET_PATH");
        }
        let output = Process::spawn(&mut command).output();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, format!("{UNAVAILABLE}\n").as_bytes());
        assert_no_ask(&listener);
    }
}

#[test]
fn helper_short_circuits_trust_notices_and_confirmation() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    for prompt in [
        "The authenticity of host example cannot be established.",
        "Warning: the key for example has changed",
        "Please type 'yes' if you trust this key",
        "Accept updated hostkeys? (yes/no): ",
    ] {
        let output = Process::spawn(&mut fixture.helper(prompt)).output();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_no_ask(&listener);
    }
    let notice = "Touch the security key";
    let output = Process::spawn(fixture.helper(notice).env("SSH_ASKPASS_PROMPT", "none")).output();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, format!("{notice}\n").as_bytes());
    let output = Process::spawn(
        fixture
            .helper("Confirm?")
            .env("SSH_ASKPASS_PROMPT", "confirm"),
    )
    .output();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_no_ask(&listener);
}

#[test]
fn helper_refuses_non_pipe_output_but_delivers_notices_without_a_pipe() {
    use std::os::fd::OwnedFd;

    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let path = fixture.dir.join("stdout");
    let notice = "herdr: this helper answers only a program that called it";
    let output = fixture
        .helper("Password:")
        .stdout(fs::File::create(&path).unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stderr, format!("{notice}\n").as_bytes());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);

    let (socket, mut peer) = UnixStream::pair().unwrap();
    for stdout in [
        Stdio::from(OwnedFd::from(socket)),
        Stdio::from(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .unwrap(),
        ),
    ] {
        let output = fixture.helper("Password:").stdout(stdout).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_no_ask(&listener);
        assert_eq!(output.stderr, format!("{notice}\n").as_bytes());
    }
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_height: 0,
            pixel_width: 0,
        })
        .unwrap();
    let tty = fs::OpenOptions::new()
        .write(true)
        .open(pair.master.tty_name().unwrap())
        .unwrap();
    let output = fixture.helper("Password:").stdout(tty).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stderr, format!("{notice}\n").as_bytes());
    let output = fixture
        .helper("Touch the key")
        .env("SSH_ASKPASS_PROMPT", "none")
        .stdout(fs::File::create(&path).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stderr, b"Touch the key\n");
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    assert_no_ask(&listener);
}

struct StopServer(PathBuf);

impl Drop for StopServer {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.0) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = writeln!(
                stream,
                r#"{{"id":"cleanup","method":"server.stop","params":{{}}}}"#
            );
            let _ = BufReader::new(stream).read_line(&mut String::new());
        }
    }
}

#[test]
fn open_pane_keeps_working_askpass_after_replacement_and_relocation() {
    use std::os::unix::fs::MetadataExt as _;

    let fixture = Fixture::new();
    let install = fixture.dir.join("initial-server");
    let replacement = fixture.dir.join("replacement-server");
    let moved = fixture.dir.join("moved-server");
    for executable in [&install, &replacement, &moved] {
        fs::copy(env!("CARGO_BIN_EXE_herdr"), executable).unwrap();
    }
    let bin = fixture.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let fake_ssh = bin.join("ssh");
    let fake_script = if cfg!(target_os = "linux") {
        "#!/bin/sh\nprintf '%s\\n' \"${DISPLAY-unset}\"\n"
    } else {
        "#!/bin/sh\nprintf '%s\\n' \"$1\"\n"
    };
    fs::write(&fake_ssh, fake_script).unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let (server, socket) = isolated_server(&fixture, &install, "ask");
    let _stop = StopServer(socket.clone());
    let pane = create_pane(&socket, &fixture.dir, json!({}));
    let first = read_pane_env(&socket, &pane, &fixture.dir.join("initial-env"));
    let helper = Path::new(&first[0]);
    let call_from_pane = |name: &str| {
        let notice = fixture.dir.join(name);
        let finished = notice.with_extension("ready");
        let (ssh_command, launched, expected) = if cfg!(target_os = "linux") {
            let command_dir = notice.with_extension("command");
            fs::create_dir(&command_dir).unwrap();
            fs::write(
                command_dir.join("argv"),
                serde_json::to_vec(&("ssh", ["launcher probe"])).unwrap(),
            )
            .unwrap();
            let exe = std::env::current_exe().unwrap();
            let quote =
                |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
            let command = format!(
                "unset DISPLAY; set +m; FIXTURE_COMMAND={} {} --ignored --exact askpass::real::exec_pane_command",
                quote(&command_dir),
                quote(&exe),
            );
            (command, command_dir.join("stdout"), "herdr\n")
        } else {
            let launched = notice.with_extension("ssh");
            let command = format!("ssh 'launcher probe' > '{}'", launched.display());
            (command, launched, "launcher probe\n")
        };
        pane_command(
            &socket,
            &pane,
            &format!(
                r#"SSH_ASKPASS_PROMPT=none "$SSH_ASKPASS" 'fixture notice' 2> '{}'; {ssh_command}; : > '{}'"#,
                notice.display(),
                finished.display(),
            ),
        );
        support::wait_for_file(&finished, Duration::from_secs(5));
        assert_eq!(fs::read_to_string(notice).unwrap(), "fixture notice\n");
        assert_eq!(fs::read_to_string(launched).unwrap(), expected);
    };

    let inode = fs::metadata(&replacement).unwrap().ino();
    fs::rename(&replacement, &install).unwrap();
    assert_eq!(fs::metadata(helper).unwrap().ino(), inode);
    call_from_pane("after-replacement");

    api_call(&socket, "server.live_handoff", json!({"import_exe": moved}));
    let old = server.output();
    assert!(old.status.success());
    fs::remove_file(&install).unwrap();
    assert_eq!(
        fs::canonicalize(helper).unwrap(),
        fs::canonicalize(&moved).unwrap()
    );
    wait_for_socket(&socket, Duration::from_secs(5));
    call_from_pane("after-handoff");
    let last = read_pane_env(&socket, &pane, &fixture.dir.join("final-env"));
    assert_eq!(first, last);
}

#[test]
fn helper_reports_each_failure_on_stderr_and_leaves_non_ssh_caller_alive() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    for (outcome, notice) in [
        ("declined", DECLINED),
        ("expired", "herdr: nobody answered; no password was given"),
        (
            "command_ended",
            "herdr: the pane was closed; no password was given",
        ),
        ("server_ended", UNAVAILABLE),
    ] {
        let mut command = Command::new("/bin/sh");
        isolate(&mut command, &fixture.dir);
        let marker = fixture.dir.join(outcome);
        command
            .args(["-c", r#""$1" Password:; test "$?" -eq 1 && : > "$2""#, "sh"])
            .arg(&fixture.helper)
            .arg(&marker)
            .env("HERDR_SOCKET_PATH", &fixture.socket);
        let child = Process::spawn(&mut command);
        let stream = accept(&listener);
        OpenAsk::new(&stream, "Password:", 600).end(outcome, None);
        drop(stream);
        let output = child.output();
        assert!(output.status.success() && marker.is_file());
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            format!(
                "herdr: waiting for a person to enter the password (up to 10 minutes)\n{notice}\n"
            )
            .as_bytes()
        );
        assert_no_ask(&listener);
    }

    for (code, notice) in [
        (
            "password_request_unplaced",
            "herdr: this command belongs to no pane herdr knows, so nobody was asked",
        ),
        ("password_request_busy", UNAVAILABLE),
        ("method_not_found", UNAVAILABLE),
    ] {
        let child = Process::spawn(&mut fixture.helper("Password:"));
        let mut stream = accept(&listener);
        let id = read_ask(&stream, Some("Password:"));
        writeln!(
            stream,
            "{}",
            json!({"id": id, "error": { "code": code, "message": "refused" }})
        )
        .unwrap();
        let output = child.output();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, format!("{notice}\n").as_bytes());
    }
}

#[test]
fn helper_exits_with_caller_despite_an_incomplete_reply() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let pid_file = fixture.dir.join("helper.pid");
    let mut command = Command::new("/bin/sh");
    isolate(&mut command, &fixture.dir);
    command
        .args(["-c", r#""$1" Password: & echo "$!" > "$2"; wait"#, "sh"])
        .arg(&fixture.helper)
        .arg(&pid_file)
        .env("HERDR_SOCKET_PATH", &fixture.socket);
    let mut caller = Process::spawn(&mut command);
    let mut stream = accept(&listener);
    OpenAsk::new(&stream, "Password:", 600);
    stream.write_all(b"{\"id\":").unwrap();
    support::wait_for_file(&pid_file, Duration::from_secs(2));
    let helper: libc::pid_t = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(helper > 1);
    let began = Instant::now();
    caller.0.as_mut().unwrap().kill().unwrap();
    drop(caller);
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let stopped = stream.read(&mut [0]);
    assert!(
        socket_read_reports_close(&stopped),
        "helper outlived its caller with an incomplete reply: {stopped:?}"
    );
    assert!(
        support::wait_until(
            Duration::from_secs(2).saturating_sub(began.elapsed()),
            Duration::from_millis(10),
            || {
                // Signal 0 only checks whether the test's recorded child still exists.
                (unsafe { libc::kill(helper, 0) == -1 })
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
        ),
        "helper survived its caller"
    );
}

fn socket_read_reports_close(read: &io::Result<usize>) -> bool {
    match read {
        Ok(0) => true,
        // A peer closing with unread data can report a reset instead of EOF.
        Err(err) => err.kind() == io::ErrorKind::ConnectionReset,
        Ok(_) => false,
    }
}

fn full_pipe() -> (fs::File, fs::File) {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let mut fds = [-1; 2];
    // SAFETY: pipe writes two descriptors into the array on success.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: this function owns both newly opened descriptors.
    let [reader, mut writer] = fds.map(|fd| unsafe { fs::File::from_raw_fd(fd) });
    let fd = writer.as_raw_fd();
    for pipe_fd in fds {
        // SAFETY: the fixture owns each end of the pipe.
        assert_eq!(
            unsafe { libc::fcntl(pipe_fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    // SAFETY: fd is a valid write end. Restore blocking mode before spawning.
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    loop {
        match writer.write(&[0; 512]) {
            Ok(count) => assert_eq!(count, 512),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("fill pipe: {err}"),
        }
    }
    while matches!(writer.write(&[0]), Ok(1)) {}
    // SAFETY: fd still names the same pipe.
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, 0) }, 0);
    (reader, writer)
}

#[test]
fn helper_exits_with_caller_when_a_password_or_notice_write_is_blocked() {
    for block_stdout in [false, true] {
        let fixture = Fixture::new();
        let listener = UnixListener::bind(&fixture.socket).unwrap();
        let marker = ssh::password();
        let mut command = Command::new("/bin/sh");
        isolate(&mut command, &fixture.dir);
        command
            .args(["-c", r#""$1" Password: & wait"#, "sh"])
            .arg(&fixture.helper)
            .env("HERDR_SOCKET_PATH", &fixture.socket);
        let (mut unread, writer) = full_pipe();
        if block_stdout {
            command.stdout(writer).stderr(Stdio::piped());
        } else {
            command.stdout(Stdio::piped()).stderr(writer);
        }
        let mut caller = Process(Some(command.spawn().unwrap()));
        drop(command);
        let mut stream = accept(&listener);
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        OpenAsk::new(&stream, "Password:", 600).end("answered", Some(&marker));
        if block_stdout {
            let mut notice = String::new();
            BufReader::new(caller.0.as_mut().unwrap().stderr.as_mut().unwrap())
                .read_line(&mut notice)
                .unwrap();
            assert!(notice.contains("waiting for a person"));
        }
        // Give the helper a chance to reach the full pipe before its parent dies.
        thread::sleep(Duration::from_millis(150));
        stream.set_nonblocking(true).unwrap();
        let before_exit = stream.read(&mut [0]);
        stream.set_nonblocking(false).unwrap();
        caller.0.as_mut().unwrap().kill().unwrap();
        drop(caller);
        let stopped = stream.read(&mut [0]);
        // Unblock the helper before an assertion fails against an older build.
        let _ = unread.read(&mut [0; 4096]);
        assert!(
            matches!(&before_exit, Err(err) if err.kind() == io::ErrorKind::WouldBlock),
            "the helper closed its socket while blocked on output: {before_exit:?}"
        );
        assert!(
            socket_read_reports_close(&stopped),
            "helper outlived its caller with a full output pipe: {stopped:?}"
        );
    }
}

fn api_call(socket: &Path, method: &str, params: Value) -> Value {
    let response = unix_request(
        socket,
        &json!({"id":"test", "method":method,"params":params}).to_string(),
    );
    assert!(response.get("error").is_none(), "{response}");
    response["result"].clone()
}

fn create_pane(socket: &Path, cwd: &Path, env: Value) -> String {
    api_call(
        socket,
        "workspace.create",
        json!({"cwd":cwd,"env":env,"focus":true}),
    )["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn pane_command(socket: &Path, pane: &str, text: &str) {
    api_call(
        socket,
        "pane.send_input",
        json!({"pane_id":pane,"text":text,"keys":["Enter"]}),
    );
}

fn read_pane_env(socket: &Path, pane: &str, file: &Path) -> Vec<String> {
    let finished = file.with_extension("ready");
    pane_command(
        socket,
        pane,
        &format!(
            r#"printf '%s\n' "${{SSH_ASKPASS-unset}}" "${{SUDO_ASKPASS-unset}}" "${{DISPLAY-unset}}" "${{GIT_ASKPASS-unset}}" "$HERDR_SOCKET_PATH" "$$" "$PATH" "${{SSH_AUTH_SOCK-unset}}" > '{file}'; : > '{finished}'"#,
            file = file.display(),
            finished = finished.display(),
        ),
    );
    support::wait_for_file(&finished, Duration::from_secs(5));
    fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn session_socket(fixture: &Fixture, session: &str) -> PathBuf {
    fixture
        .dir
        .join(if cfg!(debug_assertions) {
            "herdr-dev"
        } else {
            "herdr"
        })
        .join("sessions")
        .join(session)
        .join("herdr.sock")
}

fn isolated_server(fixture: &Fixture, executable: &Path, session: &str) -> (Process, PathBuf) {
    server_with_env(fixture, executable, session, &[])
}

fn server_with_env(
    fixture: &Fixture,
    executable: &Path,
    session: &str,
    extra: &[(&str, &Path)],
) -> (Process, PathBuf) {
    server_with_config(fixture, executable, session, "", extra)
}

fn server_with_config(
    fixture: &Fixture,
    executable: &Path,
    session: &str,
    config: &str,
    extra: &[(&str, &Path)],
) -> (Process, PathBuf) {
    let socket = session_socket(fixture, session);
    let data = socket.ancestors().nth(3).unwrap();
    fs::create_dir_all(data).unwrap();
    fs::write(
        data.join("config.toml"),
        format!("onboarding = false\n[terminal]\nshell_mode = 'non_login'\n{config}"),
    )
    .unwrap();
    let mut command = Command::new(executable);
    isolate(&mut command, &fixture.dir);
    let bin = fixture.dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    command
        .args(["--session", session, "server"])
        .env("SHELL", "/bin/sh")
        .envs(extra.iter().copied())
        .env("PATH", &bin)
        .env_remove("SSH_AUTH_SOCK");
    let server = Process::spawn(&mut command);
    wait_for_socket(&socket, Duration::from_secs(10));
    (server, socket)
}

#[test]
fn pane_replaces_inherited_herdr_helpers_but_explicit_launch_values_win() {
    let fixture = Fixture::new();
    let other = session_socket(&fixture, "other").with_file_name("herdr-askpass");
    let (_server, socket) = server_with_env(
        &fixture,
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        "ask",
        &[("SSH_ASKPASS", &other), ("SUDO_ASKPASS", &other)],
    );
    let _stop = StopServer(socket.clone());
    let helper = socket.with_file_name("herdr-askpass");
    let pane = create_pane(&socket, &fixture.dir, json!({"SUDO_ASKPASS":other}));
    let values = read_pane_env(&socket, &pane, &fixture.dir.join("env"));
    assert_eq!(
        &values[..2],
        [helper.to_str().unwrap(), other.to_str().unwrap()]
    );
}

#[test]
fn pane_has_no_askpass_defaults_when_helper_location_is_occupied() {
    let fixture = Fixture::new();
    let helper = session_socket(&fixture, "ask").with_file_name("herdr-askpass");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    let marker = ssh::password();
    fs::write(&helper, &marker).unwrap();
    let (_server, socket) =
        isolated_server(&fixture, Path::new(env!("CARGO_BIN_EXE_herdr")), "ask");
    let _stop = StopServer(socket.clone());
    assert!(!fs::symlink_metadata(&helper).unwrap().is_symlink());
    assert!(fs::read_to_string(&helper).unwrap() == marker);
    let pane = create_pane(&socket, &fixture.dir, json!({}));
    let values = read_pane_env(&socket, &pane, &fixture.dir.join("env"));
    assert_eq!(&values[..4], ["unset", "unset", "unset", "unset"]);
    let log = helper.with_file_name("herdr-server.log");
    assert!(support::wait_until(
        Duration::from_secs(2),
        Duration::from_millis(10),
        || {
            fs::read_to_string(&log)
                .is_ok_and(|text| text.contains("could not install the password helper"))
        }
    ));
}

fn isolate(command: &mut Command, dir: &Path) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("HERDR_") {
            command.env_remove(key);
        }
    }
    command
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_STATE_HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("TMPDIR", dir)
        .env_remove("SSH_ASKPASS")
        .env_remove("SSH_ASKPASS_REQUIRE")
        .env_remove("SSH_ASKPASS_PROMPT")
        .env_remove("SUDO_ASKPASS")
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("GIT_ASKPASS")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY");
}

#[test]
fn detached_askpass_launchers_exec_the_command_with_its_arguments_and_streams() {
    let fixture = Fixture::new();
    let first = fixture.dir.join("first");
    let other_session = fixture.dir.join("other");
    let second = other_session.join("launchers");
    let alias = fixture.dir.join("alias");
    let bin = fixture.dir.join("fake commands");
    for path in [&first, &second, &alias, &bin] {
        fs::create_dir_all(path).unwrap();
    }
    // A different session can have a launcher that resolves to another inode.
    symlink("/usr/bin/true", other_session.join("herdr-askpass")).unwrap();
    let path = std::env::join_paths([&first, &first, &second, &alias, &bin]).unwrap();

    for program in ["ssh", "sudo"] {
        for dir in [&first, &second] {
            symlink("../herdr-askpass", dir.join(program)).unwrap();
        }
        symlink(second.join(program), alias.join(program)).unwrap();
        let fake = bin.join(program);
        fs::write(
            &fake,
            "#!/bin/sh\nIFS= read -r line\nprintf '%s\\n' \"$$\" \"$PPID\" \"$DISPLAY\" \"$PATH\" \"$KEEP\" \"$line\" \"$@\"\nprintf 'stderr\\n' >&2\nexit 41\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let input = fixture.dir.join("stdin");
        fs::write(&input, "line from stdin\n").unwrap();

        for (display, expected) in [(None, "herdr"), (Some(""), "herdr"), (Some(":23"), ":23")] {
            let mut cmd = Command::new(first.join(program));
            isolate(&mut cmd, &fixture.dir);
            if let Some(value) = display {
                cmd.env("DISPLAY", value);
            }
            cmd.args(["--fixture", "two words", "", "a*"])
                .env("PATH", &path)
                .env("KEEP", "retained")
                .stdin(fs::File::open(&input).unwrap());
            ssh::detach(&mut cmd);
            let process = Process::spawn(&mut cmd);
            let pid = process.0.as_ref().unwrap().id();
            let output = process.output();
            assert_eq!(output.status.code(), Some(41), "{output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!(
                    "{pid}\n{}\n{expected}\n{}\nretained\nline from stdin\n--fixture\ntwo words\n\na*\n",
                    std::process::id(),
                    path.to_str().unwrap()
                )
            );
            assert_eq!(output.stderr, b"stderr\n");
        }
        let mut missing = Command::new(first.join(program));
        isolate(&mut missing, &fixture.dir);
        missing
            .env("PATH", std::env::join_paths([&first, &second]).unwrap())
            .stdin(Stdio::null());
        ssh::detach(&mut missing);
        let output = Process::spawn(&mut missing).output();
        assert_eq!(output.status.code(), Some(127), "{output:?}");
    }
}

#[test]
fn askpass_launcher_uses_the_controlling_terminal_even_with_redirected_streams() {
    let fixture = Fixture::new();
    let launcher = fixture.dir.join("ssh");
    symlink(&fixture.helper, &launcher).unwrap();
    let bin = fixture.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let fake = bin.join("ssh");
    fs::write(
        &fake,
        "#!/bin/sh\nif [ \"${DISPLAY+set}\" ]; then echo set; else echo unset; fi\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let output = fixture.dir.join("output");
    let mut cmd = Command::new("/bin/sh");
    isolate(&mut cmd, &fixture.dir);
    cmd.args(["-c", r#"exec "$1" </dev/null >"$2" 2>&1"#, "test"])
        .arg(launcher)
        .arg(&output)
        .env("PATH", bin);
    let (status, terminal) = Terminal::spawn(&cmd).finish();
    assert_eq!(status, 0, "{}", String::from_utf8_lossy(&terminal));
    assert_eq!(fs::read_to_string(output).unwrap(), "unset\n");
}

#[test]
fn askpass_launcher_leaves_absolute_paths_and_replaced_search_paths_alone() {
    let fixture = Fixture::new();
    let launcher = fixture.dir.join("ssh");
    symlink(&fixture.helper, &launcher).unwrap();
    let bin = fixture.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let fake = bin.join("ssh");
    fs::write(&fake, "#!/bin/sh\n[ -n \"$DISPLAY\" ] || exit 42\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let mut via_path = Command::new("/bin/sh");
    via_path
        .args(["-c", r#"PATH="$1"; exec ssh"#, "test"])
        .arg(&bin);
    for (mut cmd, status) in [
        (Command::new(launcher), 0),
        (Command::new(fake), 42),
        (via_path, 42),
    ] {
        isolate(&mut cmd, &fixture.dir);
        cmd.env("PATH", std::env::join_paths([&fixture.dir, &bin]).unwrap())
            .stdin(Stdio::null());
        ssh::detach(&mut cmd);
        let output = Process::spawn(&mut cmd).output();
        assert_eq!(output.status.code(), Some(status), "{output:?}");
    }
}

#[test]
fn askpass_launcher_preserves_signal_exit_status() {
    use std::os::unix::process::ExitStatusExt as _;

    let fixture = Fixture::new();
    let launcher = fixture.dir.join("ssh");
    symlink(&fixture.helper, &launcher).unwrap();
    let bin = fixture.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let fake = bin.join("ssh");
    fs::write(&fake, "#!/bin/sh\nkill -TERM \"$$\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(launcher);
    isolate(&mut cmd, &fixture.dir);
    cmd.env("PATH", bin).stdin(Stdio::null());
    ssh::detach(&mut cmd);
    let output = Process::spawn(&mut cmd).output();
    assert_eq!(output.status.signal(), Some(libc::SIGTERM), "{output:?}");
}

#[test]
fn named_pane_exports_helper_and_preserves_launch_overrides() {
    let fixture = Fixture::new();
    let (_server, socket) = server_with_env(
        &fixture,
        Path::new(env!("CARGO_BIN_EXE_herdr")),
        "ask",
        &[("SSH_AUTH_SOCK", &fixture.dir.join("agent.sock"))],
    );
    let pane = create_pane(&socket, &fixture.dir, json!({}));
    let actual = read_pane_env(&socket, &pane, &fixture.dir.join("defaults"));
    let helper = socket.with_file_name("herdr-askpass");
    let linux = cfg!(target_os = "linux");
    let launcher_dir = socket.with_file_name("askpass-bin");
    assert_eq!(
        &actual[..5],
        [
            helper.to_str().unwrap(),
            helper.to_str().unwrap(),
            if linux { "unset" } else { "herdr" },
            "unset",
            socket.to_str().unwrap()
        ]
    );
    assert!(helper.is_file());
    let bin = fixture.dir.join("bin");
    let expected = |tail: &Path| {
        if linux {
            std::env::join_paths([&launcher_dir, tail]).unwrap()
        } else {
            tail.as_os_str().to_owned()
        }
    };
    assert_eq!(OsStr::new(&actual[6]), expected(&bin));
    assert_eq!(actual[7], "unset");
    assert_eq!(launcher_dir.join("ssh").is_file(), linux);
    assert_eq!(launcher_dir.join("sudo").is_file(), linux);

    let explicit_path = fixture.dir.join("explicit bin");
    let pane = create_pane(
        &socket,
        &fixture.dir,
        json!({
            "SSH_ASKPASS":"provided-ssh", "SUDO_ASKPASS":"", "DISPLAY":"provided-display", "GIT_ASKPASS":"provided-git",
            "PATH":explicit_path,
        }),
    );
    let actual = read_pane_env(&socket, &pane, &fixture.dir.join("overrides"));
    assert_eq!(
        &actual[..4],
        ["provided-ssh", "", "provided-display", "provided-git"]
    );
    assert_eq!(OsStr::new(&actual[6]), expected(&explicit_path));
    api_call(&socket, "server.stop", json!({}));
}
