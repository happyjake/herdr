//! Checkout tracker lookups have their own capacity and outlive their callers.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::platform::named_file::Facts;

use super::super::{policy::Policy, policy_cache::PolicySnapshot, Listing};
use super::{
    git_lane,
    repository::{DiscoveryError, Repository},
    search::index,
};

const KEPT_FOR: Duration = Duration::from_secs(600);
const KEPT_FOLDERS: usize = 64;
const WORKERS: usize = 4;
const WAIT: Duration = Duration::from_millis(120);
// Interval between background checks requested by polling reads.
const POLL_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Trackers(Mutex<State>);

#[derive(Default)]
struct State {
    kept: HashMap<PathBuf, Kept>,
    running: HashMap<PathBuf, Arc<Flight>>,
}

#[derive(Clone)]
struct Kept {
    policy: Arc<Policy>,
    checkout: Option<CheckoutStamp>,
    value: Option<String>,
    resolved: Instant,
    checked: Instant,
}

#[derive(Clone, PartialEq, Eq)]
struct CheckoutStamp {
    repo: Repository,
    config: Option<Facts>,
}

impl CheckoutStamp {
    fn discover(folder: &Path, policy: &PolicySnapshot) -> Option<Option<Self>> {
        let folder = folder.canonicalize().ok()?;
        match Repository::discover(&folder, &policy.policy) {
            Ok(repo) => {
                let config = index::facts(&repo.common_dir.join("config")).ok()?;
                Some(Some(Self { repo, config }))
            }
            Err(DiscoveryError::Missing | DiscoveryError::Refused) => Some(None),
            Err(DiscoveryError::Invalid | DiscoveryError::Changing) => None,
        }
    }
}

struct Flight {
    policy: Arc<Policy>,
    value: Mutex<Option<Option<String>>>,
    ready: Condvar,
}

#[derive(Default)]
pub(super) struct Lookup {
    generation: u64,
    cached: Option<String>,
    flight: Option<Arc<Flight>>,
}

impl Lookup {
    pub(super) fn cached(self) -> Option<String> {
        self.cached
    }

    pub(super) fn wait(self, listing: &Listing) -> Option<String> {
        let base = match self.flight {
            Some(flight) => {
                let value = flight.value.lock().unwrap_or_else(PoisonError::into_inner);
                flight
                    .ready
                    .wait_timeout_while(value, WAIT, |value| value.is_none())
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
                    .clone()
                    .flatten()
            }
            None => self.cached,
        }?;
        (listing.policy.get()?.generation == self.generation).then_some(base)
    }
}

impl Trackers {
    pub(super) fn lookup(
        self: &Arc<Self>,
        listing: &Listing,
        folder: &Path,
        check_now: bool,
    ) -> Lookup {
        let Some(policy) = listing.policy.get() else {
            return Lookup::default();
        };
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = state
            .kept
            .get(folder)
            .filter(|kept| *kept.policy == policy.policy);
        let previous = kept.filter(|kept| kept.resolved.elapsed() < KEPT_FOR);
        let mut lookup = Lookup {
            generation: policy.generation,
            ..Lookup::default()
        };
        if !check_now {
            lookup.cached = kept.and_then(|kept| kept.value.clone());
            if previous.is_some_and(|kept| kept.checked.elapsed() < POLL_CHECK_INTERVAL) {
                return lookup;
            }
        }
        if let Some(flight) = state.running.get(folder) {
            if *flight.policy == policy.policy {
                lookup.flight = Some(flight.clone());
            }
            return lookup;
        }
        if state.running.len() >= WORKERS {
            return lookup;
        }
        let previous = previous.cloned();
        let flight = Arc::new(Flight {
            policy: Arc::new(policy.policy.clone()),
            value: Mutex::default(),
            ready: Condvar::new(),
        });
        let cache = self.clone();
        let job = flight.clone();
        let folder = folder.to_path_buf();
        let request_folder = folder.clone();
        if crate::thread_spawn::spawn_named("herdr-issue-tracker", move || {
            let kept = cache.refresh(&request_folder, &policy, previous);
            let mut state = cache.0.lock().unwrap_or_else(PoisonError::into_inner);
            let value = kept.as_ref().and_then(|kept| kept.value.clone());
            if let Some(kept) = kept {
                state.keep(request_folder.clone(), kept);
            }
            *job.value.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
            state.running.remove(&request_folder);
            job.ready.notify_all();
        })
        .is_ok()
        {
            state.running.insert(folder, flight.clone());
            lookup.flight = Some(flight);
        }
        lookup
    }

    fn refresh(
        &self,
        folder: &Path,
        policy: &PolicySnapshot,
        previous: Option<Kept>,
    ) -> Option<Kept> {
        let discovered = CheckoutStamp::discover(folder, policy);
        if let Some(mut kept) = previous.filter(|kept| discovered.as_ref() == Some(&kept.checkout))
        {
            kept.checked = Instant::now();
            return Some(kept);
        }

        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .kept
            .remove(folder);
        let checkout = discovered?;
        let value = if let Some(stamp) = &checkout {
            let value = git_lane::issue_tracker(&stamp.repo, &policy.policy).ok()?;
            // The folder can move into another checkout while Git is running.
            if CheckoutStamp::discover(folder, policy).as_ref() != Some(&checkout) {
                return None;
            }
            value
        } else {
            None
        };
        let now = Instant::now();
        Some(Kept {
            policy: Arc::new(policy.policy.clone()),
            checkout,
            value,
            resolved: now,
            checked: now,
        })
    }
}

impl State {
    fn keep(&mut self, folder: PathBuf, kept: Kept) {
        self.kept.insert(folder, kept);
        if self.kept.len() > KEPT_FOLDERS {
            let oldest = self.kept.iter().min_by_key(|(_, item)| item.resolved);
            if let Some((folder, _)) = oldest {
                let folder = folder.clone();
                self.kept.remove(&folder);
            }
        }
    }
}
