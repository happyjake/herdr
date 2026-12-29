//! The local password helper runs before Herdr initializes CLI or server logging.

use crate::api::schema::PasswordRequestAskParams;
use crate::password_request::{wipe, Password};
use crate::platform::askpass::{self, Caller};
use crate::platform::suspend_inclusive_time;
use interprocess::local_socket::{
    traits::Stream as _, ConnectOptions, GenericFilePath, ToFsName as _,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;

mod launcher;
pub(crate) use launcher::apply_pane_path;

const NAME: &str = "herdr-askpass";
const USE_LAUNCHERS: bool = cfg!(target_os = "linux");
const REQUEST_ID: &str = "1";
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const OPEN_TIMEOUT_SECONDS: u64 = 5;
const END_GRACE_SECONDS: u64 = 10;
const MAX_REPLY_BYTES: usize = 1024 * 1024;
static INSTALLED_HELPER: OnceLock<PathBuf> = OnceLock::new();

pub(crate) fn helper_path() -> Option<&'static Path> {
    INSTALLED_HELPER.get().map(PathBuf::as_path)
}

pub(crate) fn install() -> io::Result<()> {
    let path = std::path::absolute(crate::session::data_dir().join(NAME))?;
    install_link(&path, &crate::platform::launch_executable()?)?;
    if USE_LAUNCHERS {
        if let Err(err) = launcher::install(&path.with_file_name(launcher::DIRECTORY)) {
            tracing::warn!(%err, "could not install the password command launchers");
        }
    }
    INSTALLED_HELPER.get_or_init(|| path);
    Ok(())
}

fn install_link(path: &Path, target: &Path) -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::symlink;

    match fs::read_link(path) {
        Ok(existing) if existing == target => {}
        Ok(_) => {
            // Panes retain this path for life. Replace an existing link atomically.
            let staging = path.with_extension(format!("link-{}", std::process::id()));
            symlink(target, &staging)?;
            if let Err(err) = crate::platform::replace_file(&staging, path) {
                let _ = fs::remove_file(staging);
                return Err(err);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let directory = path
                .parent()
                .ok_or_else(|| io::Error::other("helper has no data directory"))?;
            fs::create_dir_all(directory)?;
            symlink(target, path)?;
        }
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "password helper path is occupied by a non-symlink",
            ));
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

pub(crate) fn apply_pane_env(cmd: &mut portable_pty::CommandBuilder) {
    let installed = helper_path();
    for key in ["SSH_ASKPASS", "SUDO_ASKPASS"] {
        if cmd
            .get_env(key)
            .is_none_or(|value| Path::new(value).file_name() == Some(OsStr::new(NAME)))
        {
            if let Some(path) = installed {
                cmd.env(key, path);
            } else {
                cmd.env_remove(key);
            }
        }
    }
    if !USE_LAUNCHERS && installed.is_some() && cmd.get_env("DISPLAY").is_none() {
        cmd.env("DISPLAY", "herdr");
    }
}

pub(crate) fn dispatch(mut args: impl Iterator<Item = OsString>) -> Option<i32> {
    let executable = args.next()?;
    let name = Path::new(&executable).file_name()?;
    if name == NAME {
        let prompt = args.next();
        let success = args.next().is_none() && prompt.is_some_and(|prompt| run(&prompt));
        return Some(i32::from(!success));
    }
    launcher::dispatch(&executable, name, args)
}

pub(crate) fn say(line: &str) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}

fn run(prompt: &OsStr) -> bool {
    let Ok(call) = Call::start(Some(Caller::capture())) else {
        return false;
    };
    let call = Arc::new(call);
    let mode = std::env::var("SSH_ASKPASS_PROMPT");
    let prompt = prompt.to_string_lossy();
    if mode.as_deref() == Ok("none") {
        if !call.watch(false) {
            return false;
        }
        say(&prompt);
        return true;
    }
    if !askpass::stdout_is_pipe() {
        if call.watch(false) {
            say("herdr: this helper answers only a program that called it");
        }
        return false;
    }
    if call.caller.as_ref().is_some_and(Caller::is_git) || mode.as_deref() == Ok("confirm") {
        return false;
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

    if !call.watch(true) {
        call.terminate_ssh();
        return false;
    }
    match ask(&call, &prompt) {
        Ok(()) => true,
        Err(failure) => {
            if call.caller_live() {
                say(failure.notice());
                call.terminate_ssh();
            }
            false
        }
    }
}

pub(crate) struct Call {
    caller: Option<Caller>,
    started: Duration,
    limit_seconds: AtomicU64,
}

impl Call {
    pub(crate) fn start(caller: Option<Caller>) -> io::Result<Self> {
        Ok(Self {
            caller,
            started: suspend_inclusive_time()?,
            limit_seconds: AtomicU64::new(OPEN_TIMEOUT_SECONDS),
        })
    }

    fn caller_live(&self) -> bool {
        self.caller.as_ref().is_none_or(Caller::is_still_parent)
    }

    fn terminate_ssh(&self) {
        if let Some(caller) = &self.caller {
            caller.terminate_ssh();
        }
    }

    fn remaining_at(&self, now: Duration) -> Duration {
        let limit = Duration::from_secs(self.limit_seconds.load(Ordering::Acquire));
        limit.saturating_sub(now.saturating_sub(self.started))
    }

    fn remaining(&self) -> io::Result<Duration> {
        Ok(self.remaining_at(suspend_inclusive_time()?))
    }

    fn opened(&self, seconds: u64) {
        self.limit_seconds
            .store(seconds + END_GRACE_SECONDS, Ordering::Release);
    }

    fn say_waiting(&self, mut line: String) {
        if self.caller.is_some() {
            // The one-shot helper's watchdog bounds its blocking output.
            say(&line);
        } else {
            // A command must keep reading the reply even when stderr is full.
            line.push('\n');
            askpass::try_write_stderr(line.as_bytes());
        }
    }

    fn watch(self: &Arc<Self>, end_ssh: bool) -> bool {
        let call = Arc::clone(self);
        std::thread::Builder::new()
            .name("askpass-watch".into())
            .spawn(move || {
                let mut expired = false;
                loop {
                    if !call.caller_live() {
                        askpass::exit_blocked_helper();
                    }
                    let reached_deadline = call
                        .remaining()
                        .map_or(true, |remaining| remaining.is_zero());
                    // The main thread stops waiting at the deadline. Give it one
                    // poll interval to write the final notice before forcing exit.
                    if expired && reached_deadline {
                        if end_ssh {
                            call.terminate_ssh();
                        }
                        askpass::exit_blocked_helper();
                    }
                    expired = reached_deadline;
                    std::thread::sleep(POLL_INTERVAL);
                }
            })
            .is_ok()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Unavailable,
    Unplaced,
    Declined,
    Expired,
    PaneClosed,
    OldServer,
    Caller,
}

impl Failure {
    fn notice(&self) -> &'static str {
        match self {
            Self::Unavailable | Self::OldServer | Self::Caller => {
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
            (REQUEST_ID, None, Some(error)) if error.code == "password_request_caller" => {
                Err(Failure::Caller)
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
struct Ended<'a> {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    outcome: String,
    #[serde(borrow)]
    password: Option<&'a RawValue>,
}

pub(crate) struct ReplyReader {
    stream: crate::ipc::LocalStream,
    bytes: Vec<u8>,
    next: usize,
    scanned: usize,
    end: usize,
    nonblocking: bool,
}

impl ReplyReader {
    fn new(stream: crate::ipc::LocalStream) -> Self {
        Self {
            stream,
            bytes: vec![0; MAX_REPLY_BYTES],
            next: 0,
            scanned: 0,
            end: 0,
            nonblocking: false,
        }
    }

    pub(crate) fn reply<'a, T: Deserialize<'a>>(
        &'a mut self,
        call: &Call,
        timeout: Failure,
    ) -> Result<T, Failure> {
        serde_json::from_slice::<Reply<T>>(self.line(call, timeout)?)?.result()
    }

    fn line(&mut self, call: &Call, timeout: Failure) -> Result<&[u8], Failure> {
        self.read_line(call, timeout)?.ok_or(Failure::Unavailable)
    }

    fn clear(&mut self) {
        wipe(&mut self.bytes[..self.end]);
        self.next = 0;
        self.scanned = 0;
        self.end = 0;
    }

    fn read_line(&mut self, call: &Call, timeout: Failure) -> Result<Option<&[u8]>, Failure> {
        loop {
            if !call.caller_live() {
                return Err(Failure::Unavailable);
            }
            let remaining = call.remaining()?;
            if remaining.is_zero() {
                return Err(timeout);
            }
            if let Some(newline) = self.bytes[self.scanned..self.end]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let newline = self.scanned + newline;
                let line = &self.bytes[self.next..newline];
                self.next = newline + 1;
                self.scanned = self.next;
                return Ok(Some(line));
            }
            self.scanned = self.end;
            if !self.nonblocking {
                // macOS can reject this adjustment after the peer has closed,
                // even when reply bytes remain readable. The initial timeout
                // still bounds the read.
                let _ = self
                    .stream
                    .set_recv_timeout(Some(remaining.min(POLL_INTERVAL)));
            }
            match self.stream.read(&mut self.bytes[self.end..]) {
                Ok(0) => return Err(Failure::Unavailable),
                Ok(count) => self.end += count,
                Err(err) if self.nonblocking && err.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(None);
                }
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

fn ask(call: &Call, prompt: &str) -> Result<(), Failure> {
    let path = std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR).ok_or(Failure::Unavailable)?;
    let params = PasswordRequestAskParams {
        prompt: prompt.into(),
        secret: None,
    };
    request_password(
        call,
        Path::new(&path),
        &params,
        |limit| format!("herdr: waiting for a person to enter the password (up to {limit})"),
        |password| {
            let mut stdout = io::stdout().lock();
            stdout.write_all(password.bytes())?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            Ok(())
        },
    )
}

pub(crate) fn open_request(
    call: &Call,
    path: &Path,
    method: &str,
    params: &impl Serialize,
) -> Result<ReplyReader, Failure> {
    if !call.caller_live() || call.remaining()?.is_zero() {
        return Err(Failure::Unavailable);
    }
    let mut stream = ConnectOptions::new()
        .name(path.to_fs_name::<GenericFilePath>()?)
        .wait_mode(interprocess::ConnectWaitMode::Timeout(POLL_INTERVAL))
        .connect_sync()?;
    stream.set_send_timeout(Some(POLL_INTERVAL))?;
    stream.set_recv_timeout(Some(POLL_INTERVAL))?;
    let mut request = serde_json::to_vec(&serde_json::json!({
        "id": REQUEST_ID, "method": method, "params": params,
    }))?;
    request.push(b'\n');
    let mut pending = request.as_slice();
    while !pending.is_empty() {
        if !call.caller_live() || call.remaining()?.is_zero() {
            return Err(Failure::Unavailable);
        }
        match stream.write(pending) {
            Ok(0) => return Err(Failure::Unavailable),
            Ok(count) => pending = &pending[count..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(ReplyReader::new(stream))
}

pub(crate) fn request_password<T>(
    call: &Call,
    path: &Path,
    params: &PasswordRequestAskParams,
    notice: impl FnOnce(&str) -> String,
    receive: impl FnOnce(Password) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut request = open_password_request(call, path, params)?;
    call.say_waiting(notice(request.limit));
    match request.read_end()?.ok_or(Failure::Unavailable)? {
        // Keep the socket open if delivery to an askpass caller blocks.
        RequestEnd::Answered(password) => receive(password),
        RequestEnd::Declined => Err(Failure::Declined),
        RequestEnd::Expired => Err(Failure::Expired),
        RequestEnd::PaneClosed => Err(Failure::PaneClosed),
        RequestEnd::ServerEnded => Err(Failure::Unavailable),
    }
}

pub(crate) enum RequestEnd {
    Answered(Password),
    Declined,
    Expired,
    PaneClosed,
    ServerEnded,
}

/// Dropping this handle closes the socket and ends a pending request.
pub(crate) struct PasswordRequest<'a> {
    call: &'a Call,
    reader: ReplyReader,
    opened: Opened,
    limit: &'static str,
    ended: bool,
}

/// Wait for the open acknowledgement, using the call's existing open budget.
pub(crate) fn open_password_request<'a>(
    call: &'a Call,
    path: &Path,
    params: &PasswordRequestAskParams,
) -> Result<PasswordRequest<'a>, Failure> {
    let mut reader = open_request(call, path, "password_request.ask", params)?;
    let opened: Opened = reader.reply(call, Failure::Unavailable)?;
    if opened.kind != "password_request_opened"
        || opened.request_id.is_empty()
        || call.remaining()?.is_zero()
    {
        return Err(Failure::Unavailable);
    }
    let limit = match opened.seconds {
        100 if params.secret.is_none() => "100 seconds",
        600 => "10 minutes",
        // The isolated server can shorten a secret request in debug builds.
        #[cfg(debug_assertions)]
        seconds @ 1..=599
            if params.secret.is_some()
                && std::env::var("HERDR_TEST_PASSWORD_REQUEST_SECS")
                    .ok()
                    .and_then(|seconds| seconds.parse().ok())
                    == Some(seconds) =>
        {
            "10 minutes"
        }
        _ => return Err(Failure::Unavailable),
    };
    call.opened(opened.seconds);
    Ok(PasswordRequest {
        call,
        reader,
        opened,
        limit,
        ended: false,
    })
}

impl PasswordRequest<'_> {
    /// Read a complete ending if available. Drop the handle after an end or
    /// error to close the connection.
    // Reserved for commands that also drive a child process.
    #[allow(dead_code)]
    pub(crate) fn poll(&mut self) -> Result<Option<RequestEnd>, Failure> {
        if !self.reader.nonblocking {
            self.reader.stream.set_nonblocking(true)?;
            self.reader.nonblocking = true;
        }
        self.read_end()
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn assert_nonblocking(&self) {
        use std::os::fd::{AsFd as _, AsRawFd as _};

        let crate::ipc::LocalStream::UdSocket(stream) = &self.reader.stream;
        // SAFETY: The request owns this descriptor throughout the flag query.
        let flags = unsafe { libc::fcntl(stream.as_fd().as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
    }

    fn read_end(&mut self) -> Result<Option<RequestEnd>, Failure> {
        if self.ended {
            return Err(Failure::Unavailable);
        }
        let Some(line) = self.reader.read_line(self.call, Failure::Expired)? else {
            return Ok(None);
        };
        self.ended = true;
        let outcome = Self::decode_end(line, self.call, &self.opened.request_id);
        self.reader.clear();
        outcome.map(Some)
    }

    fn decode_end(line: &[u8], call: &Call, request_id: &str) -> Result<RequestEnd, Failure> {
        let ended: Ended<'_> = serde_json::from_slice::<Reply<_>>(line)?.result()?;
        if ended.kind != "password_request_ended"
            || ended.request_id != request_id
            || !call.caller_live()
        {
            return Err(Failure::Unavailable);
        }
        if call.remaining()?.is_zero() {
            return Err(Failure::Expired);
        }
        let outcome = match (ended.outcome.as_str(), ended.password) {
            ("answered", Some(password)) => {
                RequestEnd::Answered(Password::from_json(password).ok_or(Failure::Unavailable)?)
            }
            ("declined", None) => RequestEnd::Declined,
            ("expired", None) => RequestEnd::Expired,
            ("command_ended", None) => RequestEnd::PaneClosed,
            ("server_ended", None) => RequestEnd::ServerEnded,
            _ => return Err(Failure::Unavailable),
        };
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn opening_the_request_does_not_restart_the_call_budget() {
        let started = Duration::from_secs(500);
        let call = Call {
            caller: Some(Caller::capture()),
            started,
            limit_seconds: AtomicU64::new(OPEN_TIMEOUT_SECONDS),
        };
        let opened = started + Duration::from_secs(4);
        assert_eq!(call.remaining_at(opened), Duration::from_secs(1));
        call.opened(100);
        assert_eq!(call.remaining_at(opened), Duration::from_secs(106));
        assert_eq!(
            call.remaining_at(started + Duration::from_secs(110)),
            Duration::ZERO
        );
    }

    #[test]
    fn polling_an_answer_wipes_the_reply_while_the_handle_is_open() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let call = Call::start(None).unwrap();
        let mut request = PasswordRequest {
            call: &call,
            reader: ReplyReader::new(crate::ipc::LocalStream::UdSocket(stream.into())),
            opened: Opened {
                kind: "password_request_opened".into(),
                request_id: "pr_fixture".into(),
                seconds: 600,
            },
            limit: "10 minutes",
            ended: false,
        };
        let marker = marker_password();
        writeln!(
            peer,
            "{}",
            serde_json::json!({"id": REQUEST_ID, "result": {
                "type": "password_request_ended", "request_id": "pr_fixture",
                "outcome": "answered", "password": marker,
            }})
        )
        .unwrap();

        let Some(RequestEnd::Answered(password)) = request.poll().unwrap() else {
            panic!("missing password answer");
        };
        assert!(password.bytes() == marker.as_bytes());
        assert!(request.reader.bytes.iter().all(|&byte| byte == 0));
    }

    #[test]
    fn reads_a_decline_after_the_peer_closes() {
        check_ending_after_close("declined", None, false);
    }

    #[test]
    fn reads_an_answer_after_the_peer_closes() {
        let marker = marker_password();
        check_ending_after_close("answered", Some(&marker), false);
    }

    #[test]
    fn finishes_a_partial_reply_after_the_peer_closes() {
        let marker = marker_password();
        check_ending_after_close("declined", None, true);
        check_ending_after_close("answered", Some(&marker), true);
    }

    fn marker_password() -> String {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).unwrap();
        u64::from_ne_bytes(random).to_string()
    }

    fn check_ending_after_close(outcome: &str, password: Option<&str>, split: bool) {
        let call = Call {
            caller: Some(Caller::capture()),
            started: suspend_inclusive_time().unwrap(),
            limit_seconds: AtomicU64::new(OPEN_TIMEOUT_SECONDS),
        };
        let (stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(POLL_INTERVAL)).unwrap();
        let mut reader = ReplyReader::new(crate::ipc::LocalStream::UdSocket(stream.into()));
        let mut opened = br#"{"id":"1","result":{"type":"password_request_opened","request_id":"pr_fixture","seconds":100}}"#.to_vec();
        opened.push(b'\n');
        let mut result = serde_json::json!({
            "type": "password_request_ended", "request_id": "pr_fixture", "outcome": outcome,
        });
        if let Some(marker) = password {
            result["password"] = serde_json::json!(marker);
        }
        let ending = format!(
            "{}\n",
            serde_json::json!({"id": REQUEST_ID, "result": result})
        );
        let prefix = if split { ending.len() / 2 } else { 0 };
        // Put any prefix in the first read alongside the opened line. The
        // second read must pick up the rest after the peer has closed.
        opened.extend_from_slice(&ending.as_bytes()[..prefix]);
        peer.write_all(&opened).unwrap();
        let line = reader
            .line(&call, Failure::Unavailable)
            .unwrap_or_else(|err| panic!("{}", err.notice()));
        let opened: Reply<Opened> = serde_json::from_slice(line).unwrap();
        assert_eq!(opened.result.unwrap().request_id, "pr_fixture");
        assert_eq!(reader.end - reader.next, prefix);
        call.opened(100);

        peer.write_all(&ending.as_bytes()[prefix..]).unwrap();
        drop(peer);
        let line = reader
            .line(&call, Failure::Expired)
            .unwrap_or_else(|err| panic!("buffered {outcome} reply lost: {}", err.notice()));
        if password.is_none() {
            let reply: serde_json::Value = serde_json::from_slice(line).unwrap();
            assert!(reply["result"].get("password").is_none());
        }
        let ended = serde_json::from_slice::<Reply<Ended>>(line)
            .unwrap()
            .result()
            .unwrap_or_else(|err| panic!("{}", err.notice()));
        assert_eq!(ended.kind, "password_request_ended");
        assert_eq!(ended.request_id, "pr_fixture");
        assert_eq!(ended.outcome, outcome);
        let decoded = ended.password.and_then(Password::from_json);
        assert!(decoded.as_ref().map(Password::bytes) == password.map(str::as_bytes));
    }
}
