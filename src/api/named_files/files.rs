use std::{
    sync::{Arc, OnceLock, PoisonError, Weak},
    time::Duration,
};

use crate::api::{
    schema::{Method, PaneFilesEntry, PaneTarget, Request, ResponseResult, SuccessResponse},
    server::{dispatch_to_app_with_timeout, error_response_json},
    ApiRequestSender,
};

use super::{policy::Refusal, policy_cache::PolicySnapshot, IdEntry, PaneFiles, SharedNamedFiles};

const MAX_FILES: usize = 512;

#[derive(Debug, Clone, Default)]
pub(crate) struct PaneFilesCapture(Arc<OnceLock<Weak<PaneFiles>>>);

impl PartialEq for PaneFilesCapture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PaneFilesCapture {}

impl PaneFilesCapture {
    pub(crate) fn record(&self, table: &Arc<PaneFiles>) {
        let _ = self.0.set(Arc::downgrade(table));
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
    let (entries, more) = capture
        .0
        .get()
        .and_then(Weak::upgrade)
        .map_or_else(|| (Vec::new(), false), |table| table.newest_files());
    let files = match listing.policy.get() {
        Some(policy) => entries
            .into_iter()
            .filter_map(|(id, entry)| describe(id, entry, &policy))
            .collect(),
        None => Vec::new(),
    };
    reply.result = ResponseResult::PaneFiles { files, more };
    serde_json::to_string(&reply).unwrap_or(response)
}

impl PaneFiles {
    fn newest_files(&self) -> (Vec<(String, IdEntry)>, bool) {
        let table = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Copy only the requested window, then release the table before disk work.
        let entries = table
            .oldest_first
            .iter()
            .rev()
            .take(MAX_FILES)
            .filter_map(|id| table.by_id.get(id).map(|entry| (id.clone(), entry.clone())))
            .collect();
        (entries, table.by_id.len() > MAX_FILES)
    }
}

fn describe(id: String, entry: IdEntry, snapshot: &PolicySnapshot) -> Option<PaneFilesEntry> {
    let metadata = match snapshot.file_metadata(&entry.file.spelling) {
        Ok(metadata) => Some(metadata),
        Err(Refusal::Gone) => None,
        Err(Refusal::Refused) => return None,
    };
    let canonical = metadata
        .as_ref()
        .map_or(&entry.file.canonical, |metadata| &metadata.canonical);
    Some(PaneFilesEntry {
        id,
        name: canonical.file_name()?.to_string_lossy().into_owned(),
        path: snapshot.policy.display_path(canonical),
        printed: entry.printed.to_string(),
        size: metadata.as_ref().map(|metadata| metadata.size),
        modified_ms: metadata.as_ref().map(|metadata| metadata.modified_ms),
        seq: entry.seq,
        gone: metadata.is_none(),
    })
}
