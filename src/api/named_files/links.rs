//! Confirm paths printed inside a preview using the pane's checkout reach.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::sync::Semaphore;

use crate::api::schema::{
    NamedFileLocation, NamedFilePart, PaneFileLink, PaneFileLinksParams, ResponseResult,
    SuccessResponse,
};
use crate::api::server::MAX_INITIAL_REQUEST_BYTES;
use crate::api::ApiRequestSender;

use super::open::Failure;
use super::policy::{JudgedFile, Policy, Refusal};
use super::{
    changes, finder, is_commit_file, BudgetExhausted, ListedFile, Listing, PaneFiles, ReadBudget,
    SharedNamedFiles, DISK_WORK_BUDGET, MAX_CANDIDATES, MAX_MARKS, MAX_PANE_FILES, URL_SAFE_NO_PAD,
};
use base64::Engine as _;

const ID_PREFIX: &str = "fl_";
const MAX_ID_BYTES: usize = ID_PREFIX.len() + 22;
#[cfg(debug_assertions)]
const POLL: Duration = Duration::from_millis(10);
const REPLY_HOLD: Duration = Duration::from_millis(230);
const RETRY_MS: u64 = 500;
const HELD_SCANS: usize = 16;

#[derive(Clone)]
pub(super) struct Reads(Arc<ReadQueue>);

struct ReadQueue {
    slot: Arc<Semaphore>,
    jobs: Mutex<Vec<Arc<Job>>>,
}

struct Job {
    params: PaneFileLinksParams,
    listing: Weak<Listing>,
    answer: Mutex<Option<Result<Scan, Failure>>>,
    ready: Condvar,
}

impl Job {
    fn held(&self, listing: &Arc<Listing>, params: &PaneFileLinksParams) -> bool {
        self.listing.ptr_eq(&Arc::downgrade(listing))
            && match self
                .answer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                Some(Ok(scan)) => scan.source_is_held(&self.params.file_id),
                Some(Err(_)) => self.params == *params,
                None => true,
            }
    }

    fn wait(&self, deadline: Instant) -> Option<Result<Scan, Failure>> {
        let answer = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut answer, _) = self
            .ready
            .wait_timeout_while(
                answer,
                deadline.saturating_duration_since(Instant::now()),
                |answer| answer.is_none(),
            )
            .unwrap_or_else(PoisonError::into_inner);
        answer.take()
    }
}

impl Default for Reads {
    fn default() -> Self {
        Self(Arc::new(ReadQueue {
            slot: Arc::new(Semaphore::new(1)),
            jobs: Mutex::default(),
        }))
    }
}

#[derive(Debug, Default)]
pub(super) struct Ids {
    by_id: HashMap<String, (ListedFile, u64)>,
    by_path: HashMap<(PathBuf, PathBuf), String>,
    oldest: BTreeMap<u64, String>,
    sequence: u64,
}

impl Ids {
    pub(super) fn lookup(&self, id: &str) -> Option<ListedFile> {
        self.by_id.get(id).map(|(file, _)| file.clone())
    }

    fn remember(&mut self, file: ListedFile) -> Option<String> {
        let key = (file.canonical.clone(), file.spelling.clone());
        let id = if let Some(id) = self.by_path.get(&key) {
            id.clone()
        } else {
            let id = loop {
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes).ok()?;
                let id = format!("{ID_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
                if !self.by_id.contains_key(&id) {
                    break id;
                }
            };
            self.by_path.insert(key, id.clone());
            id
        };
        self.sequence += 1;
        if let Some((_, sequence)) = self.by_id.insert(id.clone(), (file, self.sequence)) {
            self.oldest.remove(&sequence);
        }
        self.oldest.insert(self.sequence, id.clone());
        Some(id)
    }

    fn evict(&mut self) {
        while self.by_id.len() > MAX_PANE_FILES {
            let Some((_, id)) = self.oldest.pop_first() else {
                break;
            };
            if let Some((file, _)) = self.by_id.remove(&id) {
                self.by_path.remove(&(file.canonical, file.spelling));
            }
        }
    }
}

pub(in crate::api) fn is_link(id: &str) -> bool {
    id.starts_with(ID_PREFIX)
}

pub(super) fn judge_file(file: &ListedFile, policy: &Policy) -> Result<JudgedFile, Failure> {
    #[cfg(debug_assertions)]
    hold_judgment();
    if !policy.allows_file_alias(file) {
        return Err(Failure::Refused);
    }
    policy
        .judge_open_exact(&file.canonical)
        .map_err(|rejected| match rejected.reason {
            Refusal::Gone => Failure::Gone,
            Refusal::Refused => Failure::Refused,
        })
}

pub(super) struct Window {
    pub(super) path: PathBuf,
    pub(super) content: String,
    pub(super) markdown: bool,
}

struct Scan {
    scoped: Option<Weak<Listing>>,
    pane: Weak<PaneFiles>,
    source: ListedFile,
    generation: u64,
    found: Vec<(ListedFile, PaneFileLink)>,
    partial: bool,
}

pub(in crate::api) fn handle(
    id: String,
    params: PaneFileLinksParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + REPLY_HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return Failure::Off.response(id);
    }
    let len = params
        .end_byte
        .checked_sub(params.start_byte)
        .and_then(|len| usize::try_from(len).ok())
        .filter(|&len| len <= MAX_INITIAL_REQUEST_BYTES);
    let Some(len) = len else {
        return Failure::BadLinkWindow.response(id);
    };
    if is_commit_file(&params.file_id) {
        return changes::handle_commit_links(id, params, api_tx, shared);
    }
    let queue = &shared.link_reads.0;
    let Some((job, reused)) = queue.submit(&params, len, api_tx, shared, &listing) else {
        return pending(&id, params.version);
    };
    let Some(answer) = job.wait(deadline) else {
        return pending(&id, params.version);
    };
    queue
        .jobs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|held| !Arc::ptr_eq(held, &job));
    let reply = answer.and_then(|scan| {
        // An earlier call may have timed out while this window was on disk.
        if reused {
            if let Some(scope) = &scan.scoped {
                let scope = scope.clone();
                let params = params.clone();
                let api_tx = api_tx.clone();
                let pane = live_pane(&scan.pane)?;
                let checked = shared
                    .changes
                    .resolve_disk(&pane, false, move || {
                        let source = changes::lookup_link_source(
                            &params.pane_id,
                            &params.file_id,
                            &api_tx,
                            &mut None,
                            None,
                        )?
                        .ok_or(Failure::Unknown)?;
                        let context = source.context.ok_or(Failure::Unknown)?;
                        let now = context.listing(&listing);
                        scope
                            .ptr_eq(&Arc::downgrade(&now))
                            .then_some(())
                            .ok_or(Failure::Busy)
                    })
                    .ok_or(Failure::Busy)?;
                checked
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|_| Failure::Busy)??;
            }
        }
        scan.publish(&id, &params, shared)
    });
    match reply {
        Ok(reply) => reply,
        Err(Failure::Busy) => pending(&id, params.version),
        Err(failure) => failure.response(id),
    }
}

impl ReadQueue {
    fn submit(
        &self,
        params: &PaneFileLinksParams,
        len: usize,
        api_tx: &ApiRequestSender,
        shared: &SharedNamedFiles,
        listing: &Arc<Listing>,
    ) -> Option<(Arc<Job>, bool)> {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.retain(|job| job.held(listing, params));
        if let Some(job) = jobs.iter().find(|job| job.params == *params) {
            return Some((job.clone(), true));
        }
        if jobs.len() == HELD_SCANS {
            return None;
        }
        let permit = self.slot.clone().try_acquire_owned().ok()?;
        let job = Arc::new(Job {
            params: params.clone(),
            listing: Arc::downgrade(listing),
            answer: Mutex::default(),
            ready: Condvar::new(),
        });
        let worker = {
            let job = job.clone();
            let shared = shared.clone();
            let api_tx = api_tx.clone();
            let listing = listing.clone();
            move || {
                let answer = prepare(&job.params, len, &api_tx, &shared, &listing);
                *job.answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
                drop(permit);
                job.ready.notify_all();
            }
        };
        crate::thread_spawn::spawn_named("herdr-file-links", worker).ok()?;
        jobs.push(job.clone());
        Some((job, false))
    }
}

fn prepare(
    params: &PaneFileLinksParams,
    len: usize,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
) -> Result<Scan, Failure> {
    let source =
        changes::lookup_link_source(&params.pane_id, &params.file_id, api_tx, &mut None, None)?
            .ok_or(Failure::Unknown)?;
    let pane = live_pane(&source.pane)?;
    let context = source.context.clone().ok_or(Failure::Busy)?;
    let scoped = context.listing(listing);
    let snapshot = scoped.policy.get().ok_or(Failure::Busy)?;
    let file = source.file.clone();
    let window = shared
        .access
        .read_links_window(params, source, shared, &snapshot, len)?;
    let mut reach = changes::LinkReach::new(&context, &pane, &snapshot.policy);
    let (found, partial) = scan(&window, &snapshot.policy, &mut reach, || pane.is_retired());
    Ok(Scan {
        scoped: scoped.server_generation.map(|_| Arc::downgrade(&scoped)),
        pane: Arc::downgrade(&pane),
        source: file,
        generation: scoped.server_generation.unwrap_or(snapshot.generation),
        found,
        partial,
    })
}

fn live_pane(pane: &Weak<PaneFiles>) -> Result<Arc<PaneFiles>, Failure> {
    pane.upgrade()
        .filter(|pane| !pane.is_retired())
        .ok_or(Failure::Unknown)
}

impl Scan {
    fn source_is_held(&self, file_id: &str) -> bool {
        live_pane(&self.pane).is_ok_and(|pane| {
            pane.lookup_for_open(file_id)
                .is_some_and(|source| source.file == self.source)
        })
    }

    fn publish(
        self,
        id: &str,
        params: &PaneFileLinksParams,
        shared: &SharedNamedFiles,
    ) -> Result<String, Failure> {
        let pane = live_pane(&self.pane)?;
        if !self.source_is_held(&params.file_id) {
            return Err(Failure::Unknown);
        }
        let current = shared.current();
        if !current.config.enabled {
            return Err(Failure::Off);
        }
        if current
            .policy
            .get()
            .is_none_or(|rules| rules.generation != self.generation)
        {
            return Err(Failure::Busy);
        }
        let overhead = encode(id, params.version.clone(), Vec::new(), false, None)?.len();
        let mut remaining = MAX_INITIAL_REQUEST_BYTES.saturating_sub(overhead + 2);
        let mut partial = self.partial;
        let mut fitted = Vec::new();
        for (file, link) in self.found {
            let cost = serde_json::to_vec(&link)
                .map_err(|_| Failure::Refused)?
                .len()
                + MAX_ID_BYTES
                + 1;
            let Some(left) = remaining.checked_sub(cost) else {
                partial = true;
                break;
            };
            remaining = left;
            fitted.push((file, link));
        }
        let mut links = Vec::with_capacity(fitted.len());
        let mut ids = pane.link_ids.lock().unwrap_or_else(PoisonError::into_inner);
        let named = pane.ids.lock().unwrap_or_else(PoisonError::into_inner);
        for (file, mut link) in fitted {
            let id = named
                .by_path
                .get(&file.canonical)
                .filter(|&id| {
                    named
                        .by_id
                        .get(id)
                        .is_some_and(|entry| entry.file.spelling == file.canonical)
                })
                .cloned()
                .or_else(|| ids.remember(file));
            if let Some(id) = id {
                link.id = id;
                links.push(link);
            }
        }
        ids.evict();
        drop(named);
        drop(ids);
        encode(id, params.version.clone(), links, partial, None)
    }
}

fn encode(
    id: &str,
    version: String,
    links: Vec<PaneFileLink>,
    partial: bool,
    retry_ms: Option<u64>,
) -> Result<String, Failure> {
    let reply = SuccessResponse {
        id: id.to_owned(),
        result: ResponseResult::PaneFileLinks {
            version,
            links,
            partial,
            retry_ms,
        },
    };
    serde_json::to_string(&reply).map_err(|_| Failure::Refused)
}

pub(super) fn pending(id: &str, version: String) -> String {
    encode(id, version, Vec::new(), true, Some(RETRY_MS))
        .unwrap_or_else(|failure| failure.response(id.to_owned()))
}

struct ScanBudget {
    deadline: Instant,
    disk: ReadBudget,
}

impl ScanBudget {
    fn exhausted(&self) -> bool {
        self.disk.exhausted() || Instant::now() >= self.deadline
    }
}

struct RowMark {
    file: ListedFile,
    bytes: Range<usize>,
    at: Option<NamedFileLocation>,
}

fn scan(
    window: &Window,
    policy: &Policy,
    reach: &mut changes::LinkReach<'_>,
    cancelled: impl Fn() -> bool,
) -> (Vec<(ListedFile, PaneFileLink)>, bool) {
    if reach.is_empty() {
        return (Vec::new(), false);
    }
    let checkout = reach.checkout(&window.path);
    let folder = window.path.parent();
    let mut budget = ScanBudget {
        deadline: Instant::now() + DISK_WORK_BUDGET,
        disk: ReadBudget {
            lookups_left: MAX_CANDIDATES,
            spent: Duration::ZERO,
        },
    };
    let mut seen = HashMap::<String, Option<ListedFile>>::new();
    let mut confirm = |path: &str, budget: &mut ScanBudget| {
        if cancelled() || budget.exhausted() {
            return Err(BudgetExhausted);
        }
        if let Some(file) = seen.get(path) {
            return Ok(file.clone());
        }
        #[cfg(debug_assertions)]
        hold_first_probe(&cancelled);
        if cancelled() {
            return Err(BudgetExhausted);
        }
        let file = resolve(
            path,
            policy,
            reach,
            folder,
            checkout.as_deref(),
            &mut budget.disk,
        )?;
        seen.insert(path.to_owned(), file.clone());
        Ok(file)
    };
    let mut found = Vec::new();
    let mut partial = false;
    'scan: for destinations in [true, false] {
        if destinations && !window.markdown {
            continue;
        }
        for (line, row) in window.content.split('\n').enumerate() {
            if cancelled() || budget.exhausted() || found.len() == MAX_MARKS {
                partial = true;
                break 'scan;
            }
            partial |= row.len() > finder::MAX_ROW_BYTES;
            let mut marked = BTreeMap::<_, RowMark>::new();
            let mut mark = |bytes: Range<usize>, path: &str, at| -> Result<(), BudgetExhausted> {
                if found.len() + marked.len() == MAX_MARKS {
                    return Err(BudgetExhausted);
                }
                if marked
                    .range(..bytes.end)
                    .next_back()
                    .is_some_and(|(_, previous)| previous.bytes.end > bytes.start)
                {
                    return Ok(());
                }
                if let Some(file) = confirm(path, &mut budget)? {
                    marked.insert(bytes.start, RowMark { file, bytes, at });
                }
                Ok(())
            };
            let markdown = if window.markdown {
                markdown_destinations(row)
            } else {
                Vec::new()
            };
            let result = (|| {
                if destinations {
                    for (_, bytes) in &markdown {
                        if let Some(path) = decode_destination(&row[bytes.clone()]) {
                            mark(bytes.clone(), &path, None)?;
                        }
                    }
                    return Ok(());
                }
                for group in finder::alternatives(row) {
                    for candidate in group.candidates() {
                        if markdown.iter().any(|(range, _)| {
                            range.start < candidate.bytes.end && candidate.bytes.start < range.end
                        }) {
                            continue;
                        }
                        mark(candidate.bytes, candidate.path, candidate.at)?;
                    }
                }
                Ok::<_, BudgetExhausted>(())
            })();
            for RowMark { file, bytes, at } in marked.into_values() {
                let text = &row[bytes.clone()];
                let start = row[..bytes.start].encode_utf16().count();
                let end = start + text.encode_utf16().count();
                let part = NamedFilePart {
                    line,
                    start,
                    end,
                    text: text.to_owned(),
                };
                found.push((
                    file,
                    PaneFileLink {
                        id: String::new(),
                        part,
                        at,
                    },
                ));
            }
            if result.is_err() {
                partial = true;
                break 'scan;
            }
        }
    }
    partial |= found.len() == MAX_MARKS || budget.exhausted();
    found.sort_by_key(|(_, link)| (link.part.line, link.part.start));
    (found, partial)
}

#[cfg(debug_assertions)]
fn hold_first_probe(cancelled: &impl Fn() -> bool) {
    let Some(dir) = std::env::var_os("HERDR_TEST_FILE_LINKS_PROBE").map(PathBuf::from) else {
        return;
    };
    hold_probe(&dir, cancelled);
}

#[cfg(debug_assertions)]
fn hold_judgment() {
    use std::io::Write as _;
    let Some(dir) = std::env::var_os("HERDR_TEST_FILE_LINK_JUDGMENT").map(PathBuf::from) else {
        return;
    };
    if let Ok(mut count) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("count"))
    {
        let _ = writeln!(count, "judged");
    }
    hold_probe(&dir, &|| false);
}

#[cfg(debug_assertions)]
fn hold_probe(dir: &Path, cancelled: &impl Fn() -> bool) {
    if std::fs::File::create_new(dir.join("started")).is_err() {
        return;
    }
    let hold = dir.join("hold");
    let deadline = Instant::now() + Duration::from_secs(4);
    while !cancelled() && Instant::now() < deadline && hold.exists() {
        std::thread::sleep(POLL);
    }
}

fn resolve(
    path: &str,
    policy: &Policy,
    reach: &mut changes::LinkReach<'_>,
    folder: Option<&Path>,
    checkout: Option<&Path>,
    budget: &mut ReadBudget,
) -> Result<Option<ListedFile>, BudgetExhausted> {
    if non_file_destination(path) || path.ends_with('/') {
        return Ok(None);
    }
    let Some(path) = policy.expand_path(path) else {
        return Ok(None);
    };
    let mut probe = |spelling: &Path| {
        budget.probe(Instant::now, || {
            policy
                .check_absolute(spelling)
                .ok()
                .filter(|file| reach.checkout(&file.canonical).is_some())
        })
    };
    if path.is_absolute() {
        return probe(&path);
    }
    for base in folder
        .into_iter()
        .chain(checkout.filter(|root| Some(*root) != folder))
    {
        if let Some(file) = probe(&base.join(&path))? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

fn non_file_destination(path: &str) -> bool {
    path.is_empty()
        || path.starts_with("//")
        || path.chars().any(char::is_control)
        || path.split_once(':').is_some_and(|(scheme, _)| {
            scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte))
        })
}

static INLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\[[^\[\]\r\n]*\]\([ \t]*(?:<(?P<angle>[^<>\r\n]*)>|(?P<bare>[^\s<>()]+))(?:[ \t]+(?:"[^"\r\n]*"|'[^'\r\n]*'|\([^()\r\n]*\)))?[ \t]*\)"#)
        .expect("inline preview link pattern")
});
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ {0,3}\[[^\[\]\r\n]+\]:[ \t]*(?:<(?P<angle>[^<>\r\n]*)>|(?P<bare>[^\s<>]+))")
        .expect("reference preview link pattern")
});

fn markdown_destinations(row: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let bounded = finder::bounded_row(row);
    let captures = |caps: regex::Captures<'_>, reference| {
        let matched = caps.get(0)?;
        let target = caps.name("angle").or_else(|| caps.name("bare"))?;
        if reference && target.end() == bounded.len() && bounded.len() < row.len() {
            return None;
        }
        let end = target.start() + target.as_str().find('#').unwrap_or(target.len());
        let range = if reference {
            0..bounded.len()
        } else {
            matched.range()
        };
        Some((range, target.start()..end))
    };
    if let Some(reference) = REFERENCE.captures(bounded) {
        return captures(reference, true).into_iter().collect();
    }
    INLINE
        .captures_iter(bounded)
        .filter_map(|caps| captures(caps, false))
        .collect()
}

fn decode_destination(path: &str) -> Option<Cow<'_, str>> {
    if non_file_destination(path) {
        return None;
    }
    if !path.contains('%') {
        return Some(Cow::Borrowed(path));
    }
    let mut bytes = Vec::with_capacity(path.len());
    let mut input = path.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = char::from(input.next()?).to_digit(16)?;
            let low = char::from(input.next()?).to_digit(16)?;
            bytes.push((16 * high + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok().map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_destination_ranges_preserve_printed_bytes() {
        let row = "🙂 [see](<a%20b.md#heading> \"title\") and [here](next.md)";
        let ranges = markdown_destinations(row);
        let paths = ranges
            .iter()
            .map(|(_, path)| &row[path.clone()])
            .collect::<Vec<_>>();
        assert_eq!(paths, ["a%20b.md", "next.md"]);
        assert_eq!(decode_destination(paths[0]).as_deref(), Some("a b.md"));
        assert_eq!(decode_destination("a%23b.md").as_deref(), Some("a#b.md"));
        assert_eq!(decode_destination("a%FF.md"), None);
        assert_eq!(decode_destination("a%.md"), None);
        assert!(non_file_destination("custom+v1:target.md"));
        assert!(!non_file_destination("./directory/target.md"));
    }
}
