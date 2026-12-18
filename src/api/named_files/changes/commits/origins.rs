//! Cache the checkout's GitHub issue tracker by its shared Git directory.
use std::sync::Weak;
use std::time::Duration;

use super::super::git_lane::Flight;
use super::*;

pub(super) const KEPT_FOR: Duration = Duration::from_secs(600);
const KEPT_ORIGINS: usize = 64;

#[derive(Clone)]
pub(in crate::api::named_files::changes) struct IssueRepository(pub(super) String);

impl IssueRepository {
    pub(super) fn base(&self) -> String {
        format!("https://github.com/{}/issues/", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct OriginQuery {
    pub(in crate::api::named_files::changes) until: Instant,
    config: Option<Option<Facts>>,
}

struct Origin {
    config: Option<Facts>,
    finished: Instant,
    name: Option<IssueRepository>,
}

impl Origin {
    fn new(config: Option<Facts>, name: Option<IssueRepository>) -> Self {
        Self {
            config,
            finished: Instant::now(),
            name,
        }
    }

    fn current(&self, config: Option<Option<Facts>>) -> Option<Option<IssueRepository>> {
        (Some(self.config) == config && self.fresh()).then(|| self.name.clone())
    }

    fn fresh(&self) -> bool {
        self.finished.elapsed() < KEPT_FOR
    }
}

struct Reading {
    query: OriginQuery,
    flight: Weak<Flight>,
}

#[derive(Default)]
struct Slot {
    origin: Option<Origin>,
    reading: Option<Reading>,
}

#[derive(Default)]
pub(in crate::api::named_files::changes) struct Origins(Mutex<HashMap<PathBuf, Slot>>);

pub(super) enum OriginRead {
    Held(Option<IssueRepository>),
    Reading(Arc<Flight>),
    Busy,
}

impl Origins {
    pub(super) fn read(
        &self,
        shared: &SharedNamedFiles,
        listing: &Arc<Listing>,
        table: &Arc<super::super::PaneFiles>,
        repo: &Repository,
        until: Instant,
    ) -> OriginRead {
        if Instant::now() >= until {
            return OriginRead::Busy;
        }
        let config = config_facts(repo);
        let work = |query| Work {
            checkout_id: checkout_id(&repo.root),
            repo: repo.clone(),
            query: Query::IssueOrigin(query),
            listing: listing.clone(),
            owner: Arc::downgrade(table),
            access: shared.access.clone(),
        };
        let mut origins = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        origins.retain(|_, slot| {
            slot.origin.as_ref().is_some_and(Origin::fresh)
                || slot
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reading.flight.strong_count() > 0)
        });
        let kept = origins.entry(repo.common_dir.clone()).or_default();
        if let Some(origin) = kept
            .origin
            .as_ref()
            .and_then(|origin| origin.current(config))
        {
            return OriginRead::Held(origin);
        }
        if let Some(flight) = kept
            .reading
            .as_ref()
            .filter(|reading| {
                reading.query.config == config && reading.query.until > Instant::now()
            })
            .and_then(|reading| reading.flight.upgrade())
            .filter(|flight| flight.wait(Duration::ZERO).is_none())
        {
            flight.renew(&work(OriginQuery { until, config }));
            return OriginRead::Reading(flight);
        }
        let query = OriginQuery { until, config };
        let Some(flight) = shared.changes.queue_foreground(work(query.clone())) else {
            return OriginRead::Busy;
        };
        kept.reading = Some(Reading {
            query,
            flight: Arc::downgrade(&flight),
        });
        OriginRead::Reading(flight)
    }

    pub(in crate::api::named_files::changes) fn keep(
        &self,
        repo: &Repository,
        query: &OriginQuery,
        name: Option<IssueRepository>,
    ) {
        let Some(config) = query
            .config
            .filter(|_| config_facts(repo) == query.config && Instant::now() < query.until)
        else {
            return;
        };
        let mut origins = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = origins.entry(repo.common_dir.clone()).or_default();
        if slot.origin.replace(Origin::new(config, name)).is_some() {
            return;
        }
        let held = origins
            .iter()
            .filter_map(|(common, slot)| Some((common, slot.origin.as_ref()?.finished)));
        if held.clone().count() > KEPT_ORIGINS {
            if let Some(common) = held
                .min_by_key(|(common, finished)| (*finished, *common))
                .map(|(common, _)| common.clone())
            {
                origins
                    .get_mut(&common)
                    .expect("held origin has a slot")
                    .origin = None;
            }
        }
    }

    pub(in crate::api::named_files) fn issue_base(
        &self,
        shared: &SharedNamedFiles,
        listing: &Arc<Listing>,
        table: &Arc<super::super::PaneFiles>,
        repo: &Repository,
        deadline: Instant,
    ) -> Option<String> {
        if table.is_retired() {
            return None;
        }
        let tracker = match self.read(shared, listing, table, repo, deadline) {
            OriginRead::Held(tracker) => tracker,
            OriginRead::Reading(flight) => {
                let ready = flight.wait(remaining(deadline))?;
                match ready.answer.as_ref() {
                    Answer::IssueOrigin(tracker) => tracker.clone(),
                    _ => None,
                }
            }
            OriginRead::Busy => None,
        }?;
        (!table.is_retired() && Arc::ptr_eq(listing, &shared.current())).then(|| tracker.base())
    }
}
