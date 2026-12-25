use super::password_request::*;
use crate::password_request::requester::judge;
use crate::platform::password_request_ancestry;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

struct TestChild(Child);

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // Keep the directory short enough for a Unix socket address.
        let mut name = *b"/tmp/requester.XXXXXX\0";
        // SAFETY: mkdtemp replaces six Xs in a writable C string.
        let path = unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) };
        assert!(!path.is_null());
        Self(PathBuf::from(
            std::str::from_utf8(&name[..name.len() - 1]).unwrap(),
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reads_live_process_words_and_excludes_uncollected_exits() {
    let mut child = TestChild(
        Command::new("/bin/sh")
            .args([
                "-c",
                "printf 'ready\\n'; read -r line",
                "display",
                "",
                "two words",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let identity = ProcessIdentity::read(pid).unwrap();
    let (caller, facts) = read_requester_facts(identity, None, None).unwrap();
    assert_eq!(identity.pid, pid);
    assert_eq!(identity, caller);
    assert_eq!(parent(pid), Some(std::process::id()));
    assert_eq!(password_request_ancestry(pid).unwrap(), [pid]);
    let Some(CommandLine::Words(words)) = facts.command else {
        panic!("expected exact arguments");
    };
    assert_eq!(words[3..], ["display", "", "two words"]);

    drop(child.0.stdin.take());
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
    // SAFETY: Wait only for our child and leave the process for Child::wait.
    assert_eq!(
        unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        },
        0
    );
    assert_eq!(ProcessIdentity::read(pid), None);
    assert!(read_requester_facts(identity, None, None).is_none());
}

#[test]
fn an_empty_first_word_does_not_shift_the_command_line() {
    use std::os::unix::process::CommandExt as _;

    let child = TestChild(
        Command::new("/bin/sleep")
            .arg0("")
            .arg("30")
            .spawn()
            .unwrap(),
    );
    let identity = ProcessIdentity::read(child.0.id()).unwrap();
    let (_, facts) = read_requester_facts(identity, None, None).unwrap();
    let Some(CommandLine::Words(words)) = facts.command else {
        panic!("expected exact arguments");
    };
    assert_eq!(words, ["", "30"]);
}

#[test]
fn a_command_word_with_invalid_utf8_makes_the_command_unreadable() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};

    let mut child = TestChild(
        Command::new("/bin/sh")
            .args(["-c", "printf 'ready\\n'; read -r line", "display"])
            .arg(OsString::from_vec(vec![b'a', 0xff, b'b']))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let identity = ProcessIdentity::read(child.0.id()).unwrap();
    let (_, facts) = read_requester_facts(identity, None, None).unwrap();
    assert!(facts.command.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn a_linux_short_name_cut_inside_a_character_does_not_break_ancestry() {
    let mut child = TestChild(
        Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > /proc/self/comm && printf 'ready\\n'; read -r line",
                "display",
                "abcdefghijklmn界",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut ready = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    let pid = child.0.id();
    for entry in ["stat", "status"] {
        let bytes = fs::read(format!("/proc/{pid}/{entry}")).unwrap();
        assert!(
            std::str::from_utf8(&bytes).is_err(),
            "{entry} must contain the cut name"
        );
    }
    let identity = ProcessIdentity::read(pid).expect("the requester is still live");
    let (caller, facts) = read_requester_facts(identity, None, None).unwrap();
    assert_eq!(caller, identity);
    assert_eq!(facts.name, "abcdefghijklmn\u{fffd}");
    assert_eq!(parent(pid), Some(std::process::id()));
    assert_eq!(password_request_ancestry(pid).unwrap(), [pid]);
}

#[test]
fn direct_socket_peer_is_the_requester() {
    use interprocess::local_socket::traits::Listener as _;

    let path = std::env::temp_dir().join(format!("requester-peer-{}.sock", std::process::id()));
    let listener = crate::ipc::bind_local_listener(&path).unwrap();
    let _client = crate::ipc::connect_local_stream(&path).unwrap();
    let server = listener.accept().unwrap();
    fs::remove_file(path).unwrap();
    let peer = crate::ipc::local_stream_peer_pid(&server)
        .and_then(ProcessIdentity::read)
        .unwrap();
    let (caller, facts) = read_requester_facts(peer, None, None).unwrap();
    assert_eq!(caller.pid, std::process::id());
    let (judged, _, _) = judge(&facts, "Password:");
    assert_eq!(judged.unknown, ["caller"]);
    let test_exe = std::env::current_exe().unwrap();
    assert_eq!(
        judged.requester.program,
        test_exe.file_name().unwrap().to_string_lossy()
    );
    assert!(judged.command.is_some());
}

#[test]
fn ssh_mark_is_cached_per_executable_file() {
    let dir = Scratch::new();
    let path = dir.0.join("ssh");
    fs::write(&path, b"before\0(%s@%s) %s\0after").unwrap();
    let old_file = Executable::new(path.clone(), path.clone());
    assert!(cached_ssh_mark(&old_file));
    let replacement = dir.0.join("replacement");
    fs::write(&replacement, b"before\0%s@%s's password: \0after").unwrap();
    fs::rename(replacement, &path).unwrap();
    let new_file = Executable::new(path.clone(), path);
    assert!(!cached_ssh_mark(&new_file));
    // The old identity's read path now points to the replacement bytes.
    assert!(cached_ssh_mark(&old_file));
}

#[test]
fn a_failed_ssh_mark_read_is_retried_for_the_same_file() {
    use std::os::unix::fs::symlink;

    let dir = Scratch::new();
    let path = dir.0.join("ssh");
    let alias = dir.0.join("alias");
    fs::write(&path, b"(%s@%s) %s\0").unwrap();
    symlink(&path, &alias).unwrap();
    let executable = Executable::new(path.clone(), alias.clone());
    fs::remove_file(&alias).unwrap();
    assert!(!cached_ssh_mark(&executable));
    symlink(&path, &alias).unwrap();
    assert!(cached_ssh_mark(&executable));
}

#[test]
fn linux_sudo_without_an_executable_requires_a_root_sudo_and_a_nonroot_parent() {
    use std::io::ErrorKind::{NotFound, PermissionDenied};

    for (name, uid, parent_uid, executable_error, expected) in [
        ("sudo", 0, Some(1000), Some(PermissionDenied), true),
        ("sudo", 0, Some(0), Some(PermissionDenied), false),
        ("sudo", 1000, Some(1000), Some(PermissionDenied), false),
        ("sudo", 0, None, Some(PermissionDenied), false),
        ("sudo", 0, Some(1000), None, false),
        ("other", 0, Some(1000), Some(PermissionDenied), false),
        ("sudo", 0, Some(1000), Some(NotFound), false),
    ] {
        assert_eq!(
            linux_sudo_without_executable(name, uid, parent_uid, executable_error),
            expected,
            "{name}, uid={uid}, parent={parent_uid:?}, executable error={executable_error:?}"
        );
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use interprocess::local_socket::{traits::Listener as _, ListenerNonblockingMode};
    use std::{
        os::unix::fs::{symlink, PermissionsExt},
        path::Path,
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    fn wait_for<T>(mut read: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(value) = read() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the child");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn ssh_link_is_system_owned_and_a_replaced_helper_is_recognized() {
        let dir = Scratch::new();
        let helper = dir.0.join("helper");
        symlink("/bin/sh", &helper).unwrap();
        let ssh_link = dir.0.join("client");
        symlink(SYSTEM_SSH, &ssh_link).unwrap();
        let socket = dir.0.join("peer");
        let listener = crate::ipc::bind_local_listener(&socket).unwrap();
        listener
            .set_nonblocking(ListenerNonblockingMode::Accept)
            .unwrap();

        let proxy = format!("ProxyCommand=/usr/bin/nc -U {}", socket.display());
        let child = TestChild(
            Command::new(&ssh_link)
                .args(["-F", "/dev/null", "-o", &proxy, "localhost"])
                .env("SHELL", "/bin/sh")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let stream = wait_for(|| match listener.accept() {
            Ok(stream) => Some(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => panic!("{error}"),
        });
        let peer = crate::ipc::local_stream_peer_pid(&stream)
            .and_then(ProcessIdentity::read)
            .unwrap();
        let (caller, facts) = read_requester_facts(peer, None, Some(&helper)).unwrap();
        let (judged, _, _) = judge(&facts, "Password:");
        assert_eq!(caller, peer);
        assert_eq!(judged.unknown, ["caller"]);
        assert_eq!(judged.requester.program, "nc");
        assert!(judged.command.unwrap().contains("nc -U"));

        let replacement = dir.0.join("new-helper");
        symlink("/usr/bin/nc", &replacement).unwrap();
        fs::rename(&replacement, &helper).unwrap();
        let (caller, facts) = read_requester_facts(peer, None, Some(&helper)).unwrap();
        assert_eq!(caller.pid, child.0.id());
        let (judged, _, _) = judge(&facts, "operator@localhost's password: ");
        assert!(judged.requester.system);
        assert_eq!(judged.unknown, ["options"]);
        assert_eq!(judged.requester.path.as_deref(), Some(SYSTEM_SSH));
        // Closing the connection releases nc, and the guard reaps ssh.
        drop(stream);
    }

    struct WaitingSudo {
        child: Child,
        release: PathBuf,
    }

    impl Drop for WaitingSudo {
        fn drop(&mut self) {
            let _ = fs::write(&self.release, b"");
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "requires a local sudo policy that invokes askpass"]
    fn waiting_sudo_is_read_without_privilege_or_a_password() {
        let dir = Scratch::new();
        let helper = dir.0.join("helper");
        // A bounded wait in the helper leaves sudo live while it is inspected.
        fs::write(
            &helper,
            br#"#!/bin/bash
printf '%s' "$1" > "$0.prompt"
printf '%s %s\n' "$$" "$PPID" > "$0.pid"
for i in 1 2 3 4 5 6 7 8 9 10; do
    test -f "$0.release" && exit 1
    /bin/sleep 0.5
done
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let before_spawn = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros();
        let mut sudo = WaitingSudo {
            child: Command::new(SYSTEM_SUDO)
                .env("SUDO_ASKPASS", &helper)
                .args([
                    "-k",
                    "-A",
                    "-p",
                    "Permit this command? ",
                    "--",
                    "/usr/bin/printf",
                    "%s",
                    "two words",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
            release: helper.with_extension("release"),
        };
        let (peer, helper_parent) = wait_for(|| {
            let pids = fs::read_to_string(helper.with_extension("pid")).ok()?;
            let mut words = pids.split_whitespace();
            Some((
                words.next()?.parse::<u32>().ok()?,
                words.next()?.parse::<u32>().ok()?,
            ))
        });
        // The script's executable is the shell. The test uses it in place of
        // the installed helper binary while sudo performs the real call.
        let peer = ProcessIdentity::read(peer).unwrap();
        let (caller, facts) =
            read_requester_facts(peer, None, Some(Path::new("/bin/bash"))).unwrap();
        assert!(
            facts.own_helper,
            "shell executable for the helper was not recognized"
        );
        let account = Command::new("/usr/bin/id").arg("-un").output().unwrap();
        let account = std::str::from_utf8(&account.stdout).unwrap().trim_end();
        assert_ne!(account, "root");
        assert_eq!(caller.pid, helper_parent);
        assert!(u128::from(caller.start_time) >= before_spawn);
        assert_eq!(ProcessIdentity::read(caller.pid), Some(caller));
        let ancestry = password_request_ancestry(caller.pid).unwrap();
        assert!(ancestry.contains(&sudo.child.id()));
        assert_eq!(parent(sudo.child.id()), Some(std::process::id()));
        assert!(matches!(facts.command, Some(CommandLine::Display(_))));
        let prompt = fs::read_to_string(helper.with_extension("prompt")).unwrap();
        assert_eq!(prompt, "Permit this command? ");
        let (judged, _, _) = judge(&facts, &prompt);
        assert!(judged.checked, "{judged:?}");
        assert_eq!(judged.asks, "other");
        assert_eq!(judged.requester.account.as_deref(), Some(account));
        assert_eq!(judged.requester.path.as_deref(), Some(SYSTEM_SUDO));
        assert_eq!(
            judged.command.as_deref(),
            Some("/usr/bin/sudo -k -A -p Permit this command?  -- /usr/bin/printf %s two words")
        );
        fs::write(&sudo.release, b"").unwrap();
        assert!(!sudo.child.wait().unwrap().success());
    }
}
