//! The session record is owned by one worker. A page sees both generations at
//! one point in the append queue, including any completed answers ahead of it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{EndedBy, Outcome, PasswordRequestInfo, RequestAt, RequestFacts};
use crate::api::schema::{PasswordAnswerSource, PasswordRequestRecordParams, SignInKind};
use crate::platform::named_file::{open_read, open_readable_log, read_exact_at};

const FILE_NAME: &str = "password-requests.log";
const MAX_BYTES: u64 = 5 * 1024 * 1024;
const CURSOR_VERSION: &str = "1.";
const WORKER_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct RecordPane {
    pub(crate) pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pane_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum RecordEntry {
    SignIn(Box<SignInRecordEntry>),
    Password(Box<PasswordRecordEntry>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SignInRecordEntry {
    id: String,
    asks: SignInKind,
    checked: bool,
    requester: SignInRecordRequester,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(default, skip_serializing_if = "crate::api::schema::is_false")]
    command_cut: bool,
    secret: SignInRecordSecret,
    asked_at: u64,
    ended_at: u64,
    pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pane_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    with: Option<PasswordAnswerSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<RecordActor>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
struct SignInRecordRequester {
    program: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    system: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
struct SignInRecordSecret {
    name: String,
    sign_in: SignInRecordTarget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
struct SignInRecordTarget {
    site: String,
    code_back: bool,
    path: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordRecordEntry {
    id: String,
    #[serde(flatten)]
    facts: RequestFacts,
    prompt: String,
    asked_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<RequestAt>,
    #[serde(default, skip_serializing_if = "crate::api::schema::is_false")]
    again: bool,
    ended_at: u64,
    #[serde(flatten)]
    pane: RecordPane,
    outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    with: Option<String>,
    #[serde(default, skip_serializing_if = "crate::api::schema::is_false")]
    opened_grace: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    grace_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<RecordActor>,
}

pub(super) enum RecordAnswer {
    Person {
        source: PasswordAnswerSource,
        opened_grace: bool,
    },
    Grace(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
struct RecordActor {
    tier: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

impl From<EndedBy> for RecordActor {
    fn from(actor: EndedBy) -> Self {
        let (tier, label) = match actor {
            EndedBy::Managing => ("managing", None),
            EndedBy::Limited { label } => ("limited", label),
        };
        Self {
            tier: tier.into(),
            label,
        }
    }
}

impl RecordEntry {
    pub(super) fn ended(
        info: PasswordRequestInfo,
        pane: RecordPane,
        outcome: Outcome,
        by: Option<EndedBy>,
        answer: Option<RecordAnswer>,
    ) -> Self {
        let by = by
            .filter(|_| matches!(outcome, Outcome::Answered | Outcome::Declined))
            .map(RecordActor::from);
        let ended_at = crate::pane::unix_now_secs();
        if let Some((secret, sign_in)) = info
            .facts
            .secret
            .as_ref()
            .and_then(|secret| Some((secret, secret.sign_in.as_ref()?)))
        {
            return Self::SignIn(Box::new(SignInRecordEntry {
                id: info.id,
                asks: SignInKind::SignIn,
                checked: info.facts.checked,
                requester: SignInRecordRequester {
                    program: info.facts.requester.program,
                    path: info.facts.requester.path,
                    system: info.facts.requester.system,
                },
                command: info.facts.command,
                command_cut: info.facts.command_cut,
                secret: SignInRecordSecret {
                    name: secret.name.clone(),
                    sign_in: SignInRecordTarget {
                        site: sign_in.site.clone(),
                        code_back: sign_in.code_back,
                        path: sign_in.program.path.clone(),
                        cwd: sign_in.program.cwd.clone(),
                        project: sign_in.program.project.clone(),
                    },
                },
                asked_at: info.asked_at,
                ended_at,
                pane_id: pane.pane_id,
                pane_label: pane.pane_label,
                agent: pane.agent,
                outcome,
                with: (outcome == Outcome::Answered).then_some(PasswordAnswerSource::Typed),
                by,
            }));
        }
        let (with, opened_grace, grace_of) = match answer.filter(|_| outcome == Outcome::Answered) {
            Some(RecordAnswer::Person {
                source,
                opened_grace,
            }) => {
                let source = match source {
                    PasswordAnswerSource::Typed => "typed",
                    PasswordAnswerSource::Kept => "kept",
                };
                (Some(source.into()), opened_grace, None)
            }
            Some(RecordAnswer::Grace(id)) => (Some("grace".into()), false, Some(id)),
            None => (None, false, None),
        };
        Self::Password(Box::new(PasswordRecordEntry {
            id: info.id,
            facts: info.facts,
            prompt: info.prompt,
            asked_at: info.asked_at,
            at: info.at,
            again: info.again,
            ended_at,
            pane,
            outcome: match outcome {
                Outcome::Answered => "answered",
                Outcome::Declined => "declined",
                Outcome::Expired => "expired",
                Outcome::CommandEnded => "command_ended",
                Outcome::ServerEnded => "server_ended",
            }
            .into(),
            with,
            opened_grace,
            grace_of,
            by,
        }))
    }

    fn id(&self) -> &str {
        match self {
            Self::SignIn(entry) => &entry.id,
            Self::Password(entry) => &entry.id,
        }
    }

    fn pane_id(&self) -> &str {
        match self {
            Self::SignIn(entry) => &entry.pane_id,
            Self::Password(entry) => &entry.pane.pane_id,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Record {
    worker: Option<Sender<Job>>,
}

type Page = (Vec<RecordEntry>, Option<String>);

pub(crate) enum RecordPageError {
    InvalidParams,
    Unavailable,
}

enum Job {
    Append(RecordEntry),
    Page(Query, Instant, Sender<io::Result<Page>>),
    Drain(Sender<()>),
}

struct Query {
    pane_id: Option<String>,
    limit: usize,
    before: Option<String>,
}

impl Query {
    fn parse(params: PasswordRequestRecordParams) -> Option<Self> {
        let limit = params.limit.unwrap_or(50);
        if !(1..=200).contains(&limit) {
            return None;
        }
        let before = match params.before {
            Some(cursor) => {
                let anchor = cursor.strip_prefix(CURSOR_VERSION)?;
                let token = anchor.strip_prefix("pr_")?;
                if token.len() < 16
                    || !token
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                {
                    return None;
                }
                Some(anchor.to_owned())
            }
            None => None,
        };
        Some(Self {
            pane_id: params.pane_id,
            limit,
            before,
        })
    }
}

impl Record {
    #[cfg(test)]
    pub(crate) fn stalled_worker_for_test() -> (Self, impl FnOnce()) {
        let (worker, jobs) = mpsc::channel();
        (
            Self {
                worker: Some(worker),
            },
            move || drop(jobs),
        )
    }

    pub(crate) fn for_server() -> Self {
        if !super::SUPPORTED {
            return Self::default();
        }
        Self::at(crate::session::data_dir())
    }

    pub(crate) fn at(dir: std::path::PathBuf) -> Self {
        let (worker, jobs) = mpsc::channel();
        match std::thread::Builder::new()
            .name("herdr-password-record".into())
            .spawn(move || {
                let path = dir.join(FILE_NAME);
                let mut warned = false;
                for job in jobs {
                    match job {
                        Job::Append(entry) => {
                            let failure = append(&path, MAX_BYTES, &entry).err();
                            if let Some(error) = failure.filter(|_| !warned) {
                                tracing::warn!(%error, "could not write password request record");
                                warned = true;
                            }
                        }
                        Job::Page(query, deadline, done) => {
                            if Instant::now() < deadline {
                                let _ = done.send(read_page(&dir, MAX_BYTES, query));
                            }
                        }
                        Job::Drain(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            }) {
            Ok(_) => Self {
                worker: Some(worker),
            },
            Err(error) => {
                tracing::warn!(%error, "could not start password request record worker");
                Self::default()
            }
        }
    }

    pub(super) fn append(&self, entry: RecordEntry) {
        if let Some(worker) = &self.worker {
            let _ = worker.send(Job::Append(entry));
        }
    }

    /// False means the worker could still be writing at the deadline.
    pub(crate) fn drain(&self) -> bool {
        let Some(worker) = &self.worker else {
            return true;
        };
        let (done, result) = mpsc::channel();
        worker.send(Job::Drain(done)).is_err()
            || result.recv_timeout(WORKER_WAIT) != Err(RecvTimeoutError::Timeout)
    }

    pub(crate) fn page(
        &self,
        params: PasswordRequestRecordParams,
    ) -> Result<Page, RecordPageError> {
        let query = Query::parse(params).ok_or(RecordPageError::InvalidParams)?;
        let worker = self.worker.as_ref().ok_or(RecordPageError::Unavailable)?;
        let (done, result) = mpsc::channel();
        let deadline = Instant::now() + WORKER_WAIT;
        worker
            .send(Job::Page(query, deadline, done))
            .map_err(|_| RecordPageError::Unavailable)?;
        result
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| RecordPageError::Unavailable)?
            .map_err(|_| RecordPageError::Unavailable)
    }
}

fn append(path: &Path, max_bytes: u64, entry: &RecordEntry) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(entry)?;
    bytes.push(b'\n');
    let len = bytes.len() as u64;
    if len > max_bytes {
        return Err(io::Error::other(
            "password request record entry exceeds size limit",
        ));
    }
    let mut file = open_readable_log(path)?;
    let mut start = file.metadata()?.len();
    if start <= max_bytes {
        start = discard_partial_line(&file, start)?;
    }
    if start.saturating_add(len) > max_bytes {
        drop(file);
        std::fs::rename(path, older_path(path))?;
        file = open_readable_log(path)?;
        start = 0;
    }
    if let Err(error) = file.write_all(&bytes) {
        let _ = file.set_len(start);
        return Err(error);
    }
    Ok(())
}

fn discard_partial_line(file: &File, len: u64) -> io::Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    let mut last = [0];
    read_exact_at(file, &mut last, len - 1)?;
    if last == [b'\n'] {
        return Ok(len);
    }
    let mut bytes = vec![0; len as usize];
    read_exact_at(file, &mut bytes, 0)?;
    let complete = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1) as u64;
    file.set_len(complete)?;
    Ok(complete)
}

fn read_page(dir: &Path, max_bytes: u64, query: Query) -> io::Result<Page> {
    let dir = match dir.canonicalize() {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Page::default()),
        Err(error) => return Err(error),
    };
    let current = dir.join(FILE_NAME);
    let mut entries: Vec<RecordEntry> = Vec::new();
    let mut before = query.before.as_deref();

    for path in [&current, &older_path(&current)] {
        let file = match open_read(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(max_bytes).read_to_end(&mut bytes)?;
        // An unterminated line may have been left by an interrupted write.
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            continue;
        };
        for line in bytes[..end].rsplit(|byte| *byte == b'\n') {
            let Ok(entry) = serde_json::from_slice::<RecordEntry>(line) else {
                continue;
            };
            if let Some(anchor) = before {
                if anchor == entry.id() {
                    before = None;
                }
                continue;
            }
            if query
                .pane_id
                .as_ref()
                .is_some_and(|pane| pane != entry.pane_id())
            {
                continue;
            }
            if entries.len() == query.limit {
                // Anchoring by request ID keeps the boundary stable as the
                // current file becomes the older file. If the anchor is gone,
                // everything before it was lost with that generation.
                let next = entries
                    .last()
                    .map(|entry| format!("{CURSOR_VERSION}{}", entry.id()));
                return Ok((entries, next));
            }
            entries.push(entry);
        }
    }
    Ok((entries, None))
}

fn older_path(path: &Path) -> PathBuf {
    path.with_extension("log.1")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "password-record-{}-{}",
                std::process::id(),
                time::OffsetDateTime::now_utc().unix_timestamp_nanos()
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn entry(n: u8) -> RecordEntry {
        serde_json::from_value(serde_json::json!({
            "id": format!("pr_{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([n; 12])),
            "pane_id": "w1:p1", "asks": "other", "checked": false, "unknown": ["caller"],
            "requester": {"program": "fixture", "system": false}, "prompt": "fixture",
            "asked_at": 1, "ended_at": 2, "outcome": "expired",
        }))
        .unwrap()
    }

    #[test]
    fn drain_returns_while_the_record_worker_is_stalled() {
        let (record, release_worker) = Record::stalled_worker_for_test();
        let (done, completion) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = done.send(record.drain());
            });
            let result = completion.recv_timeout(Duration::from_secs(3));
            release_worker();
            assert!(!result.expect("drain must return while the worker still holds the barrier"));
        });
    }

    #[test]
    fn rotation_keeps_one_private_older_generation() {
        let dir = TestDir::new();
        let current = dir.0.join(FILE_NAME);
        let limit = (serde_json::to_vec(&entry(1)).unwrap().len() as u64 + 1) * 2;
        for n in 1..=5 {
            append(&current, limit, &entry(n)).unwrap();
        }

        let older = older_path(&current);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
        for path in [&current, &older] {
            let meta = path.metadata().unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            assert!(meta.len() <= limit);
        }
        assert_eq!(older.metadata().unwrap().len(), limit);
        let query = Query::parse(PasswordRequestRecordParams::default()).unwrap();
        assert_eq!(
            read_page(&dir.0, limit, query).unwrap(),
            (vec![entry(5), entry(4), entry(3)], None)
        );
    }

    #[test]
    fn a_write_after_a_partial_line_keeps_the_next_record_readable() {
        let dir = TestDir::new();
        let current = dir.0.join(FILE_NAME);
        append(&current, MAX_BYTES, &entry(1)).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&current).unwrap();
        serde_json::to_writer(&mut file, &entry(2)).unwrap();
        drop(file);
        append(&current, MAX_BYTES, &entry(3)).unwrap();

        let query = Query::parse(PasswordRequestRecordParams::default()).unwrap();
        assert_eq!(
            read_page(&dir.0, MAX_BYTES, query).unwrap(),
            (vec![entry(3), entry(1)], None)
        );
    }
}
