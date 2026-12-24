//! The local password helper runs before Herdr initializes CLI or server logging.

use crate::platform::askpass::{self, Caller};
use interprocess::local_socket::{
    traits::Stream as _, ConnectOptions, GenericFilePath, ToFsName as _,
};
use serde::Deserialize;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const NAME: &str = "herdr-askpass";
const REQUEST_ID: &str = "1";
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const END_GRACE_SECONDS: u64 = 10;
const MAX_REPLY_BYTES: usize = 1024 * 1024;

pub(crate) fn helper_path() -> io::Result<PathBuf> {
    std::path::absolute(crate::session::data_dir().join(NAME))
}

pub(crate) fn install() -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::symlink;

    let path = helper_path()?;
    let executable = crate::platform::launch_executable()?;
    if fs::read_link(&path)
        .as_ref()
        .is_ok_and(|target| target == &executable)
    {
        return Ok(());
    }
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("helper has no data directory"))?;
    fs::create_dir_all(directory)?;
    // Panes retain this path for life. Replacing the symlink atomically also
    // leaves every invocation with a direct exec of the Herdr binary.
    let staging = directory.join(format!(".{NAME}-{}", std::process::id()));
    symlink(executable, &staging)?;
    let result = crate::platform::replace_file(&staging, &path);
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result
}

pub(crate) fn apply_pane_env(cmd: &mut portable_pty::CommandBuilder) {
    if let Ok(path) = helper_path() {
        for key in ["SSH_ASKPASS", "SUDO_ASKPASS"] {
            if cmd.get_env(key).is_none() {
                cmd.env(key, &path);
            }
        }
    }
    if cmd.get_env("DISPLAY").is_none() {
        cmd.env("DISPLAY", "herdr");
    }
}

pub(crate) fn dispatch(mut args: impl Iterator<Item = OsString>) -> Option<i32> {
    let executable = args.next()?;
    if Path::new(&executable).file_name()? != NAME {
        return None;
    }
    let prompt = args.next();
    let success = args.next().is_none() && prompt.is_some_and(|prompt| run(&prompt));
    Some(i32::from(!success))
}

fn say(line: &str) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}

fn run(prompt: &OsStr) -> bool {
    if askpass::stdout_is_terminal_or_file() {
        say("herdr: this helper answers only a program that called it");
        return false;
    }
    let caller = Caller::capture();
    if caller.is_git() {
        return false;
    }
    let prompt = prompt.to_string_lossy();
    match std::env::var("SSH_ASKPASS_PROMPT").as_deref() {
        Ok("none") => {
            say(&prompt);
            return true;
        }
        Ok("confirm") => return false,
        _ => {}
    }
    if [
        "The authenticity of host ",
        "Warning: the ",
        "Please type 'yes'",
    ]
    .iter()
    .any(|prefix| prompt.starts_with(prefix))
        || prompt == "Accept updated hostkeys? (yes/no): "
    {
        return false;
    }

    match ask(&caller, &prompt) {
        Ok(()) => true,
        Err(failure) => {
            if caller.is_still_parent() {
                say(failure.notice());
                caller.terminate_ssh();
            }
            false
        }
    }
}

enum Failure {
    Unavailable,
    Unplaced,
    Declined,
    Expired,
    PaneClosed,
}

impl Failure {
    fn notice(&self) -> &'static str {
        match self {
            Self::Unavailable => {
                "herdr: the herdr server could not be asked; no password was given"
            }
            Self::Unplaced => {
                "herdr: this command belongs to no pane herdr knows, so nobody was asked"
            }
            Self::Declined => "herdr: the person said no; no password was given",
            Self::Expired => "herdr: nobody answered; no password was given",
            Self::PaneClosed => "herdr: the pane was closed; no password was given",
        }
    }
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

impl From<serde_json::Error> for Failure {
    fn from(_: serde_json::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Deserialize)]
struct Reply<T> {
    id: String,
    result: Option<T>,
    error: Option<Refusal>,
}

impl<T> Reply<T> {
    fn result(self) -> Result<T, Failure> {
        match (self.id.as_str(), self.result, self.error) {
            (REQUEST_ID, Some(result), None) => Ok(result),
            (REQUEST_ID, None, Some(error)) if error.code == "password_request_unplaced" => {
                Err(Failure::Unplaced)
            }
            _ => Err(Failure::Unavailable),
        }
    }
}

#[derive(Deserialize)]
struct Refusal {
    code: String,
}

#[derive(Deserialize)]
struct Opened {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    seconds: u64,
}

#[derive(Deserialize)]
struct Ended {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    outcome: String,
    password: Option<Password>,
}

#[derive(Deserialize)]
struct Password(String);

impl Password {
    fn write(&self) -> Result<(), Failure> {
        let bytes = self.0.as_bytes();
        if !(1..=1000).contains(&bytes.len())
            || bytes.iter().any(|byte| matches!(byte, 0 | b'\r' | b'\n'))
        {
            return Err(Failure::Unavailable);
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(bytes)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
        Ok(())
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        // SAFETY: replacing bytes with zero preserves UTF-8.
        wipe(unsafe { self.0.as_bytes_mut() });
    }
}

fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: each byte is writable. A volatile store survives drop.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

struct ReplyReader {
    stream: crate::ipc::LocalStream,
    bytes: Vec<u8>,
    next: usize,
    end: usize,
}

impl ReplyReader {
    fn new(stream: crate::ipc::LocalStream) -> Self {
        Self {
            stream,
            bytes: vec![0; MAX_REPLY_BYTES],
            next: 0,
            end: 0,
        }
    }

    fn line(
        &mut self,
        caller: &Caller,
        deadline: Instant,
        timeout: Failure,
    ) -> Result<&[u8], Failure> {
        let mut scanned = self.next;
        loop {
            if !caller.is_still_parent() {
                return Err(Failure::Unavailable);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timeout);
            }
            if let Some(newline) = self.bytes[scanned..self.end]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let line = &self.bytes[self.next..scanned + newline];
                self.next = scanned + newline + 1;
                return Ok(line);
            }
            scanned = self.end;
            self.stream
                .set_recv_timeout(Some(remaining.min(POLL_INTERVAL)))?;
            match self.stream.read(&mut self.bytes[self.end..]) {
                Ok(0) => return Err(Failure::Unavailable),
                Ok(count) => self.end += count,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Drop for ReplyReader {
    fn drop(&mut self) {
        wipe(&mut self.bytes[..self.end]);
    }
}

fn ask(caller: &Caller, prompt: &str) -> Result<(), Failure> {
    let path = std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR).ok_or(Failure::Unavailable)?;
    if !caller.is_still_parent() {
        return Err(Failure::Unavailable);
    }
    let mut stream = ConnectOptions::new()
        .name(Path::new(&path).to_fs_name::<GenericFilePath>()?)
        .wait_mode(interprocess::ConnectWaitMode::Timeout(POLL_INTERVAL))
        .connect_sync()?;
    stream.set_send_timeout(Some(POLL_INTERVAL))?;
    let mut request = serde_json::to_vec(&serde_json::json!({
        "id": REQUEST_ID, "method": "password_request.ask", "params": {"prompt": prompt},
    }))?;
    request.push(b'\n');
    let deadline = Instant::now() + OPEN_TIMEOUT;
    let mut pending = request.as_slice();
    while !pending.is_empty() {
        if !caller.is_still_parent() || Instant::now() >= deadline {
            return Err(Failure::Unavailable);
        }
        match stream.write(pending) {
            Ok(0) => return Err(Failure::Unavailable),
            Ok(count) => pending = &pending[count..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }

    let mut reader = ReplyReader::new(stream);
    let line = reader.line(caller, deadline, Failure::Unavailable)?;
    let opened = serde_json::from_slice::<Reply<Opened>>(line)?.result()?;
    if opened.kind != "password_request_opened" || opened.request_id.is_empty() {
        return Err(Failure::Unavailable);
    }
    let limit = match opened.seconds {
        100 => "100 seconds",
        600 => "10 minutes",
        _ => return Err(Failure::Unavailable),
    };
    say(&format!(
        "herdr: waiting for a person to enter the password (up to {limit})"
    ));
    let deadline = Instant::now() + Duration::from_secs(opened.seconds + END_GRACE_SECONDS);
    let ended =
        serde_json::from_slice::<Reply<Ended>>(reader.line(caller, deadline, Failure::Expired)?)?
            .result()?;
    if ended.kind != "password_request_ended"
        || ended.request_id != opened.request_id
        || !caller.is_still_parent()
    {
        return Err(Failure::Unavailable);
    }
    match (ended.outcome.as_str(), ended.password) {
        ("answered", Some(password)) => password.write(),
        ("declined", None) => Err(Failure::Declined),
        ("expired", None) => Err(Failure::Expired),
        ("command_ended", None) => Err(Failure::PaneClosed),
        _ => Err(Failure::Unavailable),
    }
}
