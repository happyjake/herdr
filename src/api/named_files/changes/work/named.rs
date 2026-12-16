use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::{
    checkouts, collect_named, folders, remaining, Candidate, Listing, PaneFiles, Repository,
    RETRY_MS,
};

pub(super) type Candidates = BTreeMap<PathBuf, Candidate>;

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
    input: Option<Input>,
    held: Option<Completed>,
    flight: Option<Arc<Flight>>,
}

#[derive(PartialEq, Eq)]
struct Input {
    repositories: Vec<Repository>,
    listing: WeakListing,
    version: u64,
}

#[derive(Clone)]
struct Completed {
    finished: Instant,
    candidates: Arc<Candidates>,
}

#[derive(Default)]
struct Flight {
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
        reach: checkouts::Reach,
        table: &Arc<PaneFiles>,
        listing: &Arc<Listing>,
        version: u64,
        deadline: Instant,
    ) -> Discovered {
        let input = Input {
            repositories: reach.repositories.clone(),
            listing: WeakListing(Arc::downgrade(listing)),
            version,
        };
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.input.as_ref() != Some(&input) {
            *state = Discovery {
                input: Some(input),
                ..Discovery::default()
            };
        }
        if let Some(ready) = state
            .flight
            .as_ref()
            .and_then(|flight| flight.wait(Duration::ZERO))
        {
            state.held = Some(ready);
            state.flight = None;
        }
        let held = state.held.as_ref().map(|ready| ready.candidates.clone());
        if state.flight.is_none()
            && state
                .held
                .as_ref()
                .is_none_or(|ready| ready.finished.elapsed() >= Duration::from_millis(RETRY_MS))
        {
            let next = Arc::new(Flight::default());
            let job = next.clone();
            let owner = Arc::downgrade(table);
            let listing = listing.clone();
            if folders()
                .try_send(Box::new(move || {
                    let candidates = owner
                        .upgrade()
                        .filter(|table| !table.is_retired())
                        .map_or_else(Candidates::new, |table| {
                            collect_named(reach, &table, &listing)
                        });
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
        let candidates = flight
            .as_ref()
            .and_then(|flight| flight.wait(remaining(limit)))
            .map(|ready| ready.candidates)
            .or(held);
        Discovered {
            pending: candidates.is_none() && flight.is_some(),
            candidates,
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
struct WeakListing(Weak<Listing>);
