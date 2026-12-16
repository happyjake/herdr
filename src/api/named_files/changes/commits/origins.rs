//! The only retained facts from an origin are the GitHub owner and name.
use std::sync::{OnceLock, Weak};
use std::time::Duration;

use super::super::checkouts;
use super::super::git_lane::Flight;
use super::super::named_commits::main_root;
use super::*;

pub(super) const KEPT_FOR: Duration = Duration::from_secs(600);
const KEPT_ORIGINS: usize = 64;
// Leave time to judge reach again and write the card in its ordinary hold.
const REJUDGE_MARGIN: Duration = Duration::from_millis(40);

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

    pub(super) fn has_others(&self, repo: &Repository) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(common, slot)| {
                common != &repo.common_dir
                    && slot
                        .origin
                        .as_ref()
                        .is_some_and(|origin| origin.fresh() && origin.name.is_some())
            })
    }

    fn held(&self, repo: &Repository) -> Option<IssueRepository> {
        let config = config_facts(repo);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&repo.common_dir)?
            .origin
            .as_ref()?
            .current(config)
            .flatten()
    }
}

pub(super) fn want_others(message: &str, own: Option<&IssueRepository>) -> bool {
    static REFERENCES: OnceLock<regex::Regex> = OnceLock::new();
    let references = REFERENCES
        .get_or_init(|| regex::Regex::new(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+#[0-9]{1,9}").unwrap());
    for reference in references.find_iter(message) {
        let prefix = message[..reference.start()].chars().next_back();
        let suffix = message[reference.end()..].chars().next();
        if prefix.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '/' | '#' | '&'))
            || suffix.is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        let names = reference.as_str().rsplit_once('#').unwrap().0;
        if names.split_once('/').is_some_and(|(owner, name)| {
            super::github_segment(owner) && super::github_segment(name)
        }) && own.is_none_or(|own| !own.0.eq_ignore_ascii_case(names))
        {
            return true;
        }
    }
    false
}

fn scope(context: &Context, table: &super::super::PaneFiles, listing: &Listing) -> Vec<Repository> {
    let Some(policy) = listing.policy.get() else {
        return Vec::new();
    };
    let policy = &policy.policy;
    let cwd = context.working_folder();
    let family = checkouts::resolve_family(context, policy);
    let written = context.written.view_for_policy(policy);
    checkouts::reach(cwd.as_deref(), &family, table, policy, &written)
        .repositories
        .into_iter()
        .filter(|repo| {
            checkouts::may_give(&repo.root, policy).ok().as_ref() == Some(repo)
                && main_root(repo, policy).is_some()
        })
        .collect()
}

pub(super) fn issue_repositories(
    pane: String,
    api_tx: &ApiRequestSender,
    table: &Arc<super::super::PaneFiles>,
    card_repo: &Repository,
    wants_reads: bool,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    deadline: Instant,
) -> Vec<IssueRepository> {
    let origins = &shared.changes.cards.origins;
    let Some(context) = lookup_pane(String::new(), pane.clone(), api_tx)
        .ok()
        .filter(|context| context.table.ptr_eq(&Arc::downgrade(table)))
    else {
        return Vec::new();
    };
    let mut reach = scope(&context, table, listing);
    let until = (deadline - REJUDGE_MARGIN).min(Instant::now() + Duration::from_millis(500));
    if wants_reads && Instant::now() < until {
        let flights: Vec<_> = reach
            .iter()
            .filter(|repo| repo.common_dir != card_repo.common_dir)
            .filter_map(
                |repo| match origins.read(shared, listing, table, repo, until) {
                    OriginRead::Reading(flight) => Some(flight),
                    _ => None,
                },
            )
            .collect();
        if !flights.is_empty() {
            while Instant::now() < until
                && flights
                    .iter()
                    .any(|flight| flight.wait(Duration::ZERO).is_none())
            {
                std::thread::sleep(remaining(until).min(Duration::from_millis(2)));
            }
            let Some(context) = lookup_pane(String::new(), pane, api_tx)
                .ok()
                .filter(|context| context.table.ptr_eq(&Arc::downgrade(table)))
            else {
                return Vec::new();
            };
            reach = scope(&context, table, listing);
        }
    }
    reach
        .iter()
        .filter(|repo| repo.common_dir != card_repo.common_dir)
        .filter_map(|repo| origins.held(repo))
        .collect()
}
