mod finder;
pub(crate) mod policy;

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use super::schema::{
    Method, NamedFileMark, NamedFilePart, NamedFilesCapability, PaneReadParams, ReadFormat,
    Request, ResponseResult, SuccessResponse,
};
use crate::{api::ApiRequestSender, config::NamedFilesConfig, pane::PaneProcessProbe};

pub(crate) use policy::ListedFile;
use policy::{Folders, Policy};

const MAX_MARKS: usize = 512;
const MAX_CANDIDATES: usize = 1024;
const MAX_PANE_FILES: usize = 4096;
const MAX_CACHED_ANSWERS: usize = 4096;
const ANSWER_TTL: Duration = Duration::from_secs(2);

pub(crate) fn capability() -> NamedFilesCapability {
    NamedFilesCapability {
        chunk_bytes: super::attachment::MAX_ATTACHMENT_BYTES as u64,
        max_bytes: super::attachment::MAX_UPLOAD_BYTES,
    }
}

#[derive(Clone, Default)]
pub(crate) struct SharedNamedFiles(Arc<RwLock<Arc<Listing>>>);

impl SharedNamedFiles {
    pub(crate) fn new(config: NamedFilesConfig) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(Listing {
            config,
            ..Listing::default()
        }))))
    }

    pub(crate) fn apply_reloaded_config(&self, config: &NamedFilesConfig) {
        let mut current = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if current.config != *config {
            *current = Arc::new(Listing {
                config: config.clone(),
                ..Listing::default()
            });
        }
    }

    fn current(&self) -> Arc<Listing> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn enabled(&self) -> bool {
        self.current().config.enabled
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
    answers: Mutex<DiskAnswers>,
}

impl Listing {
    fn list(&self, text: &str, format: ReadFormat, context: &ReadContext) -> Vec<NamedFileMark> {
        let folders = OnceLock::new();
        // A warm read has no need to canonicalize roots or compile globs.
        let policy = OnceLock::new();
        let mut found = Vec::new();
        let mut candidates_left = MAX_CANDIDATES;
        for (line, row) in text.split('\n').enumerate() {
            let plain;
            let row = if format == ReadFormat::Ansi && row.contains('\x1b') {
                plain = crate::pane::strip_ansi(row);
                &plain
            } else {
                row
            };
            let mut previous_end = 0;
            let mut previous_utf16 = 0;
            for candidate in finder::candidates(row).take(candidates_left) {
                candidates_left -= 1;
                let folders = folders.get_or_init(|| {
                    let (foreground, pane) = context.folders.read_folders();
                    Arc::new(Folders {
                        foreground,
                        pane: pane.or_else(|| context.initial_cwd.clone()),
                    })
                });
                let key = CacheKey {
                    path: candidate.path.into(),
                    folders: folders.clone(),
                };
                let Some(file) = self.answer(key, &policy) else {
                    continue;
                };
                let covered = &row[candidate.bytes.clone()];
                let start = previous_utf16
                    + row[previous_end..candidate.bytes.start]
                        .encode_utf16()
                        .count();
                let end = start + covered.encode_utf16().count();
                previous_utf16 = end;
                previous_end = candidate.bytes.end;
                let part = NamedFilePart {
                    line,
                    start,
                    end,
                    text: covered.to_owned(),
                };
                found.push((file, part, candidate.at));
                if found.len() == MAX_MARKS {
                    break;
                }
            }
            if found.len() == MAX_MARKS || candidates_left == 0 {
                break;
            }
        }

        // Acquire the pane's table only after confirming the candidates.
        // Closing the pane can drop it while the connection is doing I/O.
        let Some(table) = context.table.upgrade() else {
            return Vec::new();
        };
        let mut table = table.0.lock().unwrap_or_else(PoisonError::into_inner);
        found
            .into_iter()
            .filter_map(|(file, part, at)| {
                Some(NamedFileMark {
                    id: table.remember(file)?,
                    parts: vec![part],
                    at,
                })
            })
            .collect()
    }

    fn answer(&self, key: CacheKey, policy: &OnceLock<Policy>) -> Option<Arc<ListedFile>> {
        if let Some(answer) = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return answer;
        }
        let answer = policy
            .get_or_init(|| Policy::for_server(&self.config))
            .resolve(&key.path, &key.folders)
            .map(Arc::new);
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remember(key, answer.clone());
        answer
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
        if self.by_id.len() == MAX_PANE_FILES {
            if let Some(evicted) = self.oldest_first.pop_front() {
                if let Some(file) = self.by_id.remove(&evicted) {
                    self.by_path.remove(&file.canonical);
                }
            }
        }
        self.by_path.insert(file.canonical.clone(), id.clone());
        self.oldest_first.push_back(id.clone());
        self.by_id.insert(id.clone(), file);
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            entries.remember(file(MAX_PANE_FILES)).unwrap();
        }
        assert!(table.lookup(&id).is_none());
        assert_ne!(table.0.lock().unwrap().remember(file(0)).unwrap(), id);
    }
}
