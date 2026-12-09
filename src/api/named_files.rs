mod finder;
mod open;
pub(crate) mod policy;
mod policy_cache;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use super::schema::{
    Method, NamedFileLocation, NamedFileMark, NamedFilePart, NamedFilesCapability, PaneReadParams,
    ReadFormat, Request, ResponseResult, SuccessResponse,
};
use crate::{api::ApiRequestSender, config::NamedFilesConfig, pane::PaneProcessProbe};

pub(super) use open::{handle_chunk, handle_open};
use policy::Folders;
pub(crate) use policy::ListedFile;
use policy_cache::{PolicyWorker, SnapshotCell};

const MAX_MARKS: usize = 512;
const MAX_CANDIDATES: usize = 1024;
const MAX_PANE_FILES: usize = 4096;
const MAX_CACHED_ANSWERS: usize = 4096;
const ANSWER_TTL: Duration = Duration::from_secs(2);
const DISK_WORK_BUDGET: Duration = Duration::from_millis(250);

pub(crate) fn capability() -> NamedFilesCapability {
    NamedFilesCapability {
        chunk_bytes: open::CHUNK_BYTES as u64,
        max_bytes: open::MAX_BYTES,
    }
}

#[derive(Clone, Default)]
pub(crate) struct SharedNamedFiles {
    listing: Arc<RwLock<Arc<Listing>>>,
    access: Arc<open::OpenState>,
    policy_worker: PolicyWorker,
}

impl SharedNamedFiles {
    pub(crate) fn new(config: NamedFilesConfig) -> Self {
        Self {
            listing: Arc::new(RwLock::new(Arc::new(Listing {
                config,
                ..Listing::default()
            }))),
            access: Arc::default(),
            policy_worker: PolicyWorker::default(),
        }
    }

    pub(crate) fn apply_reloaded_config(&self, config: &NamedFilesConfig) {
        let mut current = self.listing.write().unwrap_or_else(PoisonError::into_inner);
        *current = Arc::new(Listing {
            config: config.clone(),
            ..Listing::default()
        });
        drop(current);
        self.policy_worker.reload();
    }

    pub(crate) fn start_policy_worker(&self) {
        self.policy_worker.start(&self.listing);
    }

    pub(super) fn wait_for_reloaded_policy(&self) {
        if self.policy_worker.started() {
            let current = self.current();
            if current.config.enabled {
                current.policy.wait_for_initial();
            }
        }
    }

    fn current(&self) -> Arc<Listing> {
        self.listing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn enabled(&self) -> bool {
        self.current().config.enabled
    }

    pub(super) fn max_export_bytes(&self) -> u64 {
        self.access.max_bytes
    }
}

/// In-process return channel for the pane read. The app captures the
/// pre-continuation window and owned inputs for querying the pane folders.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReadCapture(Arc<OnceLock<ReadContext>>);

impl PartialEq for ReadCapture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ReadCapture {}

#[derive(Debug)]
struct ReadContext {
    full_text: String,
    folders: PaneProcessProbe,
    initial_cwd: Option<PathBuf>,
    table: Weak<PaneFiles>,
}

impl ReadCapture {
    pub(crate) fn record(
        &self,
        full_text: String,
        folders: PaneProcessProbe,
        initial_cwd: Option<PathBuf>,
        table: &Arc<PaneFiles>,
    ) {
        let _ = self.0.set(ReadContext {
            full_text,
            folders,
            initial_cwd,
            table: Arc::downgrade(table),
        });
    }
}

pub(super) fn handle_read(
    id: String,
    mut params: PaneReadParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let capture = ReadCapture::default();
    params.named_files_capture = Some(capture.clone());
    // A text read can wait for alternate-screen harvesting and restoration.
    // Keep the same app response wait as an ordinary pane read.
    let response = super::server::dispatch_to_app_with_timeout(
        Request {
            id,
            method: Method::PaneRead(params),
        },
        api_tx,
        None,
    );
    let Some(context) = capture.0.get() else {
        return response;
    };
    let Ok(mut reply) = serde_json::from_str::<SuccessResponse>(&response) else {
        return response;
    };
    let ResponseResult::PaneRead { read } = &mut reply.result else {
        return response;
    };
    let listing = shared.current();
    if !listing.config.enabled {
        return response;
    }
    // Alternate-screen harvesting can replace the original window before
    // replying. In that case it clears continuity and supplies its own text.
    let text = if read.continued.is_some() {
        &context.full_text
    } else {
        &read.text
    };
    read.files = Some(listing.list(text, read.format, context));
    serde_json::to_string(&reply).unwrap_or(response)
}

#[derive(Default)]
struct Listing {
    config: NamedFilesConfig,
    policy: SnapshotCell,
}

impl Listing {
    fn list(&self, text: &str, format: ReadFormat, context: &ReadContext) -> Vec<NamedFileMark> {
        let Some(policy) = self.policy.get() else {
            return Vec::new();
        };
        let mut read = None;
        let found = find_marks(text, format, |path| {
            let read = read.get_or_insert_with(|| {
                let started = Instant::now();
                let (foreground, pane) = context.folders.read_folders();
                let folders = Arc::new(Folders {
                    foreground,
                    pane: pane.or_else(|| context.initial_cwd.clone()),
                });
                let mut read = ReadAnswers::new(&policy.answers, folders);
                read.disk_spent = started.elapsed();
                read
            });
            read.answer(path, Instant::now, |folders| {
                policy.policy.resolve(path, folders)
            })
        });

        // Closing a pane can drop the table while the connection is doing I/O.
        context
            .table
            .upgrade()
            .map_or_else(Vec::new, |table| table.publish(found))
    }
}

type ConfirmedMark = (Arc<ListedFile>, NamedFilePart, Option<NamedFileLocation>);

struct BudgetExhausted;

fn find_marks(
    text: &str,
    format: ReadFormat,
    mut answer: impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Vec<ConfirmedMark> {
    let rows: Vec<_> = text.split('\n').collect();
    let mut found = Vec::new();
    'rows: for (line, row) in rows.into_iter().enumerate().rev() {
        let plain;
        let row = if format == ReadFormat::Ansi && row.contains('\x1b') {
            plain = crate::pane::strip_ansi(row);
            &plain
        } else {
            row
        };
        let bounded = finder::bounded_row(row);
        let mut next_position = None;
        for group in finder::alternatives(row).into_iter().rev() {
            for candidate in group.candidates() {
                let file = match answer(candidate.path) {
                    Ok(Some(file)) => file,
                    Ok(None) => continue,
                    Err(BudgetExhausted) => break 'rows,
                };
                let (next_byte, next_utf16) = next_position
                    .unwrap_or_else(|| (bounded.len(), bounded.encode_utf16().count()));
                let text = &row[candidate.bytes.clone()];
                let end = next_utf16 - row[candidate.bytes.end..next_byte].encode_utf16().count();
                let start = end - text.encode_utf16().count();
                next_position = Some((candidate.bytes.start, start));
                let part = NamedFilePart {
                    line,
                    start,
                    end,
                    text: text.to_owned(),
                };
                found.push((file, part, candidate.at));
                if found.len() == MAX_MARKS {
                    break 'rows;
                }
                break;
            }
        }
    }
    found.reverse();
    found
}

struct ReadAnswers<'a> {
    cache: &'a Mutex<DiskAnswers>,
    folders: Arc<Folders>,
    seen: HashMap<Box<str>, Option<Arc<ListedFile>>>,
    lookups_left: usize,
    disk_spent: Duration,
}

impl<'a> ReadAnswers<'a> {
    fn new(cache: &'a Mutex<DiskAnswers>, folders: Arc<Folders>) -> Self {
        Self {
            cache,
            folders,
            seen: HashMap::new(),
            lookups_left: MAX_CANDIDATES,
            disk_spent: Duration::ZERO,
        }
    }

    fn answer(
        &mut self,
        path: &str,
        now: impl Fn() -> Instant,
        resolve: impl FnOnce(&Folders) -> Option<ListedFile>,
    ) -> Result<Option<Arc<ListedFile>>, BudgetExhausted> {
        if let Some(answer) = self.seen.get(path) {
            return Ok(answer.clone());
        }
        let key = CacheKey {
            path: path.into(),
            folders: self.folders.clone(),
        };
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key);
        let answer = if let Some(answer) = cached {
            answer
        } else {
            if self.lookups_left == 0 || self.disk_spent >= DISK_WORK_BUDGET {
                return Err(BudgetExhausted);
            }
            self.lookups_left -= 1;
            let start = now();
            let answer = resolve(&self.folders).map(Arc::new);
            self.disk_spent += now().saturating_duration_since(start);
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remember(key, answer.clone());
            answer
        };
        self.seen.insert(path.into(), answer.clone());
        Ok(answer)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: Box<str>,
    folders: Arc<Folders>,
}

#[derive(Default)]
struct DiskAnswers {
    by_key: HashMap<CacheKey, Option<Arc<ListedFile>>>,
    oldest_first: VecDeque<(Instant, CacheKey)>,
}

impl DiskAnswers {
    fn get(&mut self, key: &CacheKey) -> Option<Option<Arc<ListedFile>>> {
        self.expire(Instant::now());
        self.by_key.get(key).cloned()
    }

    fn remember(&mut self, key: CacheKey, answer: Option<Arc<ListedFile>>) {
        let now = Instant::now();
        self.expire(now);
        if self.by_key.contains_key(&key) {
            return;
        }
        if self.by_key.len() == MAX_CACHED_ANSWERS {
            self.drop_oldest();
        }
        self.oldest_first.push_back((now + ANSWER_TTL, key.clone()));
        self.by_key.insert(key, answer);
    }

    fn expire(&mut self, now: Instant) {
        while self
            .oldest_first
            .front()
            .is_some_and(|(expires, _)| now >= *expires)
        {
            self.drop_oldest();
        }
    }

    fn drop_oldest(&mut self) {
        if let Some((_, key)) = self.oldest_first.pop_front() {
            self.by_key.remove(&key);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct PaneFiles(Mutex<IdTable>);

impl PaneFiles {
    fn publish(&self, found: Vec<ConfirmedMark>) -> Vec<NamedFileMark> {
        let mut table = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let marks: Vec<_> = found
            .into_iter()
            .filter_map(|(file, part, at)| {
                Some(NamedFileMark {
                    id: table.remember(file)?,
                    parts: vec![part],
                    at,
                })
            })
            .collect();
        table.evict_oldest_except(marks.iter().map(|mark| mark.id.as_str()));
        marks
    }

    pub(crate) fn lookup(&self, file_id: &str) -> Option<ListedFile> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_id
            .get(file_id)
            .map(|file| (**file).clone())
    }
}

#[derive(Debug, Default)]
struct IdTable {
    by_id: HashMap<String, Arc<ListedFile>>,
    by_path: HashMap<PathBuf, String>,
    oldest_first: VecDeque<String>,
}

impl IdTable {
    fn remember(&mut self, file: Arc<ListedFile>) -> Option<String> {
        if let Some(id) = self.by_path.get(&file.canonical) {
            if let Some(stored) = self.by_id.get_mut(id) {
                *stored = file;
            }
            return Some(id.clone());
        }
        let id = loop {
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random).ok()?;
            let id = format!("f_{}", URL_SAFE_NO_PAD.encode(random));
            if !self.by_id.contains_key(&id) {
                break id;
            }
        };
        self.by_path.insert(file.canonical.clone(), id.clone());
        self.oldest_first.push_back(id.clone());
        self.by_id.insert(id.clone(), file);
        Some(id)
    }

    fn evict_oldest_except<'a>(&mut self, published: impl Iterator<Item = &'a str>) {
        let mut excess = self.by_id.len().saturating_sub(MAX_PANE_FILES);
        if excess == 0 {
            return;
        }
        let published: HashSet<_> = published.collect();
        self.oldest_first.retain(|id| {
            if excess == 0 || published.contains(id.as_str()) {
                return true;
            }
            if let Some(file) = self.by_id.remove(id) {
                self.by_path.remove(&file.canonical);
                excess -= 1;
            }
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn listed(canonical: &str, spelling: &str) -> Arc<ListedFile> {
        Arc::new(ListedFile {
            canonical: canonical.into(),
            spelling: spelling.into(),
        })
    }

    fn mark(line: usize, file: Arc<ListedFile>) -> ConfirmedMark {
        let text = file.spelling.display().to_string();
        let end = text.encode_utf16().count();
        (
            file,
            NamedFilePart {
                line,
                start: 0,
                end,
                text,
            },
            None,
        )
    }

    #[test]
    fn named_files_disk_budget_stops_between_new_confirmations() {
        let cache = Mutex::new(DiskAnswers::default());
        let folders = Arc::new(Folders {
            foreground: None,
            pane: None,
        });
        let clock = Cell::new(Instant::now());
        let looked_up = Cell::new(0);
        let text = "first.md\nsecond.md\nthird.md\nfourth.md";
        let poll = || {
            let mut answers = ReadAnswers::new(&cache, folders.clone());
            find_marks(text, ReadFormat::Text, |path| {
                answers.answer(
                    path,
                    || clock.get(),
                    |_| {
                        clock.set(clock.get() + Duration::from_millis(125));
                        looked_up.set(looked_up.get() + 1);
                        Some(ListedFile {
                            canonical: path.into(),
                            spelling: path.into(),
                        })
                    },
                )
            })
            .into_iter()
            .map(|(_, part, _)| part.text)
            .collect::<Vec<_>>()
        };
        assert_eq!(poll(), ["third.md", "fourth.md"]);
        assert_eq!(looked_up.get(), 2);
        assert_eq!(poll(), ["first.md", "second.md", "third.md", "fourth.md"]);
        assert_eq!(looked_up.get(), 4);
    }

    #[test]
    fn named_files_distinct_lookup_limit_keeps_newest_rows_and_reuses_misses() {
        let cache = Mutex::new(DiskAnswers::default());
        let folders = Arc::new(Folders {
            foreground: None,
            pane: None,
        });
        let mut answers = ReadAnswers::new(&cache, folders);
        answers.lookups_left = 2;
        let now = Instant::now();
        let mut looked_up = Vec::new();
        let marks = find_marks(
            "older.md\nreport.md\nmissing.md missing.md missing.md",
            ReadFormat::Text,
            |path| {
                answers.answer(
                    path,
                    || now,
                    |_| {
                        looked_up.push(path.to_owned());
                        (path != "missing.md").then(|| ListedFile {
                            canonical: path.into(),
                            spelling: path.into(),
                        })
                    },
                )
            },
        );
        assert_eq!(looked_up, ["missing.md", "report.md"]);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].1.text, "report.md");
        assert_eq!(marks[0].1.line, 1);
    }

    #[test]
    fn named_files_keeps_every_id_published_in_a_full_table_batch() {
        let table = PaneFiles::default();
        let initial = table.publish(
            (0..MAX_PANE_FILES)
                .map(|index| {
                    let path = format!("report-{index}.md");
                    mark(index, listed(&path, &path))
                })
                .collect(),
        );
        assert_eq!(initial.len(), MAX_PANE_FILES);
        let reply = table.publish(vec![
            mark(0, listed("report-0.md", "alias.md")),
            mark(1, listed("new.md", "new.md")),
            mark(2, listed("report-0.md", "new-alias.md")),
        ]);
        assert_eq!(reply.len(), 3);
        assert_eq!(reply[0].id, initial[0].id);
        assert_eq!(reply[2].id, initial[0].id);
        assert!(reply.iter().all(|mark| table.lookup(&mark.id).is_some()));
        assert!(table.lookup(&initial[1].id).is_none());
        assert_eq!(table.0.lock().unwrap().by_id.len(), MAX_PANE_FILES);
    }

    #[test]
    fn named_files_reused_id_returns_latest_spelling() {
        let table = PaneFiles::default();
        let first = table.publish(vec![mark(0, listed("report.md", "old-alias.md"))]);
        let second = table.publish(vec![
            mark(0, listed("report.md", "old-alias.md")),
            mark(1, listed("report.md", "new-alias.md")),
        ]);
        assert_eq!(second[0].id, first[0].id);
        assert_eq!(second[1].id, first[0].id);
        let record = table.lookup(&first[0].id).unwrap();
        assert_eq!(record.canonical, PathBuf::from("report.md"));
        assert_eq!(record.spelling, PathBuf::from("new-alias.md"));
    }

    #[test]
    fn named_files_ids_are_pane_local_and_retire_in_listing_order() {
        let table = PaneFiles::default();
        let other = PaneFiles::default();
        let file = |index| {
            Arc::new(ListedFile {
                canonical: PathBuf::from(format!("report-{index}.md")),
                spelling: PathBuf::from(format!("alias-{index}.md")),
            })
        };

        let id = table.0.lock().unwrap().remember(file(0)).unwrap();
        assert_eq!(table.lookup(&id).as_ref(), Some(file(0).as_ref()));
        assert!(other.lookup(&id).is_none());
        assert_ne!(other.0.lock().unwrap().remember(file(0)).unwrap(), id);
        {
            let mut entries = table.0.lock().unwrap();
            for index in 1..MAX_PANE_FILES {
                entries.remember(file(index)).unwrap();
            }
            assert_eq!(entries.remember(file(0)).unwrap(), id);
            let newest = entries.remember(file(MAX_PANE_FILES)).unwrap();
            entries.evict_oldest_except(std::iter::once(newest.as_str()));
        }
        assert!(table.lookup(&id).is_none());
        assert_ne!(table.0.lock().unwrap().remember(file(0)).unwrap(), id);
    }
}
