//! The session record is owned by one worker. A page sees both generations at
//! one point in the append queue, including any completed answers ahead of it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use serde::{Deserialize, Serialize};

use super::{EndedBy, Outcome, PasswordRequestInfo, RequestFacts};
use crate::api::schema::PasswordRequestRecordParams;
use crate::platform::named_file::{open_read, open_readable_log, read_exact_at};

const FILE_NAME: &str = "password-requests.log";
const MAX_BYTES: u64 = 5 * 1024 * 1024;
const CURSOR_VERSION: &str = "1.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct RecordPane {
    pub(crate) pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pane_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecordEntry {
    id: String,
    #[serde(flatten)]
    facts: RequestFacts,
    prompt: String,
    asked_at: u64,
    #[serde(default, skip_serializing_if = "crate::api::schema::is_false")]
    again: bool,
    ended_at: u64,
    #[serde(flatten)]
    pane: RecordPane,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    with: Option<AnswerMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<EndedBy>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum AnswerMethod {
    Typed,
}

impl RecordEntry {
    pub(super) fn ended(
        info: PasswordRequestInfo,
        pane: RecordPane,
        outcome: Outcome,
        by: Option<EndedBy>,
    ) -> Self {
        Self {
            id: info.id,
            facts: info.facts,
            prompt: info.prompt,
            asked_at: info.asked_at,
            again: info.again,
            ended_at: crate::pane::unix_now_secs(),
            pane,
            outcome,
            with: (outcome == Outcome::Answered).then_some(AnswerMethod::Typed),
            by: by.filter(|_| matches!(outcome, Outcome::Answered | Outcome::Declined)),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Record {
    worker: Option<Sender<Job>>,
}

type Page = (Vec<RecordEntry>, Option<String>);

enum Job {
    Append(Box<RecordEntry>),
    Page(Query, Sender<Page>),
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
    pub(crate) fn for_server() -> Self {
        if !super::SUPPORTED {
            return Self::default();
        }
        let dir = crate::session::data_dir();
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
                        Job::Page(query, done) => {
                            let _ = done.send(read_page(&dir, MAX_BYTES, query));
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
            let _ = worker.send(Job::Append(Box::new(entry)));
        }
    }

    /// Wait only at shutdown or before a replacement can open the same files.
    pub(crate) fn drain(&self) {
        if let Some(worker) = &self.worker {
            let (done, result) = mpsc::channel();
            let _ = worker.send(Job::Drain(done));
            let _ = result.recv();
        }
    }

    pub(crate) fn page(&self, params: PasswordRequestRecordParams) -> Option<Page> {
        let query = Query::parse(params)?;
        let Some(worker) = &self.worker else {
            return Some(Page::default());
        };
        let (done, result) = mpsc::channel();
        let _ = worker.send(Job::Page(query, done));
        Some(result.recv().unwrap_or_default())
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

fn read_page(dir: &Path, max_bytes: u64, query: Query) -> Page {
    let Ok(dir) = dir.canonicalize() else {
        return Page::default();
    };
    let current = dir.join(FILE_NAME);
    let mut entries: Vec<RecordEntry> = Vec::new();
    let mut before = query.before.as_deref();

    for path in [&current, &older_path(&current)] {
        let Ok(file) = open_read(path) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file.take(max_bytes).read_to_end(&mut bytes).is_err() {
            continue;
        }
        // An unterminated line may have been left by an interrupted write.
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            continue;
        };
        for line in bytes[..end].rsplit(|byte| *byte == b'\n') {
            let Ok(entry) = serde_json::from_slice::<RecordEntry>(line) else {
                continue;
            };
            if let Some(anchor) = before {
                if anchor == entry.id {
                    before = None;
                }
                continue;
            }
            if query
                .pane_id
                .as_ref()
                .is_some_and(|pane| pane != &entry.pane.pane_id)
            {
                continue;
            }
            if entries.len() == query.limit {
                // Anchoring by request ID keeps the boundary stable as the
                // current file becomes the older file. If the anchor is gone,
                // everything before it was lost with that generation.
                let next = entries
                    .last()
                    .map(|entry| format!("{CURSOR_VERSION}{}", entry.id));
                return (entries, next);
            }
            entries.push(entry);
        }
    }
    (entries, None)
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
            read_page(&dir.0, limit, query),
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
            read_page(&dir.0, MAX_BYTES, query),
            (vec![entry(3), entry(1)], None)
        );
    }
}
