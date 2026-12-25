//! Runtime-only requests tied to a local helper connection and a terminal.

mod claim;
mod record;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod requester;
mod secret;

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::api::schema::{ResponseResult, SuccessResponse};
use crate::ipc::{poll_local_stream_read, LocalStream, LocalStreamRead};
use crate::platform::password_request::ProcessIdentity;
use crate::terminal::TerminalId;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use claim::local::Claim;
pub use claim::SecretRequestInfo;
pub use record::RecordEntry;
pub(crate) use record::{Record, RecordPageError, RecordPane};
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
    /// Escaped command line or save summary, at most 4,096 bytes.
    /// Clients that display `secret.save` can omit the save summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub command_cut: bool,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub far: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<SecretRequestInfo>,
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

pub(crate) enum EndedBy {
    Managing,
    Limited { label: Option<String> },
}

pub(crate) struct Judgment {
    pub(crate) caller: ProcessIdentity,
    facts: RequestFacts,
    prompt: String,
    prompt_digest: Option<[u8; 32]>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn judge_requester(
    peer: ProcessIdentity,
    server: Option<crate::platform::ExecutableFileIdentity>,
    prompt: &str,
) -> Option<Judgment> {
    use sha2::{Digest as _, Sha256};

    #[cfg(debug_assertions)]
    hold_requester_probe();
    let (caller, observed) = crate::platform::password_request::read_requester_facts(
        peer,
        server,
        crate::askpass::helper_path(),
    )?;
    Some(Judgment {
        caller,
        facts: requester::judge(&observed, prompt),
        prompt: requester::display_prompt(prompt),
        prompt_digest: Some(Sha256::digest(prompt.as_bytes()).into()),
    })
}

#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]
fn hold_requester_probe() {
    let Some(dir) =
        std::env::var_os("HERDR_TEST_PASSWORD_REQUEST_PROBE").map(std::path::PathBuf::from)
    else {
        return;
    };
    let hold = dir.join("hold");
    if !hold.exists() || std::fs::File::create_new(dir.join("started")).is_err() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && hold.exists() {
        std::thread::sleep(Duration::from_millis(10));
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
    pub(crate) judgment: Judgment,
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
    pub(crate) record_pane: Option<RecordPane>,
    peer: ProcessIdentity,
    caller: ProcessIdentity,
    deadline: Duration,
    prompt_digest: Option<[u8; 32]>,
}

#[derive(Default)]
pub(crate) struct Requests {
    pub(crate) open: Vec<OpenRequest>,
    pub(crate) record: Record,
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
        record_pane: Option<RecordPane>,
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
        let Judgment {
            caller,
            facts,
            prompt,
            prompt_digest,
        } = ask.judgment;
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
        let mut request = OpenRequest {
            stream: ask.stream,
            envelope_id: envelope_id.into(),
            terminal,
            shell_pid,
            record_pane,
            info: PasswordRequestInfo {
                id: id.clone(),
                facts,
                prompt,
                asked_at,
                ends_at: asked_at + lifetime.as_secs(),
                again: prompt_digest
                    .is_some_and(|digest| self.answered.contains(&(caller, digest))),
                read: false,
            },
            peer: ask.peer,
            caller,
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

    /// Every opened request leaves through this method. Queue its metadata
    /// after any helper write has finished.
    pub(crate) fn finish(
        &mut self,
        index: usize,
        outcome: Outcome,
        password: Option<Password>,
        by: Option<EndedBy>,
    ) -> Outcome {
        let mut request = self.open.remove(index);
        let outcome = request.deliver(outcome, password);
        request.close_reply();
        if let (Outcome::Answered, Some(digest)) = (outcome, request.prompt_digest) {
            self.answered.insert((request.caller, digest));
        }
        if let Some(pane) = request.record_pane {
            self.record
                .append(RecordEntry::ended(request.info, pane, outcome, by));
        }
        outcome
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
        let mut line = serde_json::to_vec(&SuccessResponse {
            id: self.envelope_id.clone(),
            result: result.clone(),
        })?;
        line.push(b'\n');
        self.stream.write_all(&line)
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
                    judgment: judge_requester(peer, None, "Fixture").unwrap(),
                },
                "ask",
                TerminalId::alloc(),
                peer.pid,
                Some(RecordPane {
                    pane_id: "w1:p1".into(),
                    pane_label: None,
                    agent: None,
                }),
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
            start_time: running.start_time + 1,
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
        assert_eq!(crate::platform::password_request::parent(pid), Some(parent));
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
                record_pane: Some(RecordPane {
                    pane_id: "w1:p1".into(),
                    pane_label: None,
                    agent: None,
                }),
                info: PasswordRequestInfo {
                    id: id.into(),
                    facts: RequestFacts {
                        asks: "other".into(),
                        checked: false,
                        unknown: vec!["program".into()],
                        requester: Requester {
                            program: program.into(),
                            path: None,
                            system: false,
                            account: None,
                            host: None,
                            key: None,
                        },
                        command: None,
                        command_cut: false,
                        far: false,
                        secret: None,
                    },
                    prompt: String::new(),
                    asked_at: 1,
                    ends_at: 1 + request_lifetime(program).as_secs(),
                    again: false,
                    read: false,
                },
                peer,
                caller: peer,
                deadline: request_time().unwrap() + request_lifetime(program),
                prompt_digest: Some([0; 32]),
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
