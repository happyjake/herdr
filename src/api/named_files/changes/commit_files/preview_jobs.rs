//! Keep the rendered reply when the connection's hold expires during decoding.
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::Instant;

use crate::api::schema::{PaneFileOpenParams, PaneFilePlace};

use super::{BlobQuery, BytesCache, Cache, Held, Reservation};
use crate::api::named_files::{changes::remaining, Listing};

const DECODERS: usize = 4;

#[derive(Clone)]
pub(in crate::api::named_files::changes::commit_files) struct PreviewKey {
    blob: BlobQuery,
    file: std::path::PathBuf,
    listing: Weak<Listing>,
    place: Option<PaneFilePlace>,
    level: Option<u32>,
    width: Option<u32>,
    id_bytes: usize,
    issue_base: Option<String>,
}

impl PreviewKey {
    pub(in crate::api::named_files::changes::commit_files) fn new(
        blob: BlobQuery,
        file: std::path::PathBuf,
        listing: &Arc<Listing>,
        params: &PaneFileOpenParams,
        id: &str,
        issue_base: Option<String>,
    ) -> Self {
        // Most clients can share one preview regardless of their request ids.
        // Leave room for the escaped id when the response reaches its cap.
        let id_bytes = serde_json::to_string(id).map_or(id.len(), |id| id.len().saturating_sub(2));
        Self {
            blob,
            file,
            listing: Arc::downgrade(listing),
            place: params.place,
            level: params.preview,
            width: params.width_px,
            id_bytes: id_bytes.max(256),
            issue_base,
        }
    }

    fn same(&self, other: &Self) -> bool {
        self.blob == other.blob
            && self.file == other.file
            && self.listing.ptr_eq(&other.listing)
            && self.place == other.place
            && self.level == other.level
            && self.width == other.width
            && self.id_bytes == other.id_bytes
            && self.issue_base == other.issue_base
    }
}

pub(super) struct Preview {
    suffix: String,
    _reservation: Reservation,
}

type Rendered = Result<Arc<Preview>, &'static str>;

#[derive(Default)]
pub(super) struct Flight {
    result: Mutex<Option<Rendered>>,
    ready: Condvar,
}

pub(in crate::api::named_files::changes::commit_files) struct PreviewRead {
    held: Option<Arc<Preview>>,
    flight: Option<Arc<Flight>>,
}

impl PreviewRead {
    pub(in crate::api::named_files::changes::commit_files) fn reply(
        self,
        id: &str,
        deadline: Instant,
    ) -> Result<String, &'static str> {
        let preview = match self.held {
            Some(preview) => preview,
            None => {
                let flight = self.flight.ok_or("file_busy")?;
                let result = flight.result.lock().unwrap_or_else(PoisonError::into_inner);
                let rendered = flight
                    .ready
                    .wait_timeout_while(result, remaining(deadline), |result| result.is_none())
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
                    .clone()
                    .ok_or("file_busy")??;
                rendered
            }
        };
        let id = serde_json::to_string(id).map_err(|_| "invalid_params")?;
        Ok(format!("{{\"id\":{id}{}", preview.suffix))
    }
}

impl Cache {
    fn preview(&mut self, key: &PreviewKey) -> Option<PreviewRead> {
        if let Some(index) = self
            .files
            .iter()
            .position(|entry| matches!(entry, Held::Preview(held, _) if held.same(key)))
        {
            let entry = self.files.remove(index)?;
            let Held::Preview(_, preview) = &entry else {
                return None;
            };
            let held = Some(preview.clone());
            self.files.push_back(entry);
            return Some(PreviewRead { held, flight: None });
        }
        let (_, flight) = self
            .previews
            .iter()
            .find(|(running, _)| running.same(key))?;
        Some(PreviewRead {
            held: None,
            flight: Some(flight.clone()),
        })
    }
}

impl BytesCache {
    pub(in crate::api::named_files::changes::commit_files) fn preview(
        &self,
        key: &PreviewKey,
    ) -> Option<PreviewRead> {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .preview(key)
    }

    pub(in crate::api::named_files::changes::commit_files) fn render(
        self: &Arc<Self>,
        key: PreviewKey,
        render: impl FnOnce(String) -> Result<String, &'static str> + Send + 'static,
    ) -> Option<PreviewRead> {
        let mut cache = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(read) = cache.preview(&key) {
            return Some(read);
        }
        if cache.previews.len() >= DECODERS {
            return None;
        }
        let flight = Arc::new(Flight::default());
        let worker = flight.clone();
        let bytes = self.clone();
        let worker_key = key.clone();
        crate::thread_spawn::spawn_named("herdr-commit-preview", move || {
            let reply = render("x".repeat(worker_key.id_bytes));
            let result = reply.and_then(|reply| {
                let prefix = "{\"id\":\"".len() + worker_key.id_bytes + 1;
                let suffix = reply
                    .get(prefix..)
                    .filter(|suffix| suffix.starts_with(",\"result\":"))
                    .ok_or("file_refused")?
                    .to_owned();
                let reservation = bytes.reserve(suffix.capacity()).ok_or("file_busy")?;
                Ok(Arc::new(Preview {
                    suffix,
                    _reservation: reservation,
                }))
            });
            let mut cache = bytes.kept.lock().unwrap_or_else(PoisonError::into_inner);
            if let Ok(preview) = &result {
                if cache.files.len() >= 2048 {
                    cache.files.pop_front();
                }
                cache
                    .files
                    .push_back(Held::Preview(worker_key, preview.clone()));
            }
            *worker.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            cache
                .previews
                .retain(|(_, running)| !Arc::ptr_eq(running, &worker));
            worker.ready.notify_all();
        })
        .ok()?;
        cache.previews.push((key, flight.clone()));
        Some(PreviewRead {
            held: None,
            flight: Some(flight),
        })
    }
}
