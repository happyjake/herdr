//! Checkout tracker lookups have their own capacity and outlive their callers.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::platform::named_file::Facts;

use super::super::{policy_cache::PolicySnapshot, Listing};
use super::{
    git_lane,
    repository::{DiscoveryError, Repository},
    search::index,
};

const KEPT_FOR: Duration = Duration::from_secs(600);
const KEPT_FOLDERS: usize = 64;
const WORKERS: usize = 4;
const WAIT: Duration = Duration::from_millis(120);
// A polled read can reuse the last tracker while a worker checks the config.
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
    generation: u64,
    config: Option<(PathBuf, Option<Facts>)>,
    value: Option<String>,
    resolved: Instant,
    checked: Instant,
}

impl Kept {
    fn recheck(mut self) -> Option<Self> {
        let (path, stamp) = self.config.as_ref()?;
        if &index::facts(path).ok()? != stamp {
            return None;
        }
        self.checked = Instant::now();
        Some(self)
    }
}

struct Flight {
    generation: u64,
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
        let previous = state.kept.get(folder).filter(|kept| {
            kept.generation == policy.generation && kept.resolved.elapsed() < KEPT_FOR
        });
        let mut lookup = Lookup {
            generation: policy.generation,
            ..Lookup::default()
        };
        if let Some(kept) = previous {
            let checked = kept.config.is_none()
                || (!check_now && kept.checked.elapsed() < POLL_CHECK_INTERVAL);
            if checked || !check_now {
                lookup.cached.clone_from(&kept.value);
            }
            if checked {
                return lookup;
            }
        }
        if let Some(flight) = state.running.get(folder) {
            if flight.generation == policy.generation {
                lookup.flight = Some(flight.clone());
            }
            return lookup;
        }
        if state.running.len() >= WORKERS {
            return lookup;
        }
        let previous = previous.cloned();
        let flight = Arc::new(Flight {
            generation: policy.generation,
            value: Mutex::default(),
            ready: Condvar::new(),
        });
        let cache = self.clone();
        let job = flight.clone();
        let folder = folder.to_path_buf();
        let request_folder = folder.clone();
        if crate::thread_spawn::spawn_named("herdr-issue-tracker", move || {
            let kept = match previous.and_then(Kept::recheck) {
                Some(kept) => Some(kept),
                None => {
                    cache
                        .0
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .kept
                        .remove(&request_folder);
                    resolve(&request_folder, &policy)
                }
            };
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

fn resolve(folder: &Path, policy: &PolicySnapshot) -> Option<Kept> {
    let folder = folder.canonicalize().ok()?;
    let (config, value) = match Repository::discover(&folder, &policy.policy) {
        Ok(repo) => {
            let path = repo.common_dir.join("config");
            let stamp = index::facts(&path).ok()?;
            let value = git_lane::issue_tracker(&repo, &policy.policy).ok()?;
            if index::facts(&path).ok().as_ref() != Some(&stamp) {
                return None;
            }
            (Some((path, stamp)), value)
        }
        Err(DiscoveryError::Missing | DiscoveryError::Refused) => (None, None),
        Err(DiscoveryError::Invalid) => return None,
    };
    let now = Instant::now();
    Some(Kept {
        generation: policy.generation,
        config,
        value,
        resolved: now,
        checked: now,
    })
}
