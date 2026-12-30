use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::super::super::NamedAt;
use super::{checkouts, collect_named, folders, Listing, PaneFiles, Repository, RETRY_MS};

const WITNESSES: usize = 8;

pub(super) type Candidates = BTreeMap<PathBuf, Arc<Checkout>>;

#[derive(Default)]
pub(super) struct Found {
    pub(super) candidates: Candidates,
    // Only entries that were refused or resolved elsewhere in the existing
    // background walk differ from their confirmed names.
    pub(super) changed_rows: HashMap<u64, Option<PathBuf>>,
    pub(super) repositories: Vec<checkouts::NamedReach>,
    pub(super) judged_at: Option<Instant>,
}

pub(super) struct Checkout {
    pub(super) repo: Repository,
    // Indexed by checkout-relative path so membership reads the changed
    // listing, without walking the pane's Named table.
    paths: HashMap<PathBuf, Name>,
    recent: Vec<PathBuf>,
    newest_at: Option<NamedAt>,
}

struct Name {
    canonical: PathBuf,
    seq: u64,
    named_at: Instant,
}

impl Checkout {
    pub(super) fn new(repo: Repository) -> Self {
        Self {
            repo,
            paths: HashMap::new(),
            recent: Vec::new(),
            newest_at: None,
        }
    }

    pub(super) fn add(&mut self, path: PathBuf, canonical: PathBuf, seq: u64, at: NamedAt) {
        self.newest_at = self.newest_at.max(Some(at));
        if !self.paths.contains_key(&path) && self.recent.len() < WITNESSES {
            self.recent.push(path.clone());
        }
        self.paths.entry(path).or_insert(Name {
            canonical,
            seq,
            named_at: at.time,
        });
    }

    pub(super) fn matches(&self, paths: &[PathBuf]) -> bool {
        paths.iter().any(|path| self.paths.contains_key(path))
    }

    pub(super) fn newest_at(&self, table: &PaneFiles) -> Option<NamedAt> {
        self.recent
            .iter()
            .filter_map(|path| {
                let name = self.paths.get(path)?;
                table
                    .named_entry(&name.canonical, name.seq)
                    .map(|entry| entry.named_at)
            })
            .max()
            .max(self.newest_at)
    }

    pub(super) fn still_named(
        &self,
        paths: &[PathBuf],
        table: &PaneFiles,
        policy: &super::super::policy::Policy,
        independently_reached: bool,
    ) -> bool {
        let mut witnesses = BTreeMap::new();
        for path in paths {
            if let Some(name) = self.paths.get(path) {
                witnesses.insert((name.named_at, name.seq), (path, name));
                if witnesses.len() > WITNESSES {
                    witnesses.pop_first();
                }
            }
        }
        witnesses.into_values().rev().any(|(path, name)| {
            let Some(entry) = table.named_entry(&name.canonical, name.seq) else {
                return false;
            };
            let canonical = match entry.judged(policy) {
                Some(Some(file)) => file.canonical,
                // A deleted Named file can still label work in a repository
                // the pane already reaches through its own or a family pane.
                Some(None) if independently_reached => entry.original.canonical.clone(),
                _ => return false,
            };
            canonical
                .strip_prefix(&self.repo.root)
                .is_ok_and(|relative| relative == path.as_path())
        })
    }
}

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
    listing: std::sync::Weak<Listing>,
    held: Option<Completed>,
    flight: Option<Arc<Flight>>,
}

#[derive(Clone)]
struct Completed {
    finished: Instant,
    found: Arc<Found>,
}

#[derive(Default)]
struct Flight {
    result: Mutex<Option<Completed>>,
}

impl Flight {
    fn take(&self) -> Option<Completed> {
        self.result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn finish(&self, found: Found) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(Completed {
            finished: Instant::now(),
            found: Arc::new(found),
        });
    }
}

pub(super) struct Discovered {
    pub(super) found: Option<Arc<Found>>,
    pub(super) pending: bool,
}

impl NamedDiscovery {
    pub(super) fn discover(
        &self,
        reach: checkouts::Reach,
        table: &Arc<PaneFiles>,
        listing: &Arc<Listing>,
    ) -> Discovered {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let current = Arc::downgrade(listing);
        if !state.listing.ptr_eq(&current) {
            *state = Discovery {
                listing: current,
                ..Discovery::default()
            };
        }
        if let Some(ready) = state.flight.as_ref().and_then(|flight| flight.take()) {
            state.held = Some(ready);
            state.flight = None;
        }
        let held = state.held.clone();
        if state.flight.is_none()
            && held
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
                        .map_or_else(Found::default, |table| {
                            let checks = super::super::repository::Checks::until(
                                Instant::now() + super::super::HOLD,
                            );
                            let mut found = collect_named(reach, &table, &listing);
                            if checks.incomplete() {
                                found.judged_at = None;
                            }
                            found
                        });
                    job.finish(candidates);
                }))
                .is_ok()
            {
                state.flight = Some(next);
            }
        }
        Discovered {
            pending: held.as_ref().map_or(state.flight.is_some(), |ready| {
                ready.found.judged_at.is_none()
            }),
            found: held.map(|ready| ready.found),
        }
    }
}
