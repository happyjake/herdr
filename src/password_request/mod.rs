//! Runtime-only requests tied to a local helper connection and a terminal.

mod claim;
mod grace;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod grace_tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod keep;
mod record;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod requester;
mod secret;

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::api::schema::{PasswordAnswerSource, ResponseResult, SuccessResponse};
use crate::ipc::{poll_local_stream_read, LocalStream, LocalStreamRead};
use crate::password_prompt::Watcher;
use crate::platform::password_request::{PasswordDestination, ProcessIdentity};
use crate::terminal::TerminalId;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use claim::local::{
    sign_in_site, valid_sign_in_word_char, Claim, SIGN_IN_WORD_CHARS, SIGN_IN_WORD_LINES,
};
pub use claim::SecretRequestInfo;
use grace::Graces;
pub use grace::PasswordGraceInfo;
use record::RecordAnswer;
pub use record::RecordEntry;
pub(crate) use record::{Record, RecordPageError, RecordPane};
pub(crate) use secret::{wipe, Password, SecretBytes};

pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
pub(crate) const MAX_PER_PANE: usize = 16;

pub(crate) fn terminal_ssh_command(process: ProcessIdentity) -> Option<String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let command = crate::platform::password_request::read_terminal_command(process)?;
        Some(requester::escape_text(&requester::command_text(&command), 4096, str::len).0)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = process;
        None
    }
}

pub(crate) fn judge_terminal_prompt(process: ProcessIdentity) -> Option<Judgment> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let observed = crate::platform::password_request::read_terminal_requester(process)?;
        let (facts, keep, prompt) = requester::judge_terminal(&observed);
        Some(Judgment {
            caller: process,
            facts,
            keep,
            prompt,
            prompt_digest: None,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = process;
        None
    }
}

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep: Option<PasswordKeepInfo>,
    pub prompt: String,
    pub asked_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<RequestAt>,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub again: bool,
    #[serde(default, skip_serializing_if = "super::api::schema::is_false")]
    pub read: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestAt {
    Prompt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordKeepInfo {
    #[schemars(regex(pattern = r"^k1_[A-Za-z0-9_-]{43}$"))]
    pub id: String,
    pub grace: bool,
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
    keep: Option<PasswordKeepInfo>,
    prompt: String,
    prompt_digest: Option<[u8; 32]>,
}

impl Judgment {
    pub(crate) fn is_sign_in(&self) -> bool {
        self.facts.sign_in_code_back().is_some()
    }

    /// A pane that leaves no record also has no kept password and no grace.
    fn for_record(mut self, record_pane: Option<&RecordPane>) -> Self {
        if record_pane.is_none() {
            self.keep = None;
        }
        self
    }
}

impl RequestFacts {
    pub(crate) fn sign_in_code_back(&self) -> Option<bool> {
        Some(self.secret.as_ref()?.sign_in.as_ref()?.code_back)
    }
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
    let (facts, keep, displayed_prompt) = requester::judge(&observed, prompt);
    Some(Judgment {
        caller,
        facts,
        keep,
        prompt: displayed_prompt,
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
    pub(crate) answer: Option<Answer>,
    pub(crate) by: EndedBy,
}

pub(crate) struct Answer {
    pub(crate) password: Password,
    pub(crate) with: Option<PasswordAnswerSource>,
    pub(crate) grace: bool,
}

pub(crate) struct OpenRequest {
    helper: Option<HelperConnection>,
    pub(crate) terminal: TerminalId,
    pub(crate) shell_pid: u32,
    shell_identity: Option<ProcessIdentity>,
    pub(crate) info: PasswordRequestInfo,
    pub(crate) record_pane: Option<RecordPane>,
    caller: ProcessIdentity,
    retry_key: Option<RetryKey>,
}

struct HelperConnection {
    stream: LocalStream,
    envelope_id: String,
    peer: ProcessIdentity,
    deadline: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RetryKey {
    Helper([u8; 32]),
    Prompt,
}

pub(crate) enum AskDisposition {
    Pending,
    Replied,
}

#[derive(Default)]
pub(crate) struct Requests {
    pub(crate) open: Vec<OpenRequest>,
    pub(crate) record: Record,
    answered: HashMap<(ProcessIdentity, RetryKey), Option<String>>,
    pub(crate) prompts: Watcher,
    graces: Graces,
    next_poll: Option<Instant>,
}

impl Requests {
    pub(crate) fn prompt_index(&self, terminal: &TerminalId) -> Option<usize> {
        self.open
            .iter()
            .position(|request| request.terminal == *terminal && request.info.at.is_some())
    }

    pub(crate) fn helper_waits(&self, terminal: &TerminalId, caller: ProcessIdentity) -> bool {
        self.open.iter().any(|request| {
            request.terminal == *terminal && request.caller == caller && request.helper.is_some()
        })
    }

    pub(crate) fn open_prompt(
        &mut self,
        terminal: TerminalId,
        shell: ProcessIdentity,
        judgment: Judgment,
        record_pane: Option<RecordPane>,
        write: impl FnOnce(PasswordDestination, &Password) -> bool,
    ) -> Result<AskDisposition, &'static str> {
        let judgment = judgment.for_record(record_pane.as_ref());
        let caller = judgment.caller;
        let retry = (caller, RetryKey::Prompt);
        let previous = self.answered.get(&retry);
        let request = OpenRequest {
            helper: None,
            terminal,
            shell_pid: shell.pid,
            shell_identity: Some(shell),
            info: PasswordRequestInfo {
                id: new_id("pr")?,
                facts: judgment.facts,
                keep: judgment.keep,
                prompt: String::new(),
                asked_at: crate::pane::unix_now_secs(),
                ends_at: None,
                at: Some(RequestAt::Prompt),
                again: previous.is_some(),
                read: false,
            },
            record_pane,
            caller,
            retry_key: Some(RetryKey::Prompt),
        };
        self.prompts.opened(&request.terminal);
        self.graces.prune(&request.terminal, shell.pid);
        if let Some(previous) = previous {
            self.graces.end_retry(
                &request.terminal,
                previous.as_deref(),
                request.info.keep.as_ref().map(|keep| keep.id.as_str()),
            );
        } else if let Some((grace, grace_shell)) = self.graces.matching(&request) {
            if grace_shell == shell && request_time().is_ok_and(|now| grace.is_current(now)) {
                let destination = PasswordDestination {
                    shell,
                    foreground: caller,
                    hidden: true,
                };
                let outcome = if write(destination, &grace.password) {
                    self.prompts.answered(&request.terminal, Instant::now());
                    Outcome::Answered
                } else {
                    Outcome::CommandEnded
                };
                let with = RecordAnswer::Grace(grace.source_request.clone());
                self.record_ended(request, outcome, None, Some(with));
                return Ok(AskDisposition::Replied);
            }
        }
        self.open.push(request);
        Ok(AskDisposition::Pending)
    }

    pub(crate) fn for_terminal(&self, terminal: &str) -> Vec<PasswordRequestInfo> {
        let mut requests: Vec<_> = self
            .open
            .iter()
            .filter(|request| request.terminal.as_str() == terminal)
            .map(|request| request.info.clone())
            .collect();
        requests
            .sort_by_key(|request| (request.ends_at.is_none(), request.ends_at, request.asked_at));
        requests
    }

    pub(crate) fn open(
        &mut self,
        ask: Ask,
        envelope_id: &str,
        terminal: TerminalId,
        shell_pid: u32,
        record_pane: Option<RecordPane>,
    ) -> Result<AskDisposition, &'static str> {
        let Judgment {
            caller,
            facts,
            keep,
            prompt,
            prompt_digest,
        } = ask.judgment.for_record(record_pane.as_ref());
        let id = new_id("pr")?;
        let lifetime =
            test_lifetime().unwrap_or_else(|| request_lifetime(&facts.requester.program));
        let deadline = request_time()
            .ok()
            .and_then(|now| now.checked_add(lifetime))
            .ok_or("server_unavailable")?;
        let asked_at = crate::pane::unix_now_secs();
        let retry_key = prompt_digest.map(RetryKey::Helper);
        let previous = retry_key.and_then(|key| self.answered.get(&(caller, key)));
        let shell_identity = keep
            .as_ref()
            .filter(|keep| keep.grace)
            .and_then(|_| ProcessIdentity::read(shell_pid));
        let mut request = OpenRequest {
            helper: Some(HelperConnection {
                stream: ask.stream,
                envelope_id: envelope_id.into(),
                peer: ask.peer,
                deadline,
            }),
            terminal,
            shell_pid,
            shell_identity,
            record_pane,
            info: PasswordRequestInfo {
                id: id.clone(),
                facts,
                keep,
                prompt,
                asked_at,
                ends_at: Some(asked_at + lifetime.as_secs()),
                at: None,
                again: previous.is_some(),
                read: false,
            },
            caller,
            retry_key,
        };
        let response = ResponseResult::PasswordRequestOpened {
            request_id: id,
            seconds: lifetime.as_secs(),
        };
        // Even the opened line must precede publication, so an immediate answer
        // cannot reach the helper ahead of it.
        if !request
            .helper
            .as_mut()
            .is_some_and(|helper| helper.connection_live() && helper.peer.is_live())
            || !request.caller.is_live()
        {
            return Err("password_request_unplaced");
        }
        self.graces.prune(&request.terminal, shell_pid);
        if let Some(previous) = previous {
            self.graces.end_retry(
                &request.terminal,
                previous.as_deref(),
                request.info.keep.as_ref().map(|keep| keep.id.as_str()),
            );
        }
        let matched = (!request.info.again)
            .then(|| self.graces.matching(&request))
            .flatten();
        let full = self
            .open
            .iter()
            .filter(|other| other.terminal == request.terminal)
            .count()
            >= MAX_PER_PANE;
        if full && matched.is_none() {
            return Err("password_request_busy");
        }
        request
            .write_response(&response)
            .map_err(|_| "password_request_closed")?;
        if let Some((grace, shell)) = matched {
            let outcome = request.write_answer(&grace.password, Some((shell, grace.deadline)));
            if let Some(outcome) = outcome {
                let with = RecordAnswer::Grace(grace.source_request.clone());
                request.close_reply();
                self.record_ended(request, outcome, None, Some(with));
                return Ok(AskDisposition::Replied);
            }
            // The grace ended after the opened line was sent. The helper
            // can wait on that same request if the pane still has room.
            self.graces.prune(&request.terminal, shell_pid);
            if full {
                let outcome = request.deliver(Outcome::CommandEnded, None);
                request.close_reply();
                self.record_ended(request, outcome, None, None);
                return Ok(AskDisposition::Replied);
            }
        }
        self.open.push(request);
        Ok(AskDisposition::Pending)
    }

    pub(crate) fn poll_due(&mut self, now: Instant) -> bool {
        if !SUPPORTED && self.open.is_empty() && self.answered.is_empty() && self.graces.is_empty()
        {
            return false;
        }
        if self.next_poll.is_some_and(|next| now < next) {
            return false;
        }
        self.next_poll = Some(now + Duration::from_millis(250));
        self.answered.retain(|(caller, _), _| caller.is_live());
        true
    }

    /// Every opened request leaves through this method. Queue its metadata
    /// after any helper write has finished.
    pub(crate) fn finish(
        &mut self,
        index: usize,
        outcome: Outcome,
        answer: Option<Answer>,
        by: Option<EndedBy>,
        deliver_prompt: impl FnOnce(PasswordDestination, &Password) -> bool,
    ) -> Outcome {
        let mut request = self.open.remove(index);
        let outcome = if let Some(destination) = request.prompt_destination() {
            if let Some(answer) = answer.as_ref().filter(|_| outcome == Outcome::Answered) {
                if deliver_prompt(destination, &answer.password) {
                    self.prompts.answered(&request.terminal, Instant::now());
                    outcome
                } else {
                    Outcome::CommandEnded
                }
            } else {
                outcome
            }
        } else {
            request.deliver(outcome, answer.as_ref().map(|answer| &answer.password))
        };
        request.close_reply();
        let with = answer.map(|answer| RecordAnswer::Person {
            source: answer.with.unwrap_or_default(),
            opened_grace: outcome == Outcome::Answered
                && answer.grace
                && self.graces.open(&request, answer.password),
        });
        self.record_ended(request, outcome, by, with);
        outcome
    }

    fn record_ended(
        &mut self,
        request: OpenRequest,
        outcome: Outcome,
        by: Option<EndedBy>,
        with: Option<RecordAnswer>,
    ) {
        if let (Outcome::Answered, Some(key)) = (outcome, request.retry_key) {
            self.answered.insert(
                (request.caller, key),
                request.info.keep.as_ref().map(|keep| keep.id.clone()),
            );
        }
        if let Some(pane) = request.record_pane {
            self.record
                .append(RecordEntry::ended(request.info, pane, outcome, by, with));
        }
    }

    pub(crate) fn graces_for_terminal(&self, terminal: &str) -> Vec<PasswordGraceInfo> {
        self.graces.projection(terminal)
    }

    pub(crate) fn grace_count(&self, terminal: &TerminalId) -> usize {
        self.graces.count(terminal)
    }

    pub(crate) fn reap_graces(
        &mut self,
        child_pid: impl FnMut(&TerminalId) -> Option<u32>,
    ) -> Vec<TerminalId> {
        self.graces.reap(child_pid)
    }

    pub(crate) fn end_grace(&mut self, id: &str) -> Option<TerminalId> {
        self.graces.end(id)
    }

    pub(crate) fn clear_graces_for_terminal(&mut self, terminal: &TerminalId) {
        self.graces.clear_terminal(terminal);
    }

    pub(crate) fn clear_graces(&mut self) -> Vec<TerminalId> {
        self.graces.clear()
    }
}

fn new_id(prefix: &str) -> Result<String, &'static str> {
    let mut random = [0u8; 12];
    getrandom::fill(&mut random).map_err(|_| "server_unavailable")?;
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    Ok(format!("{prefix}_{token}"))
}

impl OpenRequest {
    pub(crate) fn prompt_destination(&self) -> Option<PasswordDestination> {
        (self.info.at == Some(RequestAt::Prompt)).then_some(PasswordDestination {
            shell: self.shell_identity?,
            foreground: self.caller,
            hidden: true,
        })
    }

    fn close_reply(&self) {
        #[cfg(unix)]
        {
            if let Some(helper) = &self.helper {
                let LocalStream::UdSocket(stream) = &helper.stream;
                let _ = stream.inner().shutdown(std::net::Shutdown::Write);
            }
        }
    }

    pub(crate) fn ended(&mut self, terminal_live: bool) -> Option<Outcome> {
        self.checked_time(terminal_live).err()
    }

    fn checked_time(&mut self, terminal_live: bool) -> Result<Duration, Outcome> {
        let helper = self.helper.as_mut().ok_or(Outcome::CommandEnded)?;
        if !terminal_live
            || !helper.connection_live()
            || !helper.peer.is_live()
            || !self.caller.is_live()
        {
            return Err(Outcome::CommandEnded);
        }
        let now = request_time().map_err(|_| Outcome::Expired)?;
        if now < helper.deadline {
            Ok(now)
        } else {
            Err(Outcome::Expired)
        }
    }

    fn write_response(&mut self, result: &ResponseResult) -> io::Result<()> {
        let helper = self.helper.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut line = serde_json::to_vec(&SuccessResponse {
            id: helper.envelope_id.clone(),
            result: result.clone(),
        })?;
        line.push(b'\n');
        helper.stream.write_all(&line)
    }

    fn deliver(&mut self, outcome: Outcome, password: Option<&Password>) -> Outcome {
        if let Some(password) = password.filter(|_| outcome == Outcome::Answered) {
            return self
                .write_answer(password, None)
                .unwrap_or(Outcome::CommandEnded);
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

    /// A stale grace leaves the helper waiting for a regular answer.
    fn write_answer(
        &mut self,
        password: &Password,
        grace: Option<(ProcessIdentity, Duration)>,
    ) -> Option<Outcome> {
        let result = self.end_result(Outcome::Answered);
        let helper = self.helper.as_ref()?;
        let Ok(output) = password.encode_reply(&helper.envelope_id, &result) else {
            let _ = self.write_response(&self.end_result(Outcome::CommandEnded));
            return Some(Outcome::CommandEnded);
        };
        let shell_live =
            grace.is_none_or(|(shell, _)| self.shell_identity == Some(shell) && shell.is_live());
        // Check again at the write boundary, after producing the JSON line.
        let now = match self.checked_time(true) {
            Ok(now) => now,
            Err(outcome) => {
                drop(output);
                let _ = self.write_response(&self.end_result(outcome));
                return Some(outcome);
            }
        };
        if !shell_live || grace.is_some_and(|(_, deadline)| now >= deadline) {
            return None;
        }
        if self
            .helper
            .as_mut()?
            .stream
            .write_all(output.bytes())
            .is_ok()
        {
            Some(Outcome::Answered)
        } else {
            Some(Outcome::CommandEnded)
        }
    }
}

impl HelperConnection {
    fn connection_live(&mut self) -> bool {
        let mut probe = [0];
        let live = matches!(
            poll_local_stream_read(&mut self.stream, &mut probe),
            Ok(LocalStreamRead::Pending)
        );
        wipe(&mut probe);
        live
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
                helper: Some(HelperConnection {
                    stream: LocalStream::UdSocket(stream.into()),
                    envelope_id: "ask".into(),
                    peer,
                    deadline: request_time().unwrap() + request_lifetime(program),
                }),
                terminal: terminal.clone(),
                shell_pid: peer.pid,
                shell_identity: None,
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
                    keep: None,
                    prompt: String::new(),
                    asked_at: 1,
                    ends_at: Some(1 + request_lifetime(program).as_secs()),
                    at: None,
                    again: false,
                    read: false,
                },
                caller: peer,
                retry_key: Some(RetryKey::Helper([0; 32])),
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
