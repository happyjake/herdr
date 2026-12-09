mod finder;
mod open;
pub(crate) mod policy;
mod policy_cache;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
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
    read.files = Some(listing.list(text, read.format, read.cols, context));
    serde_json::to_string(&reply).unwrap_or(response)
}

#[derive(Default)]
struct Listing {
    config: NamedFilesConfig,
    policy: SnapshotCell,
}

impl Listing {
    fn list(
        &self,
        text: &str,
        format: ReadFormat,
        cols: Option<u16>,
        context: &ReadContext,
    ) -> Vec<NamedFileMark> {
        let Some(policy) = self.policy.get() else {
            return Vec::new();
        };
        let mut read = None;
        let found = find_marks(text, format, cols, |path| {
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

type ConfirmedMark = (
    Arc<ListedFile>,
    Vec<NamedFilePart>,
    Option<NamedFileLocation>,
);

struct BudgetExhausted;

fn find_marks(
    text: &str,
    format: ReadFormat,
    cols: Option<u16>,
    mut answer: impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Vec<ConfirmedMark> {
    let rows: Vec<_> = text
        .split('\n')
        .map(|row| {
            if format == ReadFormat::Ansi && row.contains('\x1b') {
                Cow::Owned(crate::pane::strip_ansi(row))
            } else {
                Cow::Borrowed(row)
            }
        })
        .collect();
    let wrap_rows = finder::wrap_rows(rows.iter().map(Cow::as_ref), cols);
    let mut found = Vec::new();
    let mut consumed_tail = None;
    'rows: for (line, row) in rows.iter().map(Cow::as_ref).enumerate().rev() {
        let right_limit = consumed_tail.take().unwrap_or(row.len());
        // Look back from the newer row so a wrap can claim both fragments
        // before either is offered as a single-row mark.
        let wrap = if line > 0 {
            match confirm_wrap(
                &wrap_rows[line - 1],
                &wrap_rows[line],
                &rows,
                line,
                right_limit,
                &mut answer,
            ) {
                Ok(wrap) => wrap,
                Err(BudgetExhausted) => break 'rows,
            }
        } else {
            None
        };
        let left_limit = wrap.as_ref().map_or(0, |wrap| wrap.second_end);
        let mut confirmed: BTreeMap<_, (_, finder::Candidate<'_>)> = BTreeMap::new();
        let mut exhausted = false;
        'groups: for group in finder::alternatives(row).into_iter().rev() {
            for candidate in group.candidates() {
                // Candidates are offered in preference order. An accepted
                // whole span claims its inner ranges, while disjoint pieces
                // can each name a file.
                if candidate.bytes.start < left_limit
                    || candidate.bytes.end > right_limit
                    || confirmed
                        .range(..candidate.bytes.end)
                        .next_back()
                        .is_some_and(|(_, (_, prior))| prior.bytes.end > candidate.bytes.start)
                {
                    continue;
                }
                let file = match answer(candidate.path) {
                    Ok(Some(file)) => file,
                    Ok(None) => continue,
                    Err(BudgetExhausted) => {
                        exhausted = true;
                        break 'groups;
                    }
                };
                confirmed.insert(candidate.bytes.start, (file, candidate));
                if found.len() + confirmed.len() == MAX_MARKS {
                    break 'groups;
                }
            }
        }
        let bounded = finder::bounded_row(row);
        let mut next_position = None;
        for (file, candidate) in confirmed.into_values().rev() {
            let (next_byte, next_utf16) =
                next_position.unwrap_or_else(|| (bounded.len(), bounded.encode_utf16().count()));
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
            found.push((file, vec![part], candidate.at));
        }
        if found.len() == MAX_MARKS {
            break 'rows;
        }
        if let Some(wrap) = wrap {
            consumed_tail = Some(wrap.first_start);
            found.push(wrap.mark);
        }
        if exhausted || found.len() == MAX_MARKS {
            break 'rows;
        }
    }
    found.reverse();
    found
}

struct ConfirmedWrap {
    mark: ConfirmedMark,
    first_start: usize,
    second_end: usize,
}

fn confirm_wrap(
    first: &finder::WrapRow<'_>,
    second: &finder::WrapRow<'_>,
    rows: &[Cow<'_, str>],
    line: usize,
    right_limit: usize,
    answer: &mut impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Result<Option<ConfirmedWrap>, BudgetExhausted> {
    let Some(joined) = finder::wrapped_text(first, second) else {
        return Ok(None);
    };
    for (candidate, first, second) in joined.candidates() {
        if second.end > right_limit {
            continue;
        }
        if let Some(file) = answer(candidate.path)? {
            let part = |line: usize, bytes: std::ops::Range<usize>| {
                let row = &rows[line];
                let start = row[..bytes.start].encode_utf16().count();
                let text = &row[bytes];
                NamedFilePart {
                    line,
                    start,
                    end: start + text.encode_utf16().count(),
                    text: text.to_owned(),
                }
            };
            let first_start = first.start;
            let second_end = second.end;
            return Ok(Some(ConfirmedWrap {
                mark: (
                    file,
                    vec![part(line - 1, first), part(line, second)],
                    candidate.at,
                ),
                first_start,
                second_end,
            }));
        }
    }
    Ok(None)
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
            .filter_map(|(file, parts, at)| {
                Some(NamedFileMark {
                    id: table.remember(file)?,
                    parts,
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
            vec![NamedFilePart {
                line,
                start: 0,
                end,
                text,
            }],
            None,
        )
    }

    fn list_fixture(text: &str, cols: u16, files: &[&str]) -> Vec<NamedFileMark> {
        PaneFiles::default().publish(find_marks(text, ReadFormat::Text, Some(cols), |path| {
            Ok(files.contains(&path).then(|| listed(path, path)))
        }))
    }

    #[test]
    fn named_files_lists_disjoint_paths_in_quotes() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "\"read report.md and src/lib.rs now\"",
                &["report.md", "src/lib.rs"],
                &["report.md", "src/lib.rs"],
            ),
            (
                "\"read report.md and src/lib.rs\"",
                &["read report.md and src/lib.rs", "report.md", "src/lib.rs"],
                &["read report.md and src/lib.rs"],
            ),
            (
                "\"read head.md(tail.md) and notes.md now\"",
                &["head.md", "tail.md", "notes.md"],
                &["head.md", "tail.md", "notes.md"],
            ),
            (
                "\"https://example.invalid/(report.md) and notes.md\"",
                &["report.md", "notes.md"],
                &["notes.md"],
            ),
            (
                "app/[id]/page.tsx",
                &["app/[id]/page.tsx", "[id]/page.tsx"],
                &["app/[id]/page.tsx"],
            ),
        ];
        for (row, files, expected) in cases {
            let marks = list_fixture(row, 80, files);
            assert!(marks.iter().all(|mark| mark.parts.len() == 1));
            let texts = marks
                .iter()
                .map(|mark| mark.parts[0].text.as_str())
                .collect::<Vec<_>>();
            assert_eq!(&texts, expected, "{row}");
        }
    }

    #[test]
    fn named_files_lists_wrapped_agent_paths() {
        struct Case {
            shape: &'static str,
            cols: u16,
            rows: &'static str,
            path: &'static str,
            parts: [(usize, usize, &'static str); 2],
        }

        let cases = [
            Case {
                shape: "indented tool output after a slash",
                cols: 80,
                rows: "⎿  Saved docs/reports/\n   quarterly.md",
                path: "docs/reports/quarterly.md",
                parts: [(0, 9, "docs/reports/"), (1, 3, "quarterly.md")],
            },
            Case {
                shape: "gutter on the continuation row only",
                cols: 80,
                rows: "Saved docs/long-repo\n│  rt.md",
                path: "docs/long-report.md",
                parts: [(0, 6, "docs/long-repo"), (1, 3, "rt.md")],
            },
            Case {
                shape: "boxed response four columns short of the text edge",
                cols: 80,
                rows: "│ Review the generated reports │\n│ Wrote docs/reports/overvi     │\n│ ew.md                        │",
                path: "docs/reports/overview.md",
                parts: [(1, 8, "docs/reports/overvi"), (2, 2, "ew.md")],
            },
            Case {
                shape: "boxed tool output preserves a filename hyphen",
                cols: 80,
                rows: "┃ docs/weekly-\n┃ report.txt",
                path: "docs/weekly-report.txt",
                parts: [(0, 2, "docs/weekly-"), (1, 2, "report.txt")],
            },
            Case {
                shape: "shell soft wrap after the extension separator",
                cols: 14,
                rows: "See docs/file.\nmd",
                path: "docs/file.md",
                parts: [(0, 4, "docs/file."), (1, 0, "md")],
            },
            Case {
                shape: "Markdown table cell",
                cols: 80,
                rows: "| note | docs/annua |\n| l.md | ready      |",
                path: "docs/annual.md",
                parts: [(0, 9, "docs/annua"), (1, 2, "l.md")],
            },
            Case {
                shape: "backticks enclose a path with spaces",
                cols: 80,
                rows: "Wrote `docs/meeting no\n  tes.md`",
                path: "docs/meeting notes.md",
                parts: [(0, 7, "docs/meeting no"), (1, 2, "tes.md")],
            },
            Case {
                shape: "parentheses and a continuation gutter",
                cols: 80,
                rows: "Read(docs/guide.m\n⎿ d)",
                path: "docs/guide.md",
                parts: [(0, 5, "docs/guide.m"), (1, 2, "d")],
            },
            Case {
                shape: "soft wrap in a bare name",
                cols: 12,
                rows: "Saved quarte\nrly.md",
                path: "quarterly.md",
                parts: [(0, 6, "quarte"), (1, 0, "rly.md")],
            },
        ];

        for Case {
            shape,
            cols,
            rows,
            path,
            parts,
        } in cases
        {
            let marks = list_fixture(rows, cols, &[path]);
            assert_eq!(marks.len(), 1, "{shape}: {marks:?}");
            let actual = marks[0]
                .parts
                .iter()
                .map(|part| (part.line, part.start, part.end, part.text.as_str()))
                .collect::<Vec<_>>();
            let expected = parts.map(|(line, start, text)| (line, start, start + text.len(), text));
            assert_eq!(actual, expected, "{shape}");
        }
    }

    #[test]
    fn named_files_prefers_the_longest_confirmed_wrap() {
        let rows = "Wrote docs/report.md\n  .bak and notes.md\n\ndocs/report.md.bak";
        let marks = list_fixture(
            rows,
            80,
            &["docs/report.md", "docs/report.md.bak", "notes.md"],
        );
        assert_eq!(marks.len(), 3, "{marks:?}");
        assert_eq!(
            marks[0]
                .parts
                .iter()
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>(),
            ["docs/report.md", ".bak"]
        );
        assert_eq!(marks[0].id, marks[2].id);
        assert_eq!(marks[1].parts[0].text, "notes.md");
    }

    #[test]
    fn named_files_falls_back_to_both_rows_after_a_wrap_miss() {
        let marks = list_fixture(
            "Written docs/report.md\n  notes.txt",
            80,
            &["docs/report.md", "notes.txt"],
        );
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert_eq!(marks[0].parts.len(), 1);
        assert_eq!(marks[0].parts[0].text, "docs/report.md");
        assert_eq!(marks[1].parts.len(), 1);
        assert_eq!(marks[1].parts[0].text, "notes.txt");
    }

    #[test]
    fn named_files_wrap_claims_both_fragments() {
        let marks = list_fixture(
            "Written docs/report.md\n  notes.txt",
            80,
            &["docs/report.md", "notes.txt", "docs/report.mdnotes.txt"],
        );
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].parts[0].text, "docs/report.md");
        assert_eq!(marks[0].parts[1].text, "notes.txt");
    }

    #[test]
    fn named_files_wrapped_candidates_share_disk_answers() {
        let cache = Mutex::new(DiskAnswers::default());
        let folders = Arc::new(Folders {
            foreground: None,
            pane: None,
        });
        let rows = "Wrote docs/report.m\n  d\n\nWrote docs/report.m\n  d";
        let mut disk_reads = 0;
        for _ in 0..2 {
            let mut answers = ReadAnswers::new(&cache, folders.clone());
            let marks = find_marks(rows, ReadFormat::Text, Some(80), |path| {
                answers.answer(path, Instant::now, |_| {
                    disk_reads += 1;
                    (path == "docs/report.md").then(|| ListedFile {
                        canonical: path.into(),
                        spelling: path.into(),
                    })
                })
            });
            assert_eq!(marks.len(), 2);
            assert!(marks.iter().all(|(_, parts, _)| parts.len() == 2));
        }
        assert_eq!(disk_reads, 1);
    }

    #[test]
    fn named_files_accepts_a_suffix_as_the_entire_continuation() {
        for (suffix, col, end_line) in [
            (":42", None, None),
            (":42:7", Some(7), None),
            (":42-60", None, Some(60)),
        ] {
            let rows = format!("See (docs/report.md\n  {suffix}).");
            let marks = list_fixture(&rows, 80, &["docs/report.md"]);
            assert_eq!(marks.len(), 1, "{suffix}: {marks:?}");
            assert_eq!(marks[0].parts[0].text, "docs/report.md");
            assert_eq!(marks[0].parts[1].text, suffix);
            assert_eq!(
                marks[0].at,
                Some(NamedFileLocation {
                    line: 42,
                    col,
                    end_line
                })
            );
        }
    }

    #[test]
    fn named_files_only_joins_at_the_block_edge() {
        let marks = list_fixture(
            "│ Descriptor for the generated report │\n│ docs/short                          │\n│   tail.md                           │",
            80,
            &["docs/short", "tail.md", "docs/shorttail.md"],
        );
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert_eq!(marks[0].parts[0].text, "docs/short");
        assert_eq!(marks[1].parts[0].text, "tail.md");
        assert!(marks.iter().all(|mark| mark.parts.len() == 1));
    }

    #[test]
    fn named_files_does_not_join_across_unrelated_rows() {
        for (rows, path) in [
            ("See docs/\n\n  guide.md", "docs/guide.md"),
            ("See docs/\n  long-\n  guide.md", "docs/long-guide.md"),
            ("Read docs/\n  Next steps are below.", "docs/Next"),
            ("Read docs/\n  Done.", "docs/Done"),
            ("Read docs/\n  - Guide.md", "docs/Guide.md"),
            ("Read docs/\n│ 1. Guide.md", "docs/1"),
            ("Read docs/\n  • Guide.md", "docs/Guide.md"),
        ] {
            assert!(list_fixture(rows, 11, &[path]).is_empty(), "{rows}");
        }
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
        let text = "first.md\n\nsecond.md\n\nthird.md\n\nfourth.md";
        let poll = || {
            let mut answers = ReadAnswers::new(&cache, folders.clone());
            find_marks(text, ReadFormat::Text, Some(80), |path| {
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
            .map(|(_, parts, _)| parts[0].text.clone())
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
            "older.md\n\nreport.md\n\nmissing.md missing.md missing.md",
            ReadFormat::Text,
            Some(80),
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
        assert_eq!(marks[0].1[0].text, "report.md");
        assert_eq!(marks[0].1[0].line, 2);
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
