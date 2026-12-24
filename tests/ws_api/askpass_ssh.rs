use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt as _;

use super::*;

pub(super) fn loopback() -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

pub(super) fn incoming(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("SSH did not connect to loopback: {err}"),
        }
    }
}

pub(super) fn password_server(
    fixture: &Fixture,
    listener: &TcpListener,
    password: &str,
) -> Process {
    let mut node = Command::new("node");
    isolate(&mut node, &fixture.dir);
    node.arg(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/ws_api/askpass_password_server.mjs"
    ))
    .env("FIXTURE_PASSWORD", password)
    .stdin(Stdio::from(OwnedFd::from(incoming(listener))));
    Process::spawn(&mut node)
}

pub(super) fn passphrase_server(
    fixture: &Fixture,
    listener: &TcpListener,
    host: &Path,
    authorized: &Path,
) -> Process {
    let connection = incoming(listener);
    let mut command = Command::new("/usr/sbin/sshd");
    isolate(&mut command, &fixture.dir);
    command
        .args(["-i", "-E"])
        .arg(fixture.dir.join("sshd.log"))
        .args(["-f", "/dev/null", "-h"])
        .arg(host)
        .args([
            "-o",
            "StrictModes=no",
            "-o",
            "UsePAM=no",
            "-o",
            "PasswordAuthentication=no",
            "-o",
            "KbdInteractiveAuthentication=no",
            "-o",
            "LogLevel=VERBOSE",
            "-o",
        ])
        .arg(format!("AuthorizedKeysFile={}", authorized.display()))
        .stdin(Stdio::from(OwnedFd::from(connection.try_clone().unwrap())))
        .stdout(Stdio::from(OwnedFd::from(connection)))
        .stderr(Stdio::piped());
    Process(Some(command.spawn().unwrap()))
}

pub(super) fn keygen(fixture: &Fixture, path: &Path, passphrase: &str) {
    let mut command = Command::new("ssh-keygen");
    isolate(&mut command, &fixture.dir);
    let output = Process::spawn(
        command
            .args(["-q", "-t", "ed25519", "-N", passphrase, "-f"])
            .arg(path),
    )
    .output();
    assert!(output.status.success(), "could not make fixture key");
}

pub(super) fn ssh_options(listener: &TcpListener) -> Vec<String> {
    [
        "-F",
        "/dev/null",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "GlobalKnownHostsFile=/dev/null",
        "-o",
        "IdentityAgent=none",
        "-o",
        "IdentityFile=none",
        "-o",
        "ConnectTimeout=5",
        "-p",
    ]
    .map(str::to_owned)
    .into_iter()
    .chain([listener.local_addr().unwrap().port().to_string()])
    .collect()
}

pub(super) fn password_options() -> [&'static str; 6] {
    [
        "-o",
        "PreferredAuthentications=password",
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "LogLevel=ERROR",
    ]
}

fn ssh_client(fixture: &Fixture, listener: &TcpListener, helper: bool) -> Command {
    let mut command = Command::new("ssh");
    isolate(&mut command, &fixture.dir);
    command.args(ssh_options(listener)).stdin(Stdio::null());
    if helper {
        command
            .env("SSH_ASKPASS", &fixture.helper)
            .env("DISPLAY", "herdr")
            .env("HERDR_SOCKET_PATH", &fixture.socket);
    }
    detach(&mut command);
    command
}

pub(super) fn detach(command: &mut Command) {
    // SAFETY: the child calls only setsid before exec, giving the command no
    // controlling terminal even if the test runner was started in one.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

pub(super) fn password() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).unwrap();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn ssh_without_terminal_gets_a_password_via_the_helper() {
    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let tcp = loopback();
    let password = password();
    let ssh = Process::spawn(
        ssh_client(&fixture, &tcp, true)
            .args(password_options())
            .args(["fixture@127.0.0.1", "true"]),
    );
    let ssh_pid = ssh.0.as_ref().unwrap().id();
    let server = password_server(&fixture, &tcp, &password);
    let stream = accept(&standin);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert_socket_peer_is_child_of(&stream, ssh_pid);
    OpenAsk::new(&stream, "fixture@127.0.0.1's password: ", 100).end("answered", Some(&password));
    let output = ssh.output();
    let remote = server.output();
    assert!(
        output.status.success(),
        "SSH: {}; fixture: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&remote.stderr)
    );
    assert_eq!(output.stdout, b"logged in\n");
    assert_eq!(output.stderr, format!("{WAITING}\n").as_bytes());
    assert!(remote.status.success());
    assert_eq!(remote.stdout, b"accepted\n");
    assert_no_ask(&standin);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn assert_socket_peer_is_child_of(stream: &UnixStream, caller: u32) {
    use std::os::fd::AsRawFd as _;

    #[cfg(target_os = "macos")]
    let (level, option, mut value) = (libc::SOL_LOCAL, libc::LOCAL_PEERPID, 0 as libc::pid_t);
    #[cfg(target_os = "linux")]
    let (level, option, mut value) = (libc::SOL_SOCKET, libc::SO_PEERCRED, unsafe {
        std::mem::zeroed::<libc::ucred>()
    });
    let mut size = std::mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: the stream owns the socket and the kernel writes the peer data
    // into the correctly sized value for the socket option.
    assert_eq!(
        unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                level,
                option,
                (&mut value as *mut _ as *mut libc::c_void).cast(),
                &mut size,
            )
        },
        0
    );
    #[cfg(target_os = "linux")]
    let value = value.pid;
    let output = Command::new("ps")
        .args(["-o", "ppid=", "-p", &value.to_string()])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap(),
        caller
    );
}

#[test]
fn declining_real_ssh_terminates_it_before_it_sends_a_password() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let tcp = loopback();
    let ssh = Process::spawn(
        ssh_client(&fixture, &tcp, true)
            .args(password_options())
            .args(["fixture@127.0.0.1", "true"]),
    );
    let server = password_server(&fixture, &tcp, &password());
    let stream = accept(&standin);
    OpenAsk::new(&stream, "fixture@127.0.0.1's password: ", 100).end("declined", None);
    let output = ssh.output();
    let remote = server.output();
    assert!(!output.status.success() && output.stdout.is_empty());
    assert_eq!(output.stderr, format!("{WAITING}\n{DECLINED}\n").as_bytes());
    assert!(
        remote.status.success(),
        "fixture: {}",
        String::from_utf8_lossy(&remote.stderr)
    );
    assert!(
        remote.stdout.is_empty(),
        "the remote server saw a password attempt"
    );
    assert_no_ask(&standin);

    // A helper that just returns failure lets OpenSSH retry with empty
    // passwords. Exercise the same remote's attempt counter with that case.
    let control = fixture.dir.join("decline-without-terminating");
    fs::write(&control, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
    let tcp = loopback();
    let ssh = Process::spawn(
        ssh_client(&fixture, &tcp, true)
            .env("SSH_ASKPASS", &control)
            .args(password_options())
            .args(["fixture@127.0.0.1", "true"]),
    );
    let server = password_server(&fixture, &tcp, &password());
    assert!(!ssh.output().status.success());
    let remote = server.output();
    assert!(
        remote.status.success(),
        "fixture: {}",
        String::from_utf8_lossy(&remote.stderr)
    );
    assert_eq!(remote.stdout, b"rejected\nrejected\nrejected\n");
}

#[test]
fn ssh_with_a_terminal_reads_password_there() {
    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let tcp = loopback();
    let password = password();
    let mut command = ssh_client(&fixture, &tcp, true);
    command
        .args(password_options())
        .args(["fixture@127.0.0.1", "true"]);
    let mut terminal = Terminal::spawn(&command);
    let server = password_server(&fixture, &tcp, &password);
    terminal.answer("fixture@127.0.0.1's password: ", &password);
    let (status, output) = terminal.finish();
    assert_eq!(status, 0);
    assert!(String::from_utf8_lossy(&output).contains("logged in"));
    let remote = server.output();
    assert!(remote.status.success());
    assert_eq!(remote.stdout, b"accepted\n");
    assert_no_ask(&standin);
}

#[test]
fn ssh_without_terminal_unlocks_a_key_via_the_helper() {
    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let tcp = loopback();
    let passphrase = password();
    let key = fixture.dir.join("identity");
    let host = fixture.dir.join("host");
    keygen(&fixture, &key, &passphrase);
    keygen(&fixture, &host, "");
    let user = Command::new("id").arg("-un").output().unwrap();
    assert!(user.status.success());
    let destination = format!(
        "{}@127.0.0.1",
        String::from_utf8(user.stdout).unwrap().trim()
    );
    let mut ssh = Process::spawn(
        ssh_client(&fixture, &tcp, true)
            .args([
                "-o",
                "PreferredAuthentications=publickey",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "IdentitiesOnly=yes",
                "-i",
            ])
            .arg(&key)
            .args(["-N", &destination]),
    );
    let server = passphrase_server(&fixture, &tcp, &host, &key.with_extension("pub"));
    let stream = accept(&standin);
    OpenAsk::new(
        &stream,
        &format!("Enter passphrase for key '{}': ", key.display()),
        100,
    )
    .end("answered", Some(&passphrase));
    let log_path = fixture.dir.join("sshd.log");
    assert!(
        support::wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
            fs::read_to_string(&log_path).is_ok_and(|log| log.contains("Accepted publickey for "))
        }),
        "sshd never authenticated the key"
    );
    // Authentication is enough to prove the key was unlocked. No remote
    // session is opened, so sshd never starts the account's shell.
    ssh.0.as_mut().unwrap().kill().unwrap();
    let output = ssh.output();
    let _ = server.output();
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, format!("{WAITING}\n").as_bytes());
    assert_no_ask(&standin);
}

#[test]
fn real_ssh_unknown_host_has_the_same_output_with_the_helper() {
    let fixture = Fixture::new();
    let standin = UnixListener::bind(&fixture.socket).unwrap();
    let tcp = loopback();
    let host = fixture.dir.join("host");
    keygen(&fixture, &host, "");
    let run = |helper| {
        let ssh = Process::spawn(ssh_client(&fixture, &tcp, helper).args([
            "-o",
            "StrictHostKeyChecking=ask",
            "fixture@127.0.0.1",
            "true",
        ]));
        let server = passphrase_server(&fixture, &tcp, &host, &host.with_extension("pub"));
        let output = ssh.output();
        let _ = server.output();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Host key verification failed."),
            "SSH: {}; sshd: {}",
            String::from_utf8_lossy(&output.stderr),
            fs::read_to_string(fixture.dir.join("sshd.log")).unwrap_or_default()
        );
        assert_no_ask(&standin);
        output
    };
    let before = run(false);
    let after = run(true);
    assert_eq!(before.stdout, after.stdout);
    assert_eq!(before.stderr, after.stderr);
}
