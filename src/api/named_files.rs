#[cfg(test)]
#[path = "../../tests/support/named_file_archives.rs"]
mod archive_fixtures;
mod changes;
mod files;
mod finder;
pub(super) mod links;
mod open;
mod output;
pub(crate) mod policy;
mod policy_cache;
mod prompt_pictures;
mod reach;
mod written;
pub(crate) use reach::PaneReach;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError, RwLock, Weak,
    },
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use super::schema::{
    ArchiveEntriesCapability, Method, NamedFileLocation, NamedFileMark, NamedFilePart,
    NamedFilesCapability, PaneReadParams, PaneReadResult, ReadFormat, Request, ResponseResult,
    SuccessResponse,
};
use crate::{api::ApiRequestSender, config::NamedFilesConfig};

pub(super) use changes::handle_tree;
pub(super) use changes::{handle_change_hunks, handle_change_open, handle_changes};
pub(super) use changes::{handle_checkouts, handle_commit_card, handle_commits, handle_work};
pub(super) use changes::{handle_commit_change, handle_file_history, handle_line_change};
pub(super) use changes::{
    handle_commit_chunk, handle_commit_open, is_commit_file, unsupported_commit_file,
};
pub(super) use changes::{handle_commit_files, handle_named_commits};
pub(super) use changes::{handle_name_find, handle_related, handle_search, handle_work_search};
pub(crate) use changes::{FamilyPane, PaneChangesCapture};
pub(super) use files::handle_files;
pub(crate) use files::PaneFilesCapture;
pub(crate) use open::LookupAudit;
pub(super) use open::CHUNK_BYTES;
pub(crate) use open::{archive, sniff_media_format};
pub(super) use open::{handle_bytes, handle_chunk, handle_info, handle_open, handle_stat};
pub(super) use open::{handle_entries, is_entry, unsupported_entry};
pub(super) use open::{
    handle_ticket, handle_ticket_drop, open_ticket, TicketRead, TicketReadError,
};
use policy::Folders;
pub(crate) use policy::ListedFile;
use policy_cache::{PolicyWorker, SnapshotCell};
pub(crate) use written::{Family as WrittenFamily, Session as WrittenSession};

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
        files: true,
        // Checkouts are admitted only where the server can check their ownership.
        changes: cfg!(unix),
        change_marks: cfg!(unix),
        file_search: cfg!(unix),
        checkouts: cfg!(unix),
        work: cfg!(unix),
        reach: cfg!(unix),
        work_search: cfg!(unix),
        named_commits: cfg!(unix),
        prompt_pictures: cfg!(unix),
        written: cfg!(unix),
        tree: cfg!(unix),
        history: cfg!(unix),
        find_name: cfg!(unix),
        preview: Some(2),
        ticket_ttl_ms: None,
        stat: true,
        byte_places: true,
        file_links: cfg!(unix),
        bytes: Some(open::READ_BYTES),
        // A helper starts only where the server can tell its own program apart.
        info: cfg!(any(target_os = "linux", target_os = "macos", windows)),
        info_tree_text: cfg!(any(target_os = "linux", target_os = "macos", windows)),
        entries: cfg!(any(target_os = "linux", target_os = "macos", windows)).then_some(
            ArchiveEntriesCapability {
                folder: crate::file_info::listing::MAX_ENTRIES as u64,
                max_bytes: open::MAX_ENTRY_BYTES,
                depth: open::MAX_DEPTH as u64,
            },
        ),
    }
}

#[derive(Clone, Default)]
pub(crate) struct SharedNamedFiles {
    listing: Arc<RwLock<Arc<Listing>>>,
    access: Arc<open::OpenState>,
    policy_worker: PolicyWorker,
    ticket_listener: Arc<RwLock<Weak<AtomicBool>>>,
    changes: changes::Lane,
    link_reads: links::Reads,
}

impl SharedNamedFiles {
    pub(crate) fn new(config: NamedFilesConfig) -> Self {
        Self {
            listing: Arc::new(RwLock::new(Arc::new(Listing {
                config,
                ..Listing::default()
            }))),
            ..Self::default()
        }
    }

    pub(crate) fn apply_reloaded_config(&self, config: &NamedFilesConfig) {
        let mut current = self.listing.write().unwrap_or_else(PoisonError::into_inner);
        if current.config == *config {
            return;
        }
        if !config.enabled {
            self.access.invalidate_tickets();
        }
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

    pub(super) fn register_ticket_listener(&self, running: &Arc<AtomicBool>) {
        *self
            .ticket_listener
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(running);
    }

    pub(super) fn ticket_ttl_ms(&self) -> Option<u64> {
        self.ticket_listener
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
            .filter(|running| running.load(Ordering::Relaxed))
            .map(|_| open::TICKET_TTL_MS)
    }
}

/// In-process return channel for the pane read. The app captures the
/// pre-continuation window and owned inputs for querying the pane folders.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReadCapture(Arc<Mutex<Option<CapturedRead>>>);

#[derive(Debug)]
struct CapturedRead {
    context: ReadContext,
    at_live_end: bool,
    // ANSI reads go straight from the app to the listing. Text reads can
    // still be replaced by the alternate-screen harvest after capture.
    ansi: Option<PaneReadResult>,
}

impl PartialEq for ReadCapture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ReadCapture {}

#[derive(Debug)]
struct ReadContext {
    full_text: String,
    revision: u64,
    reach: PaneReach,
    table: Weak<PaneFiles>,
}

impl ReadCapture {
    pub(crate) fn record(
        &self,
        at_live_end: bool,
        revision: u64,
        reach: PaneReach,
        table: &Arc<PaneFiles>,
        ansi: Option<(PaneReadResult, String)>,
    ) {
        let (ansi, full_text) = ansi.unzip();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(CapturedRead {
            ansi,
            at_live_end,
            context: ReadContext {
                full_text: full_text.unwrap_or_default(),
                revision,
                reach,
                table: Arc::downgrade(table),
            },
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
    let named_files = params.named_files;
    let named_commits = params.named_commits && cfg!(unix);
    let prompt_pictures = params.prompt_pictures && cfg!(unix);
    let named_folders = params.named_folders && cfg!(unix);
    // A text read can wait for alternate-screen harvesting and restoration.
    // Keep the same app response wait as an ordinary pane read.
    let response = super::server::dispatch_to_app_with_timeout(
        Request {
            id: id.clone(),
            method: Method::PaneRead(params),
        },
        api_tx,
        None,
    );
    let Some(captured) = capture
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    else {
        return response;
    };
    let context = &captured.context;
    let mut reply = if let Some(read) = captured.ansi {
        SuccessResponse {
            id,
            result: ResponseResult::PaneRead { read },
        }
    } else if let Ok(reply) = serde_json::from_str::<SuccessResponse>(&response) {
        reply
    } else {
        return response;
    };
    let ResponseResult::PaneRead { read } = &mut reply.result else {
        return response;
    };
    let listing = shared.current();
    if !listing.config.enabled {
        return serde_json::to_string(&reply).unwrap_or(response);
    }
    let scoped = context
        .table
        .upgrade()
        .map(|table| {
            // A newly named absolute path may be in a worktree that just
            // moved out of the configured area.
            let text = if read.continued.is_some() {
                &context.full_text
            } else {
                &read.text
            };
            let confirm = named_files && text.split_whitespace().any(|word| word.starts_with('/'));
            context.reach.listing_for_read(&listing, &table, confirm)
        })
        .unwrap_or_else(|| listing.clone());
    if cfg!(unix) {
        read.issue_base = changes::read_issue_base(shared, &scoped, context);
    }
    if !named_files {
        return if read.issue_base.is_some() {
            serde_json::to_string(&reply).unwrap_or(response)
        } else {
            response
        };
    }
    // Alternate-screen harvesting can replace the original window before
    // replying. In that case it clears continuity and supplies its own text.
    let text = if read.continued.is_some() {
        &context.full_text
    } else {
        &read.text
    };
    // Files and commits track newly printed rows separately, but see the
    // same window. Hash its rows once, outside either history lock.
    let window = (read.effective_offset.unwrap_or_default() == 0)
        .then(|| output::Window::new(read.source, read.format, context.revision, text));
    let (files, folders) = scoped.list(
        text,
        read.format,
        read.cols,
        context,
        window.clone(),
        named_folders,
    );
    read.files = Some(files);
    read.folders = named_folders.then_some(folders);
    if named_commits {
        let commits = changes::commit_marks(shared, &scoped, api_tx, context, read, text, window);
        read.commits = Some(if Arc::ptr_eq(&listing, &shared.current()) {
            commits
        } else {
            Vec::new()
        });
    }
    if prompt_pictures {
        read.prompt_pictures = Some(
            context
                .table
                .upgrade()
                // A scrolled visible window has no wire offset. Keep it
                // out of the cache even if its rows equal the live ones.
                .filter(|table| captured.at_live_end && !table.private)
                .map_or_else(Vec::new, |table| table.prompt_pictures.marks(text, read)),
        );
    }
    serde_json::to_string(&reply).unwrap_or(response)
}

#[derive(Default)]
struct Listing {
    server_generation: Option<u64>,
    scopes: Mutex<reach::Scopes>,
    projects: Mutex<reach::Projects>,
    base: Option<Arc<Listing>>,
    config: NamedFilesConfig,
    policy: SnapshotCell,
    clock: Clock,
}

/// What a listing's disk work is timed by.
struct Clock(fn() -> Instant);

impl Default for Clock {
    fn default() -> Self {
        Self(Instant::now)
    }
}

impl Listing {
    fn current_under(self: &Arc<Self>, server: &Arc<Self>) -> bool {
        Arc::ptr_eq(self, server)
            || self.server_generation.is_some_and(|generation| {
                server
                    .policy
                    .get()
                    .is_some_and(|current| current.generation == generation)
            })
    }
    fn list(
        &self,
        text: &str,
        format: ReadFormat,
        cols: Option<u16>,
        context: &ReadContext,
        window: Option<output::Window>,
        named_folders: bool,
    ) -> (Vec<NamedFileMark>, Vec<NamedFileMark>) {
        let Some(policy) = self.policy.get() else {
            return (Vec::new(), Vec::new());
        };
        let Some(table) = context.table.upgrade() else {
            return (Vec::new(), Vec::new());
        };
        let new_rows = window.map_or_else(Vec::new, |window| {
            table
                .ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .seen_output
                .observe(window)
        });
        let roots = table.tree.relative_roots(policy.generation);
        let Clock(now) = self.clock;
        // A repository can appear under a flat folder without a change to
        // the live folder itself. Keep its candidate answers request-local.
        let local;
        let cache = if policy.policy.flat.is_some() {
            local = Mutex::new(DiskAnswers::default());
            &local
        } else {
            &policy.answers
        };
        let mut answers = None;
        let found = find_marks(text, format, cols, |path| {
            let read = answers.get_or_insert_with(|| {
                let started = now();
                let folders = Arc::new(context.reach.folders(&policy.policy));
                let mut read = ReadAnswers::new(cache, folders);
                read.budget.spent = now().saturating_duration_since(started);
                read.include_folders = named_folders;
                read
            });
            read.accounted_answer(path, |folders, _, budget| {
                policy
                    .policy
                    .read_candidate(path, folders, named_folders, |spelling, folders| {
                        budget.probe(now, || policy.policy.check_named(spelling, folders))
                    })
            })
        });
        let Some(mut answers) = answers else {
            return table.publish_marks(Vec::new(), Vec::new(), &new_rows);
        };
        let mut found = found;
        if !roots.is_empty() && !answers.missing.is_empty() && !answers.budget.exhausted() {
            answers.seen.clear();
            answers.roots = roots;
            let fallback = find_marks(text, format, cols, |path| {
                let Some(relative) = answers.missing.get(path).cloned() else {
                    return Ok(None);
                };
                answers.accounted_answer(path, |folders, roots, budget| {
                    policy
                        .policy
                        .read_fallback(&relative, folders, roots, |spelling| {
                            budget.probe(now, || policy.policy.check_named(spelling, false))
                        })
                })
            });
            let left = MAX_MARKS.saturating_sub(found.len());
            let disjoint = |mark: &ConfirmedMark| {
                let first = mark.parts[0].line;
                let last = mark.parts.last().map_or(first, |part| part.line);
                let at = found.partition_point(|other| other.parts[0].line + 1 < first);
                found[at..]
                    .iter()
                    .take_while(|other| other.parts[0].line <= last)
                    .all(|other| !overlaps(mark, other))
            };
            let extra: Vec<_> = fallback
                .into_iter()
                .rev()
                .filter(disjoint)
                .take(left)
                .collect();
            found.extend(extra);
            found.sort_by_key(|mark| (mark.parts[0].line, mark.parts[0].start));
        }
        answers.budget.test_count();
        let (folders, files): (Vec<_>, Vec<_>) = found
            .into_iter()
            .partition(|mark| answers.folder_paths.contains(&mark.file.canonical));
        table.publish_marks(files, folders, &new_rows)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ConfirmedMark {
    file: Arc<ListedFile>,
    parts: Vec<NamedFilePart>,
    space_at_break: bool,
    at: Option<NamedFileLocation>,
    printed: Arc<str>,
}

struct BudgetExhausted;

fn find_marks(
    text: &str,
    format: ReadFormat,
    cols: Option<u16>,
    answer: impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Vec<ConfirmedMark> {
    find_marks_with(text, format, cols, crate::pane::strip_ansi, answer)
}

fn plain_row<'a>(
    row: &'a str,
    format: ReadFormat,
    strip: &mut impl FnMut(&str) -> String,
) -> Cow<'a, str> {
    if format == ReadFormat::Ansi && row.contains('\x1b') {
        Cow::Owned(strip(row))
    } else {
        Cow::Borrowed(row)
    }
}

fn find_marks_with(
    text: &str,
    format: ReadFormat,
    cols: Option<u16>,
    mut strip: impl FnMut(&str) -> String,
    mut answer: impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Vec<ConfirmedMark> {
    let rows: Vec<_> = text.split('\n').collect();
    let mut layouts = vec![finder::RowLayout::default(); rows.len()];
    let mut boundaries = Vec::with_capacity(rows.len());
    let (singles, complete) = find_single_marks(
        &rows,
        &mut layouts,
        &mut boundaries,
        format,
        cols,
        &mut strip,
        &mut answer,
    );
    if !complete || singles.len() == MAX_MARKS {
        return singles;
    }

    boundaries.reverse();
    choose_marks(
        singles,
        find_wraps(&boundaries, &layouts, cols, &mut answer),
    )
}

fn find_wraps(
    rows: &[finder::RowBoundary<'_>],
    layouts: &[finder::RowLayout],
    cols: Option<u16>,
    answer: &mut impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Vec<ConfirmedMark> {
    let edges = finder::RowLayout::wrap_edges(layouts, cols);
    let mut wraps = Vec::new();
    for line in (1..rows.len()).rev() {
        let left = layouts[line - 1];
        let right = layouts[line];
        let at_edge = edges[line - 1];
        if !right.can_continue() {
            continue;
        }
        let (first, second) = (&rows[line - 1], &rows[line]);
        let suffix_only = !at_edge;
        let inside = at_edge || left.continues_suffix_near_edge(right, cols);
        let between = left.breaks_between_words(&second.head.text, cols);
        let breaks = [
            (inside, finder::Break::InsideWord, suffix_only),
            (between, finder::Break::BetweenWords, false),
        ];
        for (_, at, suffix_only) in breaks.into_iter().filter(|(possible, ..)| *possible) {
            match confirm_wrap(first, second, line, at, suffix_only, answer) {
                Ok(Some(mark)) => {
                    wraps.push(mark);
                    break;
                }
                Ok(None) => {}
                Err(BudgetExhausted) => return wraps,
            }
        }
    }
    wraps
}

fn find_single_marks<'a>(
    rows: &[&'a str],
    layouts: &mut [finder::RowLayout],
    boundaries: &mut Vec<finder::RowBoundary<'a>>,
    format: ReadFormat,
    cols: Option<u16>,
    strip: &mut impl FnMut(&str) -> String,
    answer: &mut impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> (Vec<ConfirmedMark>, bool) {
    let mut found = Vec::new();
    let mut complete = true;
    for (line, raw) in rows.iter().enumerate().rev() {
        let plain = plain_row(raw, format, strip);
        let row = plain.as_ref();
        let layout = finder::RowLayout::new(row);
        layouts[line] = layout;
        let uncertain_suffix = layout.uncertain_suffix_end(layouts.get(line + 1).copied(), cols);
        let mut confirmed: BTreeMap<_, (_, finder::Candidate<'_>)> = BTreeMap::new();
        let mut exhausted = false;
        'groups: for group in finder::alternatives(row).into_iter().rev() {
            for candidate in group.candidates() {
                // Candidates are offered in preference order. An accepted
                // whole span claims its inner ranges, while disjoint pieces
                // can each name a file.
                if confirmed
                    .range(..candidate.bytes.end)
                    .next_back()
                    .is_some_and(|(_, (_, prior))| prior.bytes.end > candidate.bytes.start)
                {
                    continue;
                }
                let file = match answer(&candidate.path) {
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
            let at = candidate
                .at
                .filter(|_| uncertain_suffix != Some(candidate.bytes.end));
            found.push(ConfirmedMark {
                file,
                parts: vec![part],
                space_at_break: false,
                at,
                printed: candidate.path.as_ref().into(),
            });
        }
        if exhausted || found.len() == MAX_MARKS {
            complete = !exhausted;
            break;
        }
        boundaries.push(finder::RowBoundary::new(plain, layout));
    }
    found.reverse();
    (found, complete)
}

fn confirm_wrap(
    first: &finder::RowBoundary<'_>,
    second: &finder::RowBoundary<'_>,
    line: usize,
    at: finder::Break,
    suffix_only: bool,
    answer: &mut impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
) -> Result<Option<ConfirmedMark>, BudgetExhausted> {
    let Some(joined) = finder::wrapped_text(first, second, at) else {
        return Ok(None);
    };
    let part = |line, boundary: &finder::BoundaryPart<'_>, bytes: std::ops::Range<usize>| {
        let start = boundary.utf16_start + boundary.text[..bytes.start].encode_utf16().count();
        let text = &boundary.text[bytes];
        NamedFilePart {
            line,
            start,
            end: start + text.encode_utf16().count(),
            text: text.to_owned(),
        }
    };
    let first = first.tail();
    let second = &second.head;
    let mut candidates: Vec<_> = joined
        .candidates()
        .filter(|(candidate, _, _)| !suffix_only || candidate.at.is_some())
        .collect();
    candidates.sort_by_key(|(_, a, b)| {
        std::cmp::Reverse(
            first.text[a.clone()].encode_utf16().count()
                + second.text[b.clone()].encode_utf16().count(),
        )
    });
    for (candidate, a, b) in candidates {
        if let Some(file) = answer(&candidate.path)? {
            return Ok(Some(ConfirmedMark {
                file,
                parts: vec![part(line - 1, first, a), part(line, second, b)],
                space_at_break: at == finder::Break::BetweenWords,
                at: candidate.at,
                printed: candidate.path.as_ref().into(),
            }));
        }
    }
    Ok(None)
}

fn coverage(mark: &ConfirmedMark) -> usize {
    mark.parts.iter().map(|part| part.end - part.start).sum()
}

fn overlaps(a: &ConfirmedMark, b: &ConfirmedMark) -> bool {
    a.parts.iter().any(|a| {
        b.parts
            .iter()
            .any(|b| a.line == b.line && a.start < b.end && b.start < a.end)
    })
}

fn choose_marks(singles: Vec<ConfirmedMark>, mut wraps: Vec<ConfirmedMark>) -> Vec<ConfirmedMark> {
    // Settle competing joins before claiming any ranges. Equal joins keep
    // their confirmation order, which is newest row first.
    wraps.sort_by_key(|mark| std::cmp::Reverse(coverage(mark)));
    let mut occupied = BTreeMap::new();
    let mut winners = Vec::new();
    for wrap in wraps {
        if wrap.parts.iter().any(|part| {
            occupied
                .range((part.line, 0)..(part.line, part.end))
                .next_back()
                .is_some_and(|(_, end)| *end > part.start)
        }) {
            continue;
        }
        let start = singles.partition_point(|mark| mark.parts[0].line < wrap.parts[0].line);
        let end = singles.partition_point(|mark| mark.parts[0].line <= wrap.parts[1].line);
        let overlapping: Vec<_> = (start..end)
            .filter(|&index| overlaps(&singles[index], &wrap))
            .collect();
        let covered = overlapping
            .iter()
            .map(|&index| coverage(&singles[index]))
            .sum();
        let joined = coverage(&wrap);
        if joined < covered
            || (joined == covered
                && !overlapping
                    .iter()
                    .any(|&index| singles[index].printed.ends_with('/')))
        {
            continue;
        }
        for part in &wrap.parts {
            occupied.insert((part.line, part.start), part.end);
        }
        winners.push((wrap, overlapping));
    }

    // A replacement can free slots. Fill the remaining slots from the
    // newest disjoint wraps after those replacements have been applied.
    winners.sort_by_key(|(mark, _)| std::cmp::Reverse((mark.parts[0].line, mark.parts[0].start)));
    let mut keep = vec![true; singles.len()];
    let mut chosen = Vec::new();
    let mut extras = Vec::new();
    for (wrap, overlapping) in winners {
        if overlapping.iter().any(|&index| keep[index]) {
            for index in overlapping {
                keep[index] = false;
            }
            chosen.push(wrap);
        } else {
            extras.push(wrap);
        }
    }
    chosen.extend(
        singles
            .into_iter()
            .zip(keep)
            .filter_map(|(mark, keep)| keep.then_some(mark)),
    );
    chosen.extend(extras.into_iter().take(MAX_MARKS - chosen.len()));
    chosen.sort_by_key(|mark| (mark.parts[0].line, mark.parts[0].start));
    chosen
}

struct ReadAnswers<'a> {
    cache: &'a Mutex<DiskAnswers>,
    folders: Arc<Folders>,
    seen: HashMap<Box<str>, Option<Arc<ListedFile>>>,
    roots: Arc<[PathBuf]>,
    missing: HashMap<Box<str>, PathBuf>,
    include_folders: bool,
    folder_paths: HashSet<PathBuf>,
    budget: ReadBudget,
}

struct ReadBudget {
    lookups_left: usize,
    spent: Duration,
}

impl ReadBudget {
    fn exhausted(&self) -> bool {
        self.lookups_left == 0 || self.spent >= DISK_WORK_BUDGET
    }

    fn probe<T>(
        &mut self,
        now: impl Fn() -> Instant,
        probe: impl FnOnce() -> T,
    ) -> Result<T, BudgetExhausted> {
        if self.exhausted() {
            return Err(BudgetExhausted);
        }
        self.lookups_left -= 1;
        let start = now();
        let answer = probe();
        self.spent += now().saturating_duration_since(start);
        Ok(answer)
    }

    fn test_count(&self) {
        #[cfg(debug_assertions)]
        if let Some(home) = std::env::var_os("HOME")
            .filter(|_| std::env::var_os("HERDR_TEST_NAMED_READ_COUNTS").is_some())
        {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(PathBuf::from(home).join("named-read-counts"))
            {
                let _ = writeln!(file, "{}", MAX_CANDIDATES - self.lookups_left);
            }
        }
    }
}

impl<'a> ReadAnswers<'a> {
    fn new(cache: &'a Mutex<DiskAnswers>, folders: Arc<Folders>) -> Self {
        Self {
            cache,
            folders,
            seen: HashMap::new(),
            roots: Arc::default(),
            missing: HashMap::new(),
            include_folders: false,
            folder_paths: HashSet::new(),
            budget: ReadBudget {
                lookups_left: MAX_CANDIDATES,
                spent: Duration::ZERO,
            },
        }
    }

    #[cfg(test)]
    fn answer(
        &mut self,
        path: &str,
        now: impl Fn() -> Instant,
        resolve: impl FnOnce(&Folders) -> Option<ListedFile>,
    ) -> Result<Option<Arc<ListedFile>>, BudgetExhausted> {
        self.accounted_answer(path, |folders, _, budget| {
            budget.probe(now, || {
                resolve(folders).map_or(policy::Candidate::Refused, |file| {
                    policy::Candidate::Found(file, false)
                })
            })
        })
    }

    fn accounted_answer(
        &mut self,
        path: &str,
        resolve: impl FnOnce(
            &Folders,
            &[PathBuf],
            &mut ReadBudget,
        ) -> Result<policy::Candidate, BudgetExhausted>,
    ) -> Result<Option<Arc<ListedFile>>, BudgetExhausted> {
        if let Some(answer) = self.seen.get(path) {
            return Ok(answer.clone());
        }
        let key = CacheKey {
            path: path.into(),
            folders: self.folders.clone(),
            roots: self.roots.clone(),
            include_folders: self.include_folders,
        };
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key);
        let answer = if let Some(answer) = cached {
            answer
        } else {
            let answer = resolve(&self.folders, &self.roots, &mut self.budget)?;
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remember(key, answer.clone());
            answer
        };
        let answer = match answer {
            policy::Candidate::Found(file, folder) => {
                if folder {
                    self.folder_paths.insert(file.canonical.clone());
                }
                Some(Arc::new(file))
            }
            policy::Candidate::Missing(relative) => {
                self.missing.insert(path.into(), relative);
                None
            }
            policy::Candidate::Refused => None,
        };
        self.seen.insert(path.into(), answer.clone());
        Ok(answer)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: Box<str>,
    folders: Arc<Folders>,
    roots: Arc<[PathBuf]>,
    include_folders: bool,
}

type CachedPath = policy::Candidate;

#[derive(Default)]
struct DiskAnswers {
    by_key: HashMap<CacheKey, CachedPath>,
    oldest_first: VecDeque<(Instant, CacheKey)>,
}

impl DiskAnswers {
    fn get(&mut self, key: &CacheKey) -> Option<CachedPath> {
        self.expire(Instant::now());
        self.by_key.get(key).cloned()
    }

    fn remember(&mut self, key: CacheKey, answer: CachedPath) {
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
pub(crate) struct PaneFiles {
    resolving: Arc<changes::PaneResolvers>,
    scoped: Mutex<Option<reach::Scoped>>,
    pub(crate) private: bool,
    ids: Mutex<IdTable>,
    link_ids: Mutex<links::Ids>,
    entry_ids: Mutex<open::EntryIds>,
    changed_ids: Mutex<changes::IdTable>,
    // The checkout ids this pane was given, and its commit ids.
    checkouts: Mutex<changes::Grants>,
    commits: Mutex<changes::CommitTable>,
    named_commits: changes::NamedCommits,
    commit_files: Mutex<changes::CommitFileTable>,
    // The pane's current pass over its checkouts' counts.
    count_fill: Mutex<changes::CountFill>,
    named_discovery: changes::NamedDiscovery,
    written: written::PaneWritten,
    prompt_pictures: prompt_pictures::Pictures,
    tree: changes::TreeState,
    work_search: Mutex<Option<Arc<changes::SearchQuestion>>>,
    // A listing or a pane read can still hold the table after the pane closes.
    retired: AtomicBool,
    ticket_readers: Mutex<Vec<Weak<std::net::TcpStream>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct FileLookup {
    file: ListedFile,
    pane: Weak<PaneFiles>,
    scope: FileScope,
    context: Option<changes::Context>,
    /// The entry the id names inside this file, which is then an archive.
    entry: Option<open::FoundEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileScope {
    Named,
    Link,
    WrittenOutside,
    PromptPicture(Arc<prompt_pictures::Found>),
    Checkout,
    Flat(changes::FlatRoot),
}

impl FileLookup {
    pub(crate) fn with_reach(mut self, reach: PaneReach) -> Self {
        self.context = Some(changes::Context::for_file(reach, self.pane.clone()));
        self
    }
}

impl PartialEq for FileLookup {
    fn eq(&self, other: &Self) -> bool {
        self.file == other.file
            && self.scope == other.scope
            && Weak::ptr_eq(&self.pane, &other.pane)
    }
}

impl PaneFiles {
    pub(crate) fn private() -> Self {
        Self {
            private: true,
            ..Self::default()
        }
    }
    pub(crate) fn retire(self: &Arc<Self>) {
        self.retired.store(true, Ordering::Release);
        if self.private {
            for socket in self
                .ticket_readers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain(..)
                .filter_map(|weak| weak.upgrade())
            {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        }
        self.named_commits.retire();
        self.update_written_session(None);
        // What the pane was given goes with it, even while a reply still
        // holds the table.
        *self
            .checkouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = changes::Grants::default();
        *self.commits.lock().unwrap_or_else(PoisonError::into_inner) =
            changes::CommitTable::default();
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn publish(&self, found: Vec<ConfirmedMark>) -> Vec<NamedFileMark> {
        self.publish_marks(found, Vec::new(), &[]).0
    }

    fn publish_marks(
        &self,
        found: Vec<ConfirmedMark>,
        folders: Vec<ConfirmedMark>,
        new_rows: &[bool],
    ) -> (Vec<NamedFileMark>, Vec<NamedFileMark>) {
        if self.is_retired() {
            return (Vec::new(), Vec::new());
        }
        let mut table = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        table.scanned = true;
        let read_at = Instant::now();
        let marks: Vec<_> = found
            .into_iter()
            .filter_map(
                |ConfirmedMark {
                     file,
                     parts,
                     space_at_break,
                     at,
                     printed,
                 }| {
                    let newly_printed = parts
                        .iter()
                        .any(|part| new_rows.get(part.line) == Some(&true));
                    Some(NamedFileMark {
                        id: table.remember(
                            file,
                            printed,
                            newly_printed,
                            NamedAt::printed(read_at, &parts),
                        )?,
                        parts,
                        space_at_break,
                        at,
                    })
                },
            )
            .collect();
        table.evict_oldest_except(marks.iter().map(|mark| mark.id.as_str()));
        drop(table);
        let folder_marks = self.tree.name_marks(folders, new_rows, read_at);
        (marks, folder_marks)
    }

    /// The canonical paths of the files this pane named, newest first.
    /// The files the pane named, newest first.
    fn named_entries(&self) -> Vec<IdEntry> {
        let table = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        table
            .by_printing
            .values()
            .rev()
            .filter_map(|id| table.by_id.get(id).cloned())
            .collect()
    }

    fn has_named_files(&self) -> bool {
        !self
            .ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_id
            .is_empty()
    }

    fn named_entry(&self, canonical: &std::path::Path, seq: u64) -> Option<IdEntry> {
        let ids = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = ids.by_id.get(ids.by_path.get(canonical)?)?;
        (entry.seq == seq).then(|| entry.clone())
    }

    pub(crate) fn lookup(&self, file_id: &str) -> Option<ListedFile> {
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_id
            .get(file_id)
            .map(|entry| (*entry.file).clone())
    }

    pub(crate) fn lookup_for_open(self: &Arc<Self>, file_id: &str) -> Option<FileLookup> {
        if open::is_entry(file_id) {
            let entry = self
                .entry_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .find(file_id)?;
            // The archive is found, and later judged, as when it is read itself.
            let mut archive = self.lookup_for_open(entry.key.file_id())?;
            archive.entry = Some(entry);
            return Some(archive);
        }
        let (file, scope) = if file_id.starts_with("pp_") {
            let picture = self.prompt_pictures.find(file_id)?;
            // A picture has no file path. Its record is only accessible to the
            // positioned reader, never to path-based operations.
            (
                ListedFile {
                    canonical: PathBuf::new(),
                    spelling: PathBuf::new(),
                },
                FileScope::PromptPicture(Arc::new(picture)),
            )
        } else if file_id.starts_with("g_") {
            (
                self.changed_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .named_file(file_id)?,
                FileScope::Checkout,
            )
        } else if file_id.starts_with("ff_") {
            let (file, root) = self.tree.flat_file(file_id)?;
            (file, FileScope::Flat(root))
        } else if file_id.starts_with("w_") {
            (self.written.open(file_id)?, FileScope::WrittenOutside)
        } else if links::is_link(file_id) {
            (
                self.link_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .lookup(file_id)?,
                FileScope::Link,
            )
        } else {
            (self.lookup(file_id)?, FileScope::Named)
        };
        Some(FileLookup {
            file,
            pane: Arc::downgrade(self),
            scope,
            context: None,
            entry: None,
        })
    }

    pub(crate) fn update_picture_session(&self, session: Option<&WrittenSession>) {
        if !self.private {
            self.prompt_pictures.sync(session);
        }
    }

    pub(crate) fn update_written_session(self: &Arc<Self>, session: Option<WrittenSession>) {
        self.update_picture_session(session.as_ref());
        written::PaneWritten::sync(self, session);
    }
}

/// Printings seen in one read share a time. Terminal position orders
/// them across the separate file and folder tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NamedAt {
    time: Instant,
    position: (usize, usize),
}

impl NamedAt {
    fn printed(time: Instant, parts: &[NamedFilePart]) -> Self {
        let position = parts
            .iter()
            .map(|part| (part.line, part.start))
            .max()
            .unwrap_or_default();
        Self { time, position }
    }

    fn opened() -> Self {
        Self {
            time: Instant::now(),
            position: (usize::MAX, usize::MAX),
        }
    }
}

#[derive(Debug, Clone)]
struct IdEntry {
    file: Arc<ListedFile>,
    original: Arc<ListedFile>,
    printed: Arc<str>,
    seq: u64,
    named_at: NamedAt,
}

#[derive(Debug, Default)]
struct IdTable {
    scanned: bool,
    by_id: HashMap<String, IdEntry>,
    by_path: HashMap<PathBuf, String>,
    oldest_first: VecDeque<String>,
    by_printing: BTreeMap<(NamedAt, u64), String>,
    seq: u64,
    seen_output: output::Seen,
}

impl IdTable {
    fn remember(
        &mut self,
        file: Arc<ListedFile>,
        printed: Arc<str>,
        newly_printed: bool,
        named_at: NamedAt,
    ) -> Option<String> {
        if let Some(id) = self.by_path.get(&file.canonical) {
            if let Some(stored) = self.by_id.get_mut(id) {
                stored.file = file;
                if newly_printed && named_at > stored.named_at {
                    self.by_printing.remove(&(stored.named_at, stored.seq));
                    stored.named_at = named_at;
                    self.by_printing
                        .insert((stored.named_at, stored.seq), id.clone());
                }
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
        self.seq += 1;
        self.by_printing.insert((named_at, self.seq), id.clone());
        self.by_id.insert(
            id.clone(),
            IdEntry {
                original: file.clone(),
                file,
                printed,
                seq: self.seq,
                named_at,
            },
        );
        Some(id)
    }

    fn evict_oldest_except<'a>(&mut self, published: impl Iterator<Item = &'a str>) {
        let excess = self.by_id.len().saturating_sub(MAX_PANE_FILES);
        if excess == 0 {
            return;
        }
        let published: HashSet<_> = published.collect();
        let evicted: Vec<_> = self
            .by_printing
            .iter()
            .filter(|(_, id)| !published.contains(id.as_str()))
            .take(excess)
            .map(|(&printing, _)| printing)
            .collect();
        for printing in evicted {
            if let Some(entry) = self
                .by_printing
                .remove(&printing)
                .and_then(|id| self.by_id.remove(&id))
            {
                self.by_path.remove(&entry.file.canonical);
            }
        }
        self.oldest_first.retain(|id| self.by_id.contains_key(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_picture_poll_passes_the_window_once_for_all_marks() {
        let (_, app_rx) = crate::api::request_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            app_rx,
            Default::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("poll")];
        app.state.ensure_test_terminals();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let pane_id = app.public_pane_id(0, pane).unwrap();
        let rows = "ordinary terminal output\r\n".repeat(1000);
        app.state.insert_test_runtime(
            pane,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                80,
                24,
                1_000_000,
                rows.as_bytes(),
            ),
        );
        let shared = SharedNamedFiles::default();
        shared
            .current()
            .policy
            .publish(policy::Policy::new(None, [], &[], &[], []));
        let mut params: PaneReadParams = serde_json::from_value(serde_json::json!({
            "pane_id":pane_id,"source":"recent_unwrapped","lines":1000,"format":"ansi",
            "continuity":true,"named_files":true,"named_commits":true,"named_folders":true,"prompt_pictures":true
        })).unwrap();
        for (continued, disabled) in [(false, false), (true, false), (false, true)] {
            if !continued {
                params.continue_from = None;
            }
            let (tx, mut requests) = crate::api::request_channel();
            let request = params.clone();
            let reader_shared = shared.clone();
            let reader = tokio::task::spawn_blocking(move || {
                output::HASH_PASSES.set(0);
                let wire = handle_read("poll".into(), request, &tx, &reader_shared);
                (wire, output::HASH_PASSES.get())
            });
            let msg = requests.recv().await.unwrap();
            let raw = app.handle_api_request(msg.request);
            if disabled {
                // A reload between capture and listing must still return the pane text.
                shared.apply_reloaded_config(&NamedFilesConfig {
                    enabled: false,
                    ..Default::default()
                });
            }
            msg.respond_to.send(raw.clone()).unwrap();
            let (wire, passes) = reader.await.unwrap();
            let reply: SuccessResponse = serde_json::from_str(&wire).unwrap();
            let ResponseResult::PaneRead { read } = reply.result else {
                panic!("expected pane read")
            };
            assert_eq!(read.continued.is_some(), continued);
            assert_eq!(read.text.is_empty(), continued);
            if !continued {
                assert!(read.text.contains("ordinary terminal output"))
            }
            if disabled {
                assert!(
                    read.files.is_none()
                        && read.commits.is_none()
                        && read.folders.is_none()
                        && read.prompt_pictures.is_none()
                );
                assert_eq!(passes, 0);
                continue;
            }
            assert_eq!(read.prompt_pictures, Some(Vec::new()));
            assert!(read.files.is_some() && read.folders.is_some() && read.commits.is_some());
            assert_eq!(
                (raw.contains("ordinary terminal output"), passes),
                (false, 1)
            );
            params.continue_from = Some(read.continuity.unwrap().token);
        }
    }

    #[tokio::test]
    async fn named_file_lookup_captures_the_current_pane_context() {
        let (_, rx) = crate::api::request_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            rx,
            Default::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("files")];
        app.state.ensure_test_terminals();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let pane_id = app.public_pane_id(0, pane).unwrap();
        app.state.insert_test_runtime(
            pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        let capture = ReadCapture::default();
        let mut params: PaneReadParams = serde_json::from_value(serde_json::json!({
            "pane_id":pane_id, "named_files":true,"source":"recent_unwrapped","format":"text","lines":24
        })).unwrap();
        params.named_files_capture = Some(capture.clone());
        app.handle_api_request(Request {
            id: "read".into(),
            method: Method::PaneRead(params),
        });
        let table = capture
            .0
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .context
            .table
            .upgrade()
            .unwrap();
        let id = &table.publish(vec![mark(0, listed("file.txt", "file.txt"))])[0].id;
        let (_, found) = app.lookup_named_file(&pane_id, id);
        assert!(found.unwrap().context.is_some());
    }

    fn listed(canonical: &str, spelling: &str) -> Arc<ListedFile> {
        Arc::new(ListedFile {
            canonical: canonical.into(),
            spelling: spelling.into(),
        })
    }

    fn mark(line: usize, file: Arc<ListedFile>) -> ConfirmedMark {
        let text = file.spelling.display().to_string();
        let end = text.encode_utf16().count();
        ConfirmedMark {
            file,
            printed: text.as_str().into(),
            parts: vec![NamedFilePart {
                line,
                start: 0,
                end,
                text,
            }],
            space_at_break: false,
            at: None,
        }
    }

    fn list_fixture(text: &str, cols: u16, files: &[&str]) -> Vec<NamedFileMark> {
        PaneFiles::default().publish(find_marks(text, ReadFormat::Text, Some(cols), |path| {
            Ok(files.contains(&path).then(|| listed(path, path)))
        }))
    }

    fn at_pane_edge(fragment: &str, cols: usize) -> String {
        format!("{fragment:>cols$}")
    }

    #[test]
    fn named_files_wraps_at_the_rail_in_titled_and_divided_boxes() {
        let body = "│ Review the generated reports │\n│ Wrote docs/reports/overvi    │\n│ ew.md                        │";
        for rows in [
            format!("╭─ Output ─────────────────────╮\n{body}\n╰──────────────────────────────╯"),
            format!("│ Output                       │\n├──────────────────────────────┤\n{body}"),
        ] {
            let marks = list_fixture(&rows, 80, &["docs/reports/overview.md"]);
            assert_eq!(marks.len(), 1, "{rows}");
            assert_eq!(marks[0].parts.len(), 2);
            assert_eq!(marks[0].parts[0].text, "docs/reports/overvi");
            assert_eq!(marks[0].parts[1].text, "ew.md");
        }
    }

    #[test]
    fn named_files_keeps_apostrophes_inside_url_tokens() {
        for row in [
            "https://example.invalid/team's/report.md",
            "https://en.wikipedia.org/wiki/Foo's_(report.md)",
            "--url=https://example.invalid/(report.md)",
            "url=https://example.invalid/(report.md)",
            "\"--url=https://example.invalid/(report.md)\"",
        ] {
            assert!(
                list_fixture(row, 120, &["s/report.md", "report.md"]).is_empty(),
                "{row}"
            );
        }
        let marks = list_fixture(
            "'https://example.invalid/team's/report.md' and 'docs/live notes.md'",
            120,
            &["s/report.md", "report.md", "docs/live notes.md"],
        );
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].parts[0].text, "docs/live notes.md");
    }

    #[test]
    fn named_files_wrap_boundary_and_continuation_cases() {
        let edge = |text| at_pane_edge(text, 60);
        let wide_box_content = format!("│{:>59}", "docs/");
        let cases = [
            (
                "padded rail",
                format!("{:<59}│\n{:<59}│", "│ ls docs/", "│ README.md"),
                &["docs/README.md", "README.md"][..],
                &["README.md"][..],
                None,
            ),
            (
                "early command",
                "ls docs/\nREADME.md".into(),
                &["docs/README.md", "README.md"],
                &["README.md"],
                None,
            ),
            (
                "overwide box with pane-aligned text",
                format!("{wide_box_content:<79}│\nREADME.md"),
                &["docs/README.md", "README.md"],
                &["README.md"],
                None,
            ),
            (
                "short pair without edge evidence",
                "Saved docs/rep\nort.md".into(),
                &["docs/report.md"],
                &[],
                None,
            ),
            (
                "overwide logical line",
                format!("{} ls docs/\nREADME.md", "x".repeat(62)),
                &["docs/README.md", "README.md"],
                &["README.md"],
                None,
            ),
            (
                "test count",
                format!("{}\n2 tests passed.", edge("src/lib.rs:4")),
                &["src/lib.rs"],
                &["src/lib.rs:4"],
                Some(4),
            ),
            (
                "lowercase sentence",
                format!("{}\nsee also notes.md", edge("docs/")),
                &["docs/see", "notes.md"],
                &["notes.md"],
                None,
            ),
            (
                "longer standalone on the right",
                format!("{}\ndocs[archive]/guide.md", edge("out/")),
                &["out/docs", "docs[archive]/guide.md"],
                &["docs[archive]/guide.md"],
                None,
            ),
            (
                "longer earlier join",
                format!("{}\n{}\n.bak", edge("docs/super-long-"), edge("name.md")),
                &["docs/super-long-name.md", "name.md.bak"],
                &["docs/super-long-", "name.md"],
                None,
            ),
            (
                "host-like continuation",
                format!("{}\nwww.site/path.md", edge("docs/")),
                &["docs/www.site/path.md"],
                &[],
                None,
            ),
            (
                "schemeless continuation",
                format!("{}\n//site/path.md", edge("docs/")),
                &["docs///site/path.md"],
                &[],
                None,
            ),
            (
                "branch gutter",
                format!("{}\n  └ ort.md", edge("docs/rep")),
                &["docs/report.md"],
                &["docs/rep", "ort.md"],
                None,
            ),
            (
                "line gutter",
                format!("{}\n├─ ort.md", edge("docs/rep")),
                &["docs/report.md"],
                &["docs/rep", "ort.md"],
                None,
            ),
            (
                "corner gutter",
                format!("{}\n╰ ort.md", edge("docs/rep")),
                &["docs/report.md"],
                &["docs/rep", "ort.md"],
                None,
            ),
            (
                "uppercase tail",
                format!("{}\nME for details", edge("docs/READ")),
                &["docs/README"],
                &["docs/READ", "ME"],
                None,
            ),
            (
                "suffix with punctuation",
                format!("{}\n42.", edge("docs/report.md:")),
                &["docs/report.md"],
                &["docs/report.md:", "42"],
                Some(42),
            ),
            (
                "oversized prefix",
                format!(
                    "a{} {}\n-done.md",
                    "\u{301}".repeat(2044),
                    at_pane_edge("docs/report", 58)
                ),
                &["docs/report-done.md"],
                &["docs/report", "-done.md"],
                None,
            ),
            (
                "oversized continuation",
                format!("{}\nort.md {}", edge("docs/rep"), "q".repeat(4096)),
                &["docs/report.md"],
                &["docs/rep", "ort.md"],
                None,
            ),
            (
                "oversized token",
                format!("{}\n{}", edge("docs/rep"), "x".repeat(4096) + ".md"),
                &["docs/report.md"],
                &[],
                None,
            ),
            (
                "embedded URL",
                "\"see docs/readme.md API=https://host.invalid/(notes.md)\"".into(),
                &["docs/readme.md", "notes.md"],
                &["docs/readme.md"],
                None,
            ),
            (
                "Markdown link text",
                "[doc.md](https://host.invalid/(notes.md))".into(),
                &["doc.md", "notes.md"],
                &["doc.md"],
                None,
            ),
        ];
        for (name, rows, files, expected, location) in cases {
            let marks = list_fixture(&rows, 60, files);
            let parts = marks
                .iter()
                .flat_map(|mark| &mark.parts)
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>();
            assert_eq!(&parts, expected, "{name}");
            assert_eq!(
                marks
                    .iter()
                    .find_map(|mark| mark.at.as_ref().map(|at| at.line)),
                location,
                "{name}"
            );
        }
    }

    #[test]
    fn named_files_wrap_keeps_single_marks_on_tie() {
        let rows = format!("{}\nbar.md", at_pane_edge("foo.md", 60));
        let marks = list_fixture(&rows, 60, &["foo.mdbar.md", "foo.md", "bar.md"]);
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert_eq!(marks[0].parts.len(), 1);
        assert_eq!(marks[0].parts[0].text, "foo.md");
        assert_eq!(marks[1].parts.len(), 1);
        assert_eq!(marks[1].parts[0].text, "bar.md");
        assert_ne!(marks[0].id, marks[1].id);
    }

    #[test]
    fn named_files_wrap_joins_a_folder_prefix_on_tie() {
        let rows = format!("{}\nbase.txt", at_pane_edge("./src/", 60));
        let marks = list_fixture(&rows, 60, &["./src/base.txt", "./src/", "base.txt"]);
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].parts.len(), 2);
        assert_eq!(marks[0].parts[0].text, "./src/");
        assert_eq!(marks[0].parts[1].text, "base.txt");
    }

    #[test]
    fn named_files_wrap_completes_a_line_number_before_punctuation() {
        let path = "src/api/named_files/finder.rs";
        let line = format!("{path}:14");
        let shorter = format!("{path}:1");
        for (first, second, prefix, tail) in [
            (
                format!("⎿  See the implementation ({line}"),
                "2)",
                line.as_str(),
                "2",
            ),
            (at_pane_edge(&line, 60), "2.", line.as_str(), "2"),
            (at_pane_edge(&shorter, 60), "42,", shorter.as_str(), "42"),
            (
                at_pane_edge(&format!("({shorter}"), 60),
                "42. )",
                shorter.as_str(),
                "42",
            ),
        ] {
            let rows = format!("{first}\n{second}");
            let marks = list_fixture(&rows, 60, &[path]);
            assert_eq!(marks.len(), 1, "{rows}: {marks:?}");
            assert_eq!(
                marks[0]
                    .parts
                    .iter()
                    .map(|part| part.text.as_str())
                    .collect::<Vec<_>>(),
                [prefix, tail],
                "{rows}"
            );
            assert_eq!(marks[0].at.as_ref().map(|at| at.line), Some(142), "{rows}");
        }
    }

    #[test]
    fn named_files_numbered_items_are_separate_from_a_line_suffix() {
        let path = "src/api/named_files/finder.rs";
        for (line, item) in [(14, "2) run the tests"), (1, "42. Next step")] {
            let prefix = format!("{path}:{line}");
            let first = at_pane_edge(&prefix, 60);
            let rows = format!("{first}\n{item}");
            let marks = list_fixture(&rows, 60, &[path]);
            assert_eq!(marks.len(), 1, "{rows}: {marks:?}");
            assert_eq!(marks[0].parts.len(), 1, "{rows}");
            assert_eq!(marks[0].parts[0].text, prefix);
            assert_eq!(marks[0].at.as_ref().map(|at| at.line), Some(line));
        }
    }

    #[test]
    fn named_files_lists_the_file_without_an_uncompleted_edge_suffix() {
        let path = "src/api/named_files/finder.rs";
        let prefix = format!("{path}:1844674407370955161");
        let rows = format!("{}\n60,", at_pane_edge(&prefix, 60));
        for (cols, expected) in [(60, None), (61, Some(1_844_674_407_370_955_161))] {
            let marks = list_fixture(&rows, cols, &[path]);
            assert_eq!(marks.len(), 1, "{marks:?}");
            assert_eq!(marks[0].parts.len(), 1);
            assert_eq!(marks[0].parts[0].text, prefix);
            assert_eq!(marks[0].at.as_ref().map(|at| at.line), expected, "{cols}");
        }
    }

    #[test]
    fn named_files_wraps_preserve_the_single_row_budget() {
        let text = format!("{}\nbar.md new.md", at_pane_edge("foo.md", 60));
        let cache = Mutex::new(DiskAnswers::default());
        let folders = Arc::new(Folders {
            foreground: None,
            pane: None,
        });
        let clock = Cell::new(Instant::now());
        let mut answers = ReadAnswers::new(&cache, folders);
        let mut attempted = Vec::new();
        let marks = find_marks(&text, ReadFormat::Text, Some(60), |path| {
            answers.answer(
                path,
                || clock.get(),
                |_| {
                    attempted.push(path.to_owned());
                    clock.set(clock.get() + DISK_WORK_BUDGET);
                    ["foo.md", "bar.md", "new.md"]
                        .contains(&path)
                        .then(|| ListedFile {
                            canonical: path.into(),
                            spelling: path.into(),
                        })
                },
            )
        });
        assert_eq!(attempted, ["new.md"]);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].parts[0].text, "new.md");
    }

    #[test]
    fn named_files_wrap_preserves_ranges_and_separates_unrelated_rows() {
        let partial = "Saved docs/rep";
        let cases: &[(&str, &str, &str, &[&str])] = &[
            (
                "Saved docs/re",
                "port.md",
                "docs/report.md",
                &["docs/re", "port.md"],
            ),
            (
                "😀 界e\u{301} docs/界",
                "😀e\u{301}.md:42:5",
                "docs/界😀e\u{301}.md",
                &["docs/界", "😀e\u{301}.md:42:5"],
            ),
            (
                "漢字 😀 docs/界",
                "│\t  e\u{301}😀.md",
                "docs/界e\u{301}😀.md",
                &["docs/界", "e\u{301}😀.md"],
            ),
            ("docs/a.md:42", ":7", "docs/a.md", &["docs/a.md:42", ":7"]),
            ("docs/a.md:4", "2-55", "docs/a.md", &["docs/a.md:4", "2-55"]),
            (
                "│ docs/rep",
                "│  │ ort.md",
                "docs/report.md",
                &["docs/rep", "ort.md"],
            ),
            (
                "a\tb docs/ex",
                "am.md",
                "docs/exam.md",
                &["docs/ex", "am.md"],
            ),
            (
                "[docs/rep",
                "ort.md](https://example.invalid/a.md)",
                "docs/report.md",
                &["docs/rep", "ort.md"],
            ),
            (
                "Read ./src",
                "/lib.rs",
                "./src/lib.rs",
                &["./src", "/lib.rs"],
            ),
            (
                "Build app/[i",
                "d]/page.tsx",
                "app/[id]/page.tsx",
                &["app/[i", "d]/page.tsx"],
            ),
            ("Read docs/", "1. File.md", "docs/1", &[]),
            ("Read docs/", "2) Read this", "docs/2", &[]),
            ("Read docs/", "* Read this", "docs/*", &[]),
            ("Read docs/", "> Start here", "docs/>", &[]),
            ("Read docs/", "# Start here", "docs/#", &[]),
            ("Read docs/", "OK.", "docs/OK", &[]),
            ("Read docs/", "╭─────╮\n report.md", "docs/report.md", &[]),
            ("Read docs/", "⎿   ", "docs/report.md", &[]),
            (
                partial,
                "https://host.invalid/(ort.md)",
                "docs/report.md",
                &[],
            ),
        ];
        for &(first, second, file, expected) in cases {
            let cols = unicode_width::UnicodeWidthStr::width(first) as u16;
            let marks = list_fixture(&format!("{first}\n{second}"), cols, &[file]);
            let parts = marks
                .iter()
                .flat_map(|mark| &mark.parts)
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>();
            assert_eq!(&parts, expected, "{first} / {second}");
            for part in marks.iter().flat_map(|mark| &mark.parts) {
                let row = [first, second][part.line];
                let units: Vec<_> = row.encode_utf16().collect();
                assert_eq!(
                    String::from_utf16(&units[part.start..part.end]).unwrap(),
                    part.text
                );
            }
        }
        for (rows, cols) in [("│││\n│ │   ", 60), ("│\n│", 0), ("😀\n│", 1)] {
            assert!(list_fixture(rows, cols, &[]).is_empty(), "{rows}");
        }
        for (rows, cols, file) in [
            (
                format!("{}docs/report\n-done.md", "x ".repeat(2042)),
                200,
                "docs/report-done.md",
            ),
            (
                format!("{}😀docs/\na.md", "x".repeat(4095)),
                80,
                "docs/a.md",
            ),
            (
                format!("docs/x.md{}\n.md", "x".repeat(4100)),
                80,
                "docs/x.md",
            ),
            (
                format!("{}\nSee docs/\nreport.md", "z".repeat(70)),
                80,
                "docs/report.md",
            ),
        ] {
            assert!(list_fixture(&rows, cols, &[file]).is_empty(), "{file}");
        }
        let marks = list_fixture(
            "Read out/\napp/(auth)/page.tsx",
            9,
            &["out/app", "app/(auth)/page.tsx"],
        );
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].parts.len(), 1);
        assert_eq!(marks[0].parts[0].text, "app/(auth)/page.tsx");
        let diff = "--- a/src/test.md\n+++ b/src/test.md";
        let marks = list_fixture(
            diff,
            17,
            &["a/src/test.md", "b/src/test.md", "a/src/test.md+++"],
        );
        assert_eq!(
            marks
                .iter()
                .map(|mark| mark.parts[0].text.as_str())
                .collect::<Vec<_>>(),
            ["a/src/test.md", "b/src/test.md"]
        );
        assert!(marks.iter().all(|mark| mark.parts.len() == 1));
    }

    #[test]
    fn named_files_wrap_uses_only_free_mark_slots() {
        for newer in [510, 511, 512] {
            let rows = format!(
                "docs/report.\nmd newer.md\n{}",
                "ordinary.md\n".repeat(newer)
            );
            let marks = list_fixture(&rows, 12, &["docs/report.md", "newer.md", "ordinary.md"]);
            assert_eq!(marks.len(), 512);
            assert_eq!(
                marks.iter().filter(|mark| mark.parts.len() == 2).count(),
                usize::from(newer == 510)
            );
            assert_eq!(marks.last().unwrap().parts[0].line, newer + 1);
        }
    }

    // Single-row traversal before wrapped paths. The comparison windows
    // use one candidate per group, where quote fallback does not differ.
    fn base_single_marks(
        text: &str,
        format: ReadFormat,
        strip: &mut impl FnMut(&str) -> String,
        mut answer: impl FnMut(&str) -> Result<Option<Arc<ListedFile>>, BudgetExhausted>,
    ) -> Vec<ConfirmedMark> {
        let mut found = Vec::new();
        let rows: Vec<_> = text.split('\n').collect();
        'rows: for (line, raw) in rows.into_iter().enumerate().rev() {
            let plain = plain_row(raw, format, strip);
            for group in finder::alternatives(&plain).into_iter().rev() {
                for candidate in group.candidates() {
                    let file = match answer(&candidate.path) {
                        Ok(Some(file)) => file,
                        Ok(None) => continue,
                        Err(BudgetExhausted) => break 'rows,
                    };
                    let start = plain[..candidate.bytes.start].encode_utf16().count();
                    let text = &plain[candidate.bytes];
                    let part = NamedFilePart {
                        line,
                        start,
                        end: start + text.encode_utf16().count(),
                        text: text.to_owned(),
                    };
                    found.push(ConfirmedMark {
                        file,
                        parts: vec![part],
                        space_at_break: false,
                        at: candidate.at,
                        printed: candidate.path.as_ref().into(),
                    });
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

    #[test]
    fn named_files_wrap_comparison_keeps_base_marks_and_lookup_order() {
        struct TestFiles(PathBuf);
        impl Drop for TestFiles {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).unwrap();
        let root = std::env::temp_dir().join(format!("listing-{:016x}", u64::from_ne_bytes(nonce)));
        std::fs::create_dir(&root).unwrap();
        let root = TestFiles(root);
        std::fs::create_dir(root.0.join("src")).unwrap();
        let rows = (0..1000)
            .map(|index| {
                let path = format!("src/check-{index:04}.rs");
                if index % 10 < 3 {
                    std::fs::write(root.0.join(&path), b"fixture").unwrap();
                }
                if index % 2 == 0 {
                    at_pane_edge(&format!("Checking {path}"), 60)
                } else {
                    format!("{path} checked")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let run = |base| {
            let cache = Mutex::new(DiskAnswers::default());
            let mut answers = ReadAnswers::new(
                &cache,
                Arc::new(Folders {
                    foreground: None,
                    pane: None,
                }),
            );
            let now = Instant::now();
            let mut lookups = Vec::new();
            let answer = |path: &str| {
                answers.answer(
                    path,
                    || now,
                    |_| {
                        lookups.push(path.to_owned());
                        root.0.join(path).is_file().then(|| ListedFile {
                            canonical: path.into(),
                            spelling: path.into(),
                        })
                    },
                )
            };
            let marks = if base {
                base_single_marks(
                    &rows,
                    ReadFormat::Text,
                    &mut crate::pane::strip_ansi,
                    answer,
                )
            } else {
                find_marks(&rows, ReadFormat::Text, Some(60), answer)
            };
            (marks, lookups)
        };
        let (base_marks, base_lookups) = run(true);
        let (head_marks, head_lookups) = run(false);
        assert_eq!(base_marks.len(), 300);
        assert_eq!(head_marks, base_marks);
        assert_eq!(base_lookups.len(), 1000);
        assert!(head_lookups.starts_with(&base_lookups));
        assert_eq!(head_lookups.len(), MAX_CANDIDATES);
        println!(
            "comparison: {} identical marks, {} base lookups, {} head lookups after wraps",
            base_marks.len(),
            base_lookups.len(),
            head_lookups.len()
        );
    }

    #[test]
    fn named_files_wrap_converts_only_needed_ansi_rows() {
        let mut samples = Vec::new();
        for (case, content, cols, available, expected_marks) in [
            (
                "mark limit",
                at_pane_edge("output.rs", 69),
                69,
                Some("output.rs"),
                512,
            ),
            (
                "missing file",
                "Build skipped report/missing.rs".to_owned(),
                80,
                None,
                0,
            ),
        ] {
            for lines in [1000, 4096] {
                let row = format!("\x1b[32m{content}\x1b[0m\n");
                let text = row.repeat(lines);
                let sample = |base| {
                    let mut bytes = 0;
                    let mut elapsed = Duration::ZERO;
                    let mut strip = |row: &str| {
                        bytes += row.len();
                        let started = Instant::now();
                        let plain = crate::pane::strip_ansi(row);
                        elapsed += started.elapsed();
                        plain
                    };
                    let answer =
                        |path: &str| Ok((Some(path) == available).then(|| listed(path, path)));
                    let marks = if base {
                        base_single_marks(&text, ReadFormat::Ansi, &mut strip, answer)
                    } else {
                        find_marks_with(&text, ReadFormat::Ansi, Some(cols), &mut strip, answer)
                    };
                    assert_eq!(marks.len(), expected_marks, "{case}, {lines} rows");
                    (bytes, elapsed)
                };
                let (base_bytes, _) = sample(true);
                let (head_bytes, _) = sample(false);
                let visited = if available.is_some() { 512 } else { lines };
                assert_eq!(base_bytes, visited * (row.len() - 1));
                samples.push((case, lines, base_bytes, head_bytes));
                let mut base_times = Vec::new();
                let mut head_times = Vec::new();
                for sample_index in 0..12 {
                    for base in [sample_index % 2 == 0, sample_index % 2 != 0] {
                        let (_, elapsed) = sample(base);
                        if base {
                            base_times.push(elapsed);
                        } else {
                            head_times.push(elapsed);
                        }
                    }
                }
                base_times.sort_unstable();
                head_times.sort_unstable();
                println!("ANSI conversion ({case}): {lines} rows, {base_bytes}/{head_bytes} base/head bytes, {:?}/{:?} median base/head",
                    base_times[6], head_times[6]);
            }
        }
        for (case, lines, base_bytes, head_bytes) in samples {
            assert!(
                head_bytes * 2 <= base_bytes * 3,
                "{case}, {lines} rows: converted {base_bytes} bytes for single rows and {head_bytes} with wraps"
            );
        }
    }

    #[test]
    fn named_files_bounded_ansi_wrap_keeps_full_row_offsets() {
        let prefix = format!("界{}{}", "\u{301}".repeat(2050), " ".repeat(51));
        let rows = format!(
            "\x1b[32m{prefix}docs/re\x1b[0m\n\x1b[32m│  port.md {}\x1b[0m",
            "x".repeat(4096)
        );
        let marks = find_marks(&rows, ReadFormat::Ansi, Some(60), |path| {
            Ok((path == "docs/report.md").then(|| listed(path, path)))
        });
        assert_eq!(marks.len(), 1, "{marks:?}");
        let start = prefix.encode_utf16().count();
        assert_eq!(
            marks[0].parts,
            [
                NamedFilePart {
                    line: 0,
                    start,
                    end: start + 7,
                    text: "docs/re".into(),
                },
                NamedFilePart {
                    line: 1,
                    start: 3,
                    end: 10,
                    text: "port.md".into(),
                },
            ]
        );
    }

    #[test]
    fn named_files_wrap_needs_three_other_rows_at_a_reflowed_edge() {
        for (width, other_rows, expected) in [(118, 3, 1), (118, 2, 0), (19, 3, 0)] {
            let widths = [width - 1, width, width + 2];
            let mut rows = widths[..other_rows]
                .iter()
                .map(|&width| at_pane_edge("finished", width))
                .collect::<Vec<_>>();
            rows.push(at_pane_edge("docs/rep", width));
            rows.push("  ort.md".into());
            let marks = list_fixture(&rows.join("\n"), 80, &["docs/report.md"]);
            assert_eq!(
                marks.len(),
                expected,
                "width {width}, {other_rows} other rows"
            );
            if let Some(mark) = marks.first() {
                assert_eq!(
                    mark.parts
                        .iter()
                        .map(|part| part.text.as_str())
                        .collect::<Vec<_>>(),
                    ["docs/rep", "ort.md"]
                );
            }
        }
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
                cols: 22,
                rows: "⎿  Saved docs/reports/\n   quarterly.md",
                path: "docs/reports/quarterly.md",
                parts: [(0, 9, "docs/reports/"), (1, 3, "quarterly.md")],
            },
            Case {
                shape: "gutter on the continuation row only",
                cols: 20,
                rows: "Saved docs/long-repo\n│  rt.md",
                path: "docs/long-report.md",
                parts: [(0, 6, "docs/long-repo"), (1, 3, "rt.md")],
            },
            Case {
                shape: "boxed response beside a closing rail",
                cols: 80,
                rows: "│ Review the generated reports │\n│ Wrote docs/reports/overvi │\n│ ew.md                        │",
                path: "docs/reports/overview.md",
                parts: [(1, 8, "docs/reports/overvi"), (2, 2, "ew.md")],
            },
            Case {
                shape: "boxed tool output preserves a filename hyphen",
                cols: 14,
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
                cols: 22,
                rows: "Wrote `docs/meeting no\n  tes.md`",
                path: "docs/meeting notes.md",
                parts: [(0, 7, "docs/meeting no"), (1, 2, "tes.md")],
            },
            Case {
                shape: "parentheses and a continuation gutter",
                cols: 17,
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
    fn named_files_marks_unquoted_paths_with_spaces() {
        let store = "~/Library/Application Support/dejavu/store/";
        let note = "/Users/jake/Library/Application Support/dejavu/store/global/a.md";
        let files = [store, note, "~/a/b", "c/d.md", "/a/My Files/x.md", "/a/My"];
        let parts = |rows: &str, cols| {
            list_fixture(rows, cols, &files)
                .iter()
                .map(|mark| {
                    mark.parts
                        .iter()
                        .map(|part| part.text.clone())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        for (rows, expected) in [
            (
                format!("clickable as file link. {store}"),
                vec![vec![store]],
            ),
            (format!("The store {store} is open"), vec![vec![store]]),
            (format!("⏺ Read({note})"), vec![vec![note]]),
            (format!("  ⎿  {note}\n     {note}"), vec![vec![note]; 2]),
            // A longer spelling that is not on disk gives way to its words.
            (
                "~/a/b and c/d.md".into(),
                vec![vec!["~/a/b"], vec!["c/d.md"]],
            ),
            // Both are on disk, and the longer one is what the row says.
            ("/a/My Files/x.md".into(), vec![vec!["/a/My Files/x.md"]]),
        ] {
            assert_eq!(parts(&rows, 200), expected, "{rows}");
        }
        // The same path, broken after each of its characters. A root alone at
        // the edge does not show that a path begins there.
        for cut in 2..note.len() {
            let (left, right) = note.split_at(cut);
            let first = at_pane_edge(left.trim_end(), 80);
            let right = right.trim_start();
            // "a.m" is a whole name too, so a word after it may be prose.
            let tails = ["", " and then it ended."];
            for tail in &tails[..if left.ends_with(".m") { 1 } else { 2 }] {
                assert_eq!(
                    parts(&format!("{first}\n  {right}{tail}"), 80),
                    [[left.trim_end(), right]],
                    "{cut}{tail}"
                );
            }
        }
        // A word wrap leaves the first row short of the edge.
        let (left, right) = note.split_once(' ').unwrap();
        for (cols, joined) in [(70, true), (200, false)] {
            for quote in ["", "\"", "`"] {
                let rows = format!("Saved {quote}{left}\n  {right}{quote} today");
                let marks = parts(&rows, cols);
                assert_eq!(marks == [[left, right]], joined, "{cols} {rows}: {marks:?}");
            }
        }
        // Only the mark knows that the break took a space with it.
        for (rows, space) in [
            (format!("Saved {left}\n  {right}"), true),
            (
                format!(
                    "{}\n  rt/dejavu/store/",
                    at_pane_edge("~/Library/Application Suppo", 70)
                ),
                false,
            ),
        ] {
            let marks = list_fixture(&rows, 70, &files);
            assert_eq!(marks.len(), 1, "{rows}");
            assert_eq!(marks[0].space_at_break, space, "{rows}");
        }
    }

    #[test]
    fn named_files_spaced_paths_leave_lookups_for_older_rows() {
        let count = |text: &str| {
            let mut asked = HashSet::new();
            find_marks(text, ReadFormat::Text, Some(200), |path| {
                asked.insert(path.to_owned());
                Ok(None)
            });
            asked.len()
        };
        let words = "/a/b c/d ".to_owned() + &"e/f ".repeat(200);
        assert!(count(&words) <= 8, "{}", count(&words));
        assert_eq!(count("ran ~/a/b and then it stopped for a while"), 1);
    }

    #[test]
    fn named_files_prefers_the_longest_confirmed_wrap() {
        let rows = "Wrote docs/report.md\n  .bak and notes.md\n\ndocs/report.md.bak";
        let marks = list_fixture(
            rows,
            20,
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
            22,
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
            "Written docs/report.md.\n  notes.txt",
            23,
            &["docs/report.md", "notes.txt", "docs/report.md.notes.txt"],
        );
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].parts[0].text, "docs/report.md.");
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
        let mut disk_reads = Vec::new();
        for _ in 0..2 {
            let mut answers = ReadAnswers::new(&cache, folders.clone());
            let marks = find_marks(rows, ReadFormat::Text, Some(19), |path| {
                answers.answer(path, Instant::now, |_| {
                    disk_reads.push(path.to_owned());
                    (path == "docs/report.md").then(|| ListedFile {
                        canonical: path.into(),
                        spelling: path.into(),
                    })
                })
            });
            assert_eq!(marks.len(), 2);
            assert!(marks.iter().all(|mark| mark.parts.len() == 2));
        }
        assert_eq!(disk_reads, ["docs/report.m", "docs/report.md"]);
    }

    #[test]
    fn named_files_accepts_a_suffix_as_the_entire_continuation() {
        for (suffix, col, end_line) in [
            (":42", None, None),
            (":42:7", Some(7), None),
            (":42-60", None, Some(60)),
        ] {
            let rows = format!("See (docs/report.md\n  {suffix}).");
            let marks = list_fixture(&rows, 19, &["docs/report.md"]);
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
            .map(|mark| mark.parts[0].text.clone())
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
        answers.budget.lookups_left = 2;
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
        assert_eq!(marks[0].parts[0].text, "report.md");
        assert_eq!(marks[0].parts[0].line, 2);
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
        assert_eq!(table.ids.lock().unwrap().by_id.len(), MAX_PANE_FILES);
    }

    #[test]
    fn named_files_reprint_protects_an_old_id_from_eviction() {
        let table = PaneFiles::default();
        let initial = table.publish(
            (0..MAX_PANE_FILES)
                .map(|line| {
                    let path = format!("report-{line}.md");
                    mark(line, listed(&path, &path))
                })
                .collect(),
        );
        let (reprint, _) = table.publish_marks(
            vec![mark(0, listed("report-0.md", "report-0.md"))],
            Vec::new(),
            &[true],
        );
        assert_eq!(reprint[0].id, initial[0].id);
        let newest = table.publish(vec![mark(0, listed("new.md", "new.md"))]);
        assert!(table.lookup(&newest[0].id).is_some());
        assert!(
            table.lookup(&initial[0].id).is_some(),
            "the reprint was evicted"
        );
        assert!(
            table.lookup(&initial[1].id).is_none(),
            "the oldest printing was kept"
        );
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

        let remember = |table: &mut IdTable, index| {
            table
                .remember(
                    file(index),
                    format!("alias-{index}.md").into(),
                    false,
                    NamedAt::opened(),
                )
                .unwrap()
        };
        let id = remember(&mut table.ids.lock().unwrap(), 0);
        assert_eq!(table.lookup(&id).as_ref(), Some(file(0).as_ref()));
        assert!(other.lookup(&id).is_none());
        assert_ne!(remember(&mut other.ids.lock().unwrap(), 0), id);
        {
            let mut entries = table.ids.lock().unwrap();
            for index in 1..MAX_PANE_FILES {
                remember(&mut entries, index);
            }
            assert_eq!(remember(&mut entries, 0), id);
            let newest = remember(&mut entries, MAX_PANE_FILES);
            entries.evict_oldest_except(std::iter::once(newest.as_str()));
        }
        assert!(table.lookup(&id).is_none());
        assert_ne!(remember(&mut table.ids.lock().unwrap(), 0), id);
    }
}
