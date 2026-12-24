//! Runtime-only requests tied to a local helper connection and a terminal.

mod secret;

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::api::schema::{ResponseResult, SuccessResponse};
use crate::ipc::{poll_local_stream_read, LocalStream, LocalStreamRead};
use crate::terminal::TerminalId;

pub(crate) use secret::{wipe, Password, SecretBytes};

pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
pub(crate) const MAX_PER_PANE: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Requester {
    pub program: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub system: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RequestFacts {
    pub asks: String,
    pub checked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<String>,
    pub requester: Requester,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub command_cut: bool,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub far: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRequestInfo {
    pub id: String,
    #[serde(flatten)]
    pub facts: RequestFacts,
    pub prompt: String,
    pub asked_at: u64,
    pub ends_at: u64,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub again: bool,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub read: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Answered,
    Declined,
    Expired,
    CommandEnded,
    ServerEnded,
}

#[derive(Serialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub(crate) enum EndedBy {
    Managing,
    Limited {
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

pub(crate) struct Judgment {
    pub caller: ProcessIdentity,
    pub facts: RequestFacts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProcessIdentity {
    pub pid: u32,
    pub start: u64,
}

impl ProcessIdentity {
    pub(crate) fn read(pid: u32) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Some(Self {
                pid,
                start: crate::platform::password_request_start_token(pid)?,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = pid;
            None
        }
    }

    fn is_live(self) -> bool {
        Self::read(self.pid) == Some(self)
    }
}

pub(crate) fn judge_requester(peer: ProcessIdentity, _prompt: &str) -> Judgment {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (executable, name, command) = (
        crate::platform::password_request_executable(peer.pid),
        crate::platform::process_parent_and_name(peer.pid).map(|(_, name)| name),
        crate::platform::process_argv(peer.pid).map(|argv| argv.join(" ")),
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (executable, name, command): (Option<std::path::PathBuf>, _, _) = (None, None, None);

    let program = executable
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .or(name)
        .unwrap_or_else(|| "program".into());
    Judgment {
        caller: peer,
        facts: RequestFacts {
            asks: "other".into(),
            checked: false,
            unknown: vec!["program".into()],
            requester: Requester {
                program,
                path: executable.map(|path| path.to_string_lossy().into_owned()),
                system: false,
                account: None,
                host: None,
                key: None,
            },
            command,
            command_cut: false,
            far: false,
        },
    }
}

/// The API envelope is cloneable. Only the transfer handle can be cloned,
/// and the first consumer takes the value out of it.
pub struct Transfer<T>(Arc<Mutex<Option<T>>>);

impl<T> Transfer<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }

    pub(crate) fn take(self) -> Option<T> {
        self.0.lock().ok()?.take()
    }
}

impl<T> Clone for Transfer<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> PartialEq for Transfer<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> std::fmt::Debug for Transfer<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Transfer(..)")
    }
}

pub struct Ask {
    pub(crate) stream: LocalStream,
    pub(crate) peer: ProcessIdentity,
    pub(crate) ancestry: Vec<u32>,
    pub(crate) prompt: String,
}

pub struct Resolution {
    pub(crate) request_id: String,
    pub(crate) password: Option<Password>,
    pub(crate) by: EndedBy,
}

pub(crate) struct OpenRequest {
    stream: LocalStream,
    envelope_id: String,
    pub(crate) terminal: TerminalId,
    pub(crate) shell_pid: u32,
    pub(crate) info: PasswordRequestInfo,
    peer: ProcessIdentity,
    caller: ProcessIdentity,
    deadline: Duration,
    prompt_digest: [u8; 32],
}

#[derive(Default)]
pub(crate) struct Requests {
    pub(crate) open: Vec<OpenRequest>,
    answered: std::collections::HashSet<(ProcessIdentity, [u8; 32])>,
    next_poll: Option<Instant>,
}

impl Requests {
    pub(crate) fn for_terminal(&self, terminal: &str) -> Vec<PasswordRequestInfo> {
        let mut requests: Vec<_> = self
            .open
            .iter()
            .filter(|request| request.terminal.as_str() == terminal)
            .map(|request| request.info.clone())
            .collect();
        requests.sort_by_key(|request| request.ends_at);
        requests
    }

    pub(crate) fn open(
        &mut self,
        ask: Ask,
        envelope_id: &str,
        terminal: TerminalId,
        shell_pid: u32,
    ) -> Result<(), &'static str> {
        if self
            .open
            .iter()
            .filter(|request| request.terminal == terminal)
            .count()
            >= MAX_PER_PANE
        {
            return Err("password_request_busy");
        }
        let judgment = judge_requester(ask.peer, &ask.prompt);
        let mut facts = judgment.facts;
        if let Some(command) = facts.command.as_mut() {
            let (bounded, cut) = display_text(command, 4096, str::len);
            *command = bounded;
            facts.command_cut |= cut;
        }
        let mut random = [0u8; 12];
        getrandom::fill(&mut random).map_err(|_| "server_unavailable")?;
        let id = format!(
            "pr_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random)
        );
        let lifetime =
            test_lifetime().unwrap_or_else(|| request_lifetime(&facts.requester.program));
        let deadline = request_time()
            .ok()
            .and_then(|now| now.checked_add(lifetime))
            .ok_or("server_unavailable")?;
        let asked_at = crate::pane::unix_now_secs();
        let prompt_digest = Sha256::digest(ask.prompt.as_bytes()).into();
        let mut request = OpenRequest {
            stream: ask.stream,
            envelope_id: envelope_id.into(),
            terminal,
            shell_pid,
            info: PasswordRequestInfo {
                id: id.clone(),
                facts,
                prompt: display_text(&ask.prompt, 400, |text| text.chars().count()).0,
                asked_at,
                ends_at: asked_at + lifetime.as_secs(),
                again: self.answered.contains(&(judgment.caller, prompt_digest)),
                read: false,
            },
            peer: ask.peer,
            caller: judgment.caller,
            deadline,
            prompt_digest,
        };
        let response = ResponseResult::PasswordRequestOpened {
            request_id: id,
            seconds: lifetime.as_secs(),
        };
        // Even the opened line must precede publication, so an immediate answer
        // cannot reach the helper ahead of it.
        if !request.connection_live() || !request.caller.is_live() || !request.peer.is_live() {
            return Err("password_request_unplaced");
        }
        request
            .write_response(&response)
            .map_err(|_| "password_request_closed")?;
        self.open.push(request);
        Ok(())
    }

    pub(crate) fn poll_due(&mut self, now: Instant) -> bool {
        if self.open.is_empty() && self.answered.is_empty() {
            return false;
        }
        if self.next_poll.is_some_and(|next| now < next) {
            return false;
        }
        self.next_poll = Some(now + Duration::from_millis(250));
        self.answered.retain(|(caller, _)| caller.is_live());
        true
    }

    /// Every opened request leaves through this method. The record can use
    /// the final outcome and actor here, after any helper write has finished.
    pub(crate) fn finish(
        &mut self,
        index: usize,
        outcome: Outcome,
        password: Option<Password>,
        by: Option<EndedBy>,
    ) -> (TerminalId, Outcome) {
        let mut request = self.open.remove(index);
        let outcome = request.deliver(outcome, password);
        request.close_reply();
        if outcome == Outcome::Answered {
            self.answered
                .insert((request.caller, request.prompt_digest));
        }
        self.request_ended(
            &request,
            outcome,
            by.filter(|_| matches!(outcome, Outcome::Answered | Outcome::Declined)),
        );
        (request.terminal, outcome)
    }

    fn request_ended(&self, _request: &OpenRequest, _outcome: Outcome, _by: Option<EndedBy>) {
        // The live-data layer has no persistence. A record writer can
        // consume this metadata without seeing the password.
    }
}

impl OpenRequest {
    fn close_reply(&self) {
        #[cfg(unix)]
        {
            let LocalStream::UdSocket(stream) = &self.stream;
            let _ = stream.inner().shutdown(std::net::Shutdown::Write);
        }
    }

    pub(crate) fn ended(&mut self, terminal_live: bool) -> Option<Outcome> {
        if !terminal_live
            || !self.connection_live()
            || !self.peer.is_live()
            || !self.caller.is_live()
        {
            Some(Outcome::CommandEnded)
        } else if !request_time().is_ok_and(|now| now < self.deadline) {
            Some(Outcome::Expired)
        } else {
            None
        }
    }

    fn connection_live(&mut self) -> bool {
        let mut probe = [0];
        let live = matches!(
            poll_local_stream_read(&mut self.stream, &mut probe),
            Ok(LocalStreamRead::Pending)
        );
        wipe(&mut probe);
        live
    }

    fn write_response(&mut self, result: &ResponseResult) -> io::Result<()> {
        serde_json::to_writer(
            &mut self.stream,
            &SuccessResponse {
                id: self.envelope_id.clone(),
                result: result.clone(),
            },
        )?;
        self.stream.write_all(b"\n")
    }

    fn deliver(&mut self, outcome: Outcome, password: Option<Password>) -> Outcome {
        if let Some(password) = password.filter(|_| outcome == Outcome::Answered) {
            return self.write_answer(password);
        }
        let sent = self.write_response(&self.end_result(outcome)).is_ok();
        if !sent && outcome == Outcome::Declined {
            return Outcome::CommandEnded;
        }
        outcome
    }

    fn end_result(&self, outcome: Outcome) -> ResponseResult {
        ResponseResult::PasswordRequestEnded {
            request_id: self.info.id.clone(),
            outcome,
            password: (),
        }
    }

    fn write_answer(&mut self, password: Password) -> Outcome {
        let result = self.end_result(Outcome::Answered);
        let Ok(output) = password.encode_reply(&self.envelope_id, &result) else {
            let _ = self.write_response(&self.end_result(Outcome::CommandEnded));
            return Outcome::CommandEnded;
        };
        // Check again at the write boundary, after producing the JSON line.
        if let Some(outcome) = self.ended(true) {
            drop(output);
            let _ = self.write_response(&self.end_result(outcome));
            return outcome;
        }
        if self.stream.write_all(output.bytes()).is_ok() {
            Outcome::Answered
        } else {
            Outcome::CommandEnded
        }
    }
}

fn test_lifetime() -> Option<Duration> {
    if cfg!(debug_assertions) {
        let seconds = std::env::var("HERDR_TEST_PASSWORD_REQUEST_SECS")
            .ok()?
            .parse()
            .ok()?;
        Some(Duration::from_secs(seconds))
    } else {
        None
    }
}

fn request_lifetime(program: &str) -> Duration {
    Duration::from_secs(if program == "ssh" { 100 } else { 600 })
}

fn request_time() -> io::Result<Duration> {
    let now = crate::platform::suspend_inclusive_time()?;
    #[cfg(test)]
    let now = now + SIMULATED_SUSPEND.get();
    Ok(now)
}

#[cfg(test)]
thread_local! {
    static SIMULATED_SUSPEND: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

fn display_text(text: &str, limit: usize, measure: impl Fn(&str) -> usize) -> (String, bool) {
    let mut output = String::new();
    let mut remaining = limit;
    for ch in text.chars() {
        let mut utf8 = [0; 4];
        let escaped;
        let part = match ch {
            '\n' => "\\n",
            '\r' => "\\r",
            '\t' => "\\t",
            ch if ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                escaped = format!("\\u{{{:x}}}", u32::from(ch));
                &escaped
            }
            ch => ch.encode_utf8(&mut utf8),
        };
        let len = measure(part);
        if len > remaining {
            return (output, true);
        }
        output.push_str(part);
        remaining -= len;
    }
    (output, false)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn deadline_counts_suspend_even_when_the_scheduler_clock_has_not_advanced() {
        let peer = ProcessIdentity::read(std::process::id()).unwrap();
        let (stream, _helper) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut requests = Requests::default();
        requests
            .open(
                Ask {
                    stream: LocalStream::UdSocket(stream.into()),
                    peer,
                    ancestry: vec![peer.pid],
                    prompt: "Fixture".into(),
                },
                "ask",
                TerminalId::alloc(),
                peer.pid,
            )
            .unwrap();
        let scheduler_now = Instant::now();
        assert!(requests.poll_due(scheduler_now));
        assert!(requests.open[0].ended(true).is_none());
        SIMULATED_SUSPEND.set(Duration::from_secs(601));
        assert!(!requests.poll_due(scheduler_now));
        let outcome = requests.open[0].ended(true);
        SIMULATED_SUSPEND.set(Duration::ZERO);
        assert_eq!(outcome, Some(Outcome::Expired));
    }

    #[test]
    fn request_identity_rejects_another_incarnation_of_the_same_pid() {
        let running = ProcessIdentity::read(std::process::id()).unwrap();
        assert!(running.is_live());
        assert!(!ProcessIdentity {
            start: running.start + 1,
            ..running
        }
        .is_live());
    }

    #[test]
    fn an_exited_caller_does_not_count_as_live_before_it_is_reaped() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: waitid receives writable storage and the id of our child.
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let live = ProcessIdentity::read(child.id());
        child.wait().unwrap();
        assert_eq!(status, 0);
        assert!(live.is_none());
    }

    #[test]
    fn root_owned_process_parent_is_visible_to_request_placement() {
        let processes = std::process::Command::new("/bin/ps")
            .args(["-axo", "pid=,ppid=,uid="])
            .output()
            .unwrap();
        assert!(processes.status.success());
        let output = std::str::from_utf8(&processes.stdout).unwrap();
        let (pid, parent) = output
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?.parse::<u32>().ok()?;
                let parent = fields.next()?.parse::<u32>().ok()?;
                (parent == 1 && fields.next()? == "0").then_some((pid, parent))
            })
            .or_else(|| {
                output.lines().find_map(|line| {
                    let mut fields = line.split_whitespace();
                    let pid = fields.next()?.parse::<u32>().ok()?;
                    let parent = fields.next()?.parse::<u32>().ok()?;
                    (pid == 1 && fields.next()? == "0").then_some((pid, parent))
                })
            })
            .expect("a root-owned process in the system process list");
        assert_eq!(crate::platform::password_request_parent(pid), Some(parent));
        assert!(ProcessIdentity::read(pid).is_some());
        #[cfg(target_os = "macos")]
        if unsafe { libc::geteuid() } != 0 {
            assert!(crate::platform::process_parent_and_tty(pid).is_none());
        }
    }

    #[test]
    fn pane_requests_project_earliest_deadline_then_opening_order() {
        let mut requests = Requests::default();
        let terminal = TerminalId::alloc();
        let peer = ProcessIdentity::read(std::process::id()).unwrap();
        assert_eq!(request_lifetime("ssh"), Duration::from_secs(100));
        assert_eq!(request_lifetime("sudo"), Duration::from_secs(600));
        for (id, program) in [("first", "sudo"), ("second", "ssh"), ("third", "ssh")] {
            let (stream, _helper) = UnixStream::pair().unwrap();
            requests.open.push(OpenRequest {
                stream: LocalStream::UdSocket(stream.into()),
                envelope_id: "ask".into(),
                terminal: terminal.clone(),
                shell_pid: peer.pid,
                info: PasswordRequestInfo {
                    id: id.into(),
                    facts: judge_requester(peer, "").facts,
                    prompt: String::new(),
                    asked_at: 1,
                    ends_at: 1 + request_lifetime(program).as_secs(),
                    again: false,
                    read: false,
                },
                peer,
                caller: peer,
                deadline: request_time().unwrap() + request_lifetime(program),
                prompt_digest: [0; 32],
            });
        }
        let projected = requests.for_terminal(terminal.as_str());
        assert_eq!(
            projected
                .iter()
                .map(|request| request.id.as_str())
                .collect::<Vec<_>>(),
            ["second", "third", "first"]
        );
    }
}
