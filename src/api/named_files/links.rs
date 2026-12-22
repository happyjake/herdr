//! Confirm paths printed inside a preview using only the pane's held reach.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, LazyLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::sync::Semaphore;

use crate::api::schema::{
    NamedFileLocation, NamedFilePart, PaneFileLink, PaneFileLinksParams, ResponseResult,
    SuccessResponse,
};
use crate::api::server::{PeerState, MAX_INITIAL_REQUEST_BYTES};
use crate::api::ApiRequestSender;

use super::open::Failure;
use super::policy::{JudgedFile, Policy, Refusal};
use super::policy_cache::PolicySnapshot;
use super::{
    changes, finder, is_commit_file, BudgetExhausted, FileLookup, ListedFile, PaneFiles,
    ReadBudget, SharedNamedFiles, DISK_WORK_BUDGET, MAX_CANDIDATES, MAX_MARKS, MAX_PANE_FILES,
    URL_SAFE_NO_PAD,
};
use base64::Engine as _;

const ID_PREFIX: &str = "fl_";
const MAX_ID_BYTES: usize = ID_PREFIX.len() + 22;
const POLL: Duration = Duration::from_millis(10);
const REPLY_HOLD: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(super) struct Reads(Arc<Semaphore>);

impl Default for Reads {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(1)))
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

pub(super) fn judge_file(
    listed: &FileLookup,
    snapshot: &PolicySnapshot,
) -> Result<JudgedFile, Failure> {
    #[cfg(debug_assertions)]
    hold_judgment();
    let pane = live_pane(&listed.pane)?;
    if !reachable(
        &pane.tree.relative_roots(snapshot.generation),
        &listed.file.canonical,
    ) || !snapshot.policy.allows_file_alias(&listed.file)
    {
        return Err(Failure::Refused);
    }
    snapshot
        .policy
        .judge_open_exact(&listed.file.canonical)
        .map_err(|rejected| match rejected.reason {
            Refusal::Gone => Failure::Gone,
            Refusal::Refused => Failure::Refused,
        })
}

pub(super) struct Window {
    pub(super) pane: Weak<PaneFiles>,
    pub(super) path: PathBuf,
    pub(super) content: String,
    pub(super) markdown: bool,
}

struct Scan {
    pane: Weak<PaneFiles>,
    generation: u64,
    found: Vec<(ListedFile, PaneFileLink)>,
    partial: bool,
}

enum Answer {
    Scan(Scan),
    Reply(String),
}

struct Cancel(Arc<AtomicBool>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(in crate::api) fn serve(
    id: &str,
    params: PaneFileLinksParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    mut pump: impl FnMut(Instant) -> io::Result<PeerState>,
) -> io::Result<Option<String>> {
    let deadline = Instant::now() + REPLY_HOLD;
    if !shared.enabled() {
        return Ok(Some(Failure::Off.response(id.to_owned())));
    }
    let len = params
        .end_byte
        .checked_sub(params.start_byte)
        .and_then(|len| usize::try_from(len).ok())
        .filter(|&len| len <= MAX_INITIAL_REQUEST_BYTES);
    let Some(len) = len else {
        return Ok(Some(Failure::BadLinkWindow.response(id.to_owned())));
    };
    // Link confirmations use one background slot. The socket can continue
    // serving input and opens while the scan is on disk.
    let Ok(permit) = shared.link_reads.0.clone().try_acquire_owned() else {
        return Ok(Some(Failure::Busy.response(id.to_owned())));
    };
    let cancel = Cancel(Arc::new(AtomicBool::new(false)));
    let version = params.version.clone();
    let (send, receive) = mpsc::sync_channel(1);
    let worker = {
        let cancelled = cancel.0.clone();
        let shared = shared.clone();
        let api_tx = api_tx.clone();
        let id = id.to_owned();
        move || {
            let answer = prepare(&id, &params, len, &api_tx, &shared, &cancelled)
                .unwrap_or_else(|failure| Answer::Reply(failure.response(id)));
            drop(permit);
            let _ = send.send(answer);
        }
    };
    if crate::thread_spawn::spawn_named("herdr-file-links", worker).is_err() {
        return Ok(Some(Failure::Busy.response(id.to_owned())));
    }
    let answer = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Some(Failure::Busy.response(id.to_owned())));
        }
        let result = receive.recv_timeout(POLL.min(remaining));
        if pump(deadline)? == PeerState::Gone {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Ok(Some(Failure::Busy.response(id.to_owned())));
        }
        match result {
            Ok(answer) => break answer,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Ok(Some(Failure::Busy.response(id.to_owned())));
            }
        }
    };
    let reply = match answer {
        Answer::Scan(scan) => scan.publish(id, version, shared),
        Answer::Reply(response) => Ok(response),
    };
    Ok(Some(
        reply.unwrap_or_else(|failure| failure.response(id.to_owned())),
    ))
}

fn prepare(
    id: &str,
    params: &PaneFileLinksParams,
    len: usize,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    cancelled: &AtomicBool,
) -> Result<Answer, Failure> {
    if is_commit_file(&params.file_id) {
        return Ok(Answer::Reply(changes::handle_commit_links(
            id.to_owned(),
            params.clone(),
            api_tx,
            shared,
        )));
    }
    let listing = shared.current();
    let snapshot = listing.policy.get().ok_or(Failure::Busy)?;
    let window = shared
        .access
        .read_links_window(params, api_tx, shared, &snapshot, len)?;
    let pane = live_pane(&window.pane)?;
    if pane
        .tree
        .known_relative_roots(snapshot.generation)
        .is_none()
    {
        changes::seed_preview_reach(&params.pane_id, &pane, &listing, &snapshot, api_tx)?;
    }
    let roots = pane
        .tree
        .known_relative_roots(snapshot.generation)
        .ok_or(Failure::Busy)?;
    let (found, partial) = scan(&window, &snapshot.policy, &roots, || {
        cancelled.load(Ordering::Relaxed) || pane.is_retired()
    });
    Ok(Answer::Scan(Scan {
        pane: window.pane,
        generation: snapshot.generation,
        found,
        partial,
    }))
}

fn live_pane(pane: &Weak<PaneFiles>) -> Result<Arc<PaneFiles>, Failure> {
    pane.upgrade()
        .filter(|pane| !pane.is_retired())
        .ok_or(Failure::Unknown)
}

fn reachable(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

impl Scan {
    fn publish(
        self,
        id: &str,
        version: String,
        shared: &SharedNamedFiles,
    ) -> Result<String, Failure> {
        let pane = live_pane(&self.pane)?;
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
        let roots = pane
            .tree
            .known_relative_roots(self.generation)
            .ok_or(Failure::Busy)?;
        let overhead = encode(id, version.clone(), Vec::new(), false)?.len();
        let mut remaining = MAX_INITIAL_REQUEST_BYTES.saturating_sub(overhead + 2);
        let mut partial = self.partial;
        let mut fitted = Vec::new();
        for (file, link) in self.found {
            if !reachable(&roots, &file.canonical) {
                continue;
            }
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
        encode(id, version, links, partial)
    }
}

fn encode(
    id: &str,
    version: String,
    links: Vec<PaneFileLink>,
    partial: bool,
) -> Result<String, Failure> {
    let reply = SuccessResponse {
        id: id.to_owned(),
        result: ResponseResult::PaneFileLinks {
            version,
            links,
            partial,
        },
    };
    serde_json::to_string(&reply).map_err(|_| Failure::Refused)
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
    roots: &[PathBuf],
    cancelled: impl Fn() -> bool,
) -> (Vec<(ListedFile, PaneFileLink)>, bool) {
    if roots.is_empty() {
        return (Vec::new(), false);
    }
    let checkout = roots
        .iter()
        .filter(|root| window.path.starts_with(root))
        .max_by_key(|root| root.as_os_str().len());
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
            roots,
            folder,
            checkout.map(PathBuf::as_path),
            &mut budget.disk,
        )?;
        seen.insert(path.to_owned(), file.clone());
        Ok(file)
    };
    let mut found = Vec::new();
    let mut partial = false;
    let last_line = window.content.bytes().filter(|&byte| byte == b'\n').count();
    for (offset, row) in window.content.rsplit('\n').enumerate() {
        let line = last_line - offset;
        if cancelled() || budget.exhausted() || found.len() == MAX_MARKS {
            partial = true;
            break;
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
            for (_, bytes) in markdown.iter().rev() {
                if let Some(path) = decode_destination(&row[bytes.clone()]) {
                    mark(bytes.clone(), &path, None)?;
                }
            }
            for group in finder::alternatives(row).into_iter().rev() {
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
        for RowMark { file, bytes, at } in marked.into_values().rev() {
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
            break;
        }
    }
    partial |= found.len() == MAX_MARKS || budget.exhausted();
    found.reverse();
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
    roots: &[PathBuf],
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
                .filter(|file| reachable(roots, &file.canonical))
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
