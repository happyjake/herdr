use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::{collect_named, folders, remaining, Listing, PaneFiles, RETRY_MS};

/// Checkout locations from the walk and the Named entries that led to them.
/// The caller must judge both again before using them in a reply.
pub(super) type Candidates = BTreeMap<PathBuf, Vec<u64>>;

#[derive(Default)]
pub(in crate::api::named_files) struct NamedDiscovery(Mutex<Discovery>);

impl fmt::Debug for NamedDiscovery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NamedDiscovery")
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Discovery {
    held: Option<Completed>,
    flight: Option<Arc<Flight>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Input {
    listing: WeakListing,
    version: u64,
}

#[derive(Clone)]
struct Completed {
    input: Input,
    finished: Instant,
    candidates: Arc<Candidates>,
}

struct Flight {
    input: Input,
    result: Mutex<Option<Completed>>,
    ready: Condvar,
}

impl Flight {
    fn wait(&self, duration: Duration) -> Option<Completed> {
        let result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        self.ready
            .wait_timeout_while(result, duration, |result| result.is_none())
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }

    fn finish(&self, candidates: Candidates) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(Completed {
            input: self.input.clone(),
            finished: Instant::now(),
            candidates: Arc::new(candidates),
        });
        self.ready.notify_all();
    }
}

pub(super) struct Discovered {
    pub(super) candidates: Option<Arc<Candidates>>,
    pub(super) pending: bool,
}

impl NamedDiscovery {
    pub(super) fn discover(
        &self,
        table: &Arc<PaneFiles>,
        listing: &Arc<Listing>,
        version: u64,
        deadline: Instant,
    ) -> Discovered {
        let input = Input {
            listing: WeakListing(Arc::downgrade(listing)),
            version,
        };
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ready) = state
            .flight
            .as_ref()
            .and_then(|flight| flight.wait(Duration::ZERO))
        {
            state.held = Some(ready);
            state.flight = None;
        }
        let held = state.held.clone();
        if state.flight.is_none()
            && held.as_ref().is_none_or(|ready| {
                ready.input != input || ready.finished.elapsed() >= Duration::from_millis(RETRY_MS)
            })
        {
            let next = Arc::new(Flight {
                input: input.clone(),
                result: Mutex::default(),
                ready: Condvar::new(),
            });
            let job = next.clone();
            let owner = Arc::downgrade(table);
            let listing = listing.clone();
            if folders()
                .try_send(Box::new(move || {
                    let candidates = owner
                        .upgrade()
                        .filter(|table| !table.is_retired())
                        .map_or_else(Candidates::new, |table| collect_named(&table, &listing));
                    job.finish(candidates);
                }))
                .is_ok()
            {
                state.flight = Some(next);
            }
        }
        let flight = state.flight.clone();
        drop(state);

        let limit = (Instant::now() + Duration::from_millis(90)).min(deadline);
        let ready = flight
            .as_ref()
            .and_then(|flight| flight.wait(remaining(limit)))
            .or(held);
        Discovered {
            pending: flight.is_some() && ready.as_ref().is_none_or(|ready| ready.input != input),
            candidates: ready.map(|ready| ready.candidates),
        }
    }
}

impl PartialEq for WeakListing {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for WeakListing {}

// Keep the policy snapshot identity without keeping old policy data alive.
#[derive(Clone)]
struct WeakListing(Weak<Listing>);
