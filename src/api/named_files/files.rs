use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock, PoisonError, Weak},
    time::{Duration, Instant},
};

use crate::api::{
    schema::{
        Method, PaneFilesEntry, PaneTarget, Request, ResponseResult, SuccessResponse, WrittenState,
    },
    server::{dispatch_to_app_with_timeout, error_response_json},
    ApiRequestSender,
};

use super::{
    policy::{JudgedFile, Policy},
    written::View,
    IdEntry, PaneFiles, SharedNamedFiles, WrittenFamily,
};

const MAX_FILES: usize = 512;
const JUDGMENT_BUDGET: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub(crate) struct PaneFilesCapture(Arc<OnceLock<CapturedFiles>>);

#[derive(Debug)]
struct CapturedFiles {
    reach: super::PaneReach,
    table: Weak<PaneFiles>,
    written: WrittenFamily,
}

impl PartialEq for PaneFilesCapture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PaneFilesCapture {}

impl PaneFilesCapture {
    pub(crate) fn record(
        &self,
        reach: super::PaneReach,
        table: &Arc<PaneFiles>,
        written: WrittenFamily,
    ) {
        let _ = self.0.set(CapturedFiles {
            reach,
            table: Arc::downgrade(table),
            written,
        });
    }
}

pub(in crate::api) fn handle_files(
    id: String,
    params: PaneTarget,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let disabled = || {
        error_response_json(
            id.clone(),
            "named_files_off",
            "named files are disabled".into(),
        )
    };
    if !shared.enabled() {
        return disabled();
    }
    let capture = PaneFilesCapture::default();
    let response = dispatch_to_app_with_timeout(
        Request {
            id: id.clone(),
            method: Method::InternalPaneFiles {
                pane_id: params.pane_id,
                capture: capture.clone(),
            },
        },
        api_tx,
        Some(Duration::from_secs(2)),
    );
    let Ok(mut reply) = serde_json::from_str::<SuccessResponse>(&response) else {
        return response;
    };
    let listing = shared.current();
    if !listing.config.enabled {
        return disabled();
    }
    let captured = capture.0.get();
    let listing = captured
        .and_then(|capture| {
            Some(
                capture
                    .reach
                    .listing(&listing, capture.table.upgrade()?.as_ref()),
            )
        })
        .unwrap_or(listing);
    let written = captured.map_or_else(View::default, |captured| {
        if let Some(owner) = captured.table.upgrade() {
            captured.written.watch_outside(&owner, &listing);
        }
        captured.written.kick(&listing);
        captured.written.view(&listing)
    });
    let (entries, table_len) = captured
        .and_then(|captured| captured.table.upgrade())
        .map_or_else(|| (Vec::new(), 0), |table| table.newest_files());
    let snapshot = listing.policy.get();
    reply.result = describe_files(
        entries,
        table_len,
        snapshot.as_ref().map(|snapshot| &snapshot.policy),
        &written,
        Instant::now,
    );
    serde_json::to_string(&reply).unwrap_or(response)
}

fn describe_files(
    entries: Vec<(String, IdEntry)>,
    table_len: usize,
    policy: Option<&Policy>,
    written: &View,
    mut now: impl FnMut() -> Instant,
) -> ResponseResult {
    let mut files = Vec::with_capacity(entries.len());
    if let Some(policy) = policy {
        let deadline = now() + JUDGMENT_BUDGET;
        for (id, entry) in entries {
            if now() >= deadline {
                break;
            }
            files.extend(describe(id, entry, policy, written));
        }
    }
    let more = table_len > files.len();
    let written = written.status();
    ResponseResult::PaneFiles {
        files,
        more,
        written,
        retry_ms: (written == Some(WrittenState::Reading)).then_some(500),
    }
}

impl PaneFiles {
    /// Use the same window as pane.files without probing the disk on every poll.
    pub(super) fn has_named_row(
        &self,
        written: &View,
        policy: &Policy,
        changed: Option<&HashMap<u64, Option<PathBuf>>>,
    ) -> Option<bool> {
        let table = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        if table.by_id.is_empty() {
            return Some(false);
        }
        if written.status() == Some(WrittenState::Reading) {
            return None;
        }
        let mut unknown = false;
        let found = table
            .oldest_first
            .iter()
            .rev()
            .take(MAX_FILES)
            .filter_map(|id| table.by_id.get(id))
            .any(|entry| {
                let path = match changed.and_then(|rows| rows.get(&entry.seq)) {
                    Some(None) => return false,
                    Some(Some(path)) => path,
                    None => &entry.file.canonical,
                };
                // A file from a previous checkout can now lie below a
                // flat root. Wait for the background walk to check it.
                if changed.is_none() && policy.flat_only(path) {
                    unknown = true;
                    return false;
                }
                !written.record(path)
                    && policy.allows_canonical(path)
                    && policy.allows_spelling(&entry.file.spelling)
                    && (entry.file.spelling == entry.original.spelling
                        || policy.allows_spelling(&entry.original.spelling))
            });
        (found || !unknown).then_some(found)
    }

    fn newest_files(&self) -> (Vec<(String, IdEntry)>, usize) {
        let table = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        // Copy only the requested window, then release the table before disk work.
        let entries = table
            .oldest_first
            .iter()
            .rev()
            .take(MAX_FILES)
            .filter_map(|id| table.by_id.get(id).map(|entry| (id.clone(), entry.clone())))
            .collect();
        (entries, table.by_id.len())
    }
}

impl IdEntry {
    /// The file as this list judges it at the request: `None` when the
    /// hand-over rule refuses it, else what it found (`None` when gone).
    pub(super) fn judged(&self, policy: &Policy) -> Option<Option<JudgedFile>> {
        let metadata = policy.judge_listing(&self.file.spelling).ok()?;
        if metadata.is_none() && !policy.allows_canonical(&self.original.canonical) {
            return None;
        }
        // Secret globs match the literal spelling, including dots and separators.
        if self.original.spelling.as_os_str() != self.file.spelling.as_os_str() {
            policy.judge_listing(&self.original.spelling).ok()?;
        }
        Some(metadata)
    }
}

fn describe(id: String, entry: IdEntry, policy: &Policy, written: &View) -> Option<PaneFilesEntry> {
    let metadata = entry.judged(policy)?;
    let canonical = metadata
        .as_ref()
        .map_or(&entry.original.canonical, |metadata| &metadata.canonical);
    Some(PaneFilesEntry {
        id,
        name: canonical.file_name()?.to_string_lossy().into_owned(),
        path: policy.display_path(canonical),
        printed: entry.printed.to_string(),
        size: metadata.as_ref().map(|metadata| metadata.facts.size),
        modified_ms: metadata.as_ref().map(|metadata| metadata.facts.modified_ms),
        seq: entry.seq,
        gone: metadata.is_none(),
        written: written.contains(canonical),
        record: written.record(canonical),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::named_files::ListedFile, config::NamedFilesConfig};

    #[test]
    fn pane_files_budget_keeps_only_the_newest_completed_entries() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let policy = Policy::for_server(&NamedFilesConfig {
            extra_roots: vec![root.to_string_lossy().into_owned()],
            ..Default::default()
        });
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).unwrap();
        let missing = root.join(format!("pane-files-{:016x}", u64::from_ne_bytes(nonce)));
        let entries: Vec<_> = (1..=3)
            .rev()
            .map(|seq| {
                let printed = format!("file-{seq}.txt");
                let spelling = missing.join(&printed);
                let file = Arc::new(ListedFile {
                    canonical: spelling.clone(),
                    spelling,
                });
                (
                    format!("f_{seq}"),
                    IdEntry {
                        original: file.clone(),
                        file,
                        printed: printed.into(),
                        seq,
                        named_at: super::super::NamedAt::opened(),
                    },
                )
            })
            .collect();
        let start = Instant::now();
        let full = describe_files(entries.clone(), 3, Some(&policy), &View::default(), || {
            start
        });
        let ResponseResult::PaneFiles {
            files, more: false, ..
        } = full
        else {
            panic!("expected a complete list: {full:?}");
        };
        assert_eq!(files.len(), 3);

        let mut elapsed = [0, 0, 1999, 2000].into_iter();
        let partial = describe_files(entries, 3, Some(&policy), &View::default(), || {
            start + Duration::from_millis(elapsed.next().unwrap())
        });
        let ResponseResult::PaneFiles { files, more, .. } = partial else {
            panic!("expected a file list: {partial:?}");
        };
        assert_eq!(
            files.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [3, 2]
        );
        assert!(more);
    }
}
