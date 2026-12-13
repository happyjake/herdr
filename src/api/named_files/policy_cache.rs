use std::path::PathBuf;
use std::sync::{
    mpsc::{self, SyncSender},
    Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock, Weak,
};
use std::time::{Duration, Instant};

use crate::config::NamedFilesConfig;

use super::{
    policy::{FileMetadata, Policy, Refusal},
    DiskAnswers, Listing, ReadCache,
};

// Keep several refresh ticks short enough to exercise in unit tests.
pub(super) const REFRESH_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(30)
};
// A reload caller can wait for local paths to be ready. Ordinary reads never
// wait on a mount, and the app thread never performs this work.
const RELOAD_WAIT: Duration = Duration::from_millis(250);

pub(super) struct PolicySnapshot {
    pub(super) policy: Policy,
    pub(super) answers: ReadCache,
    metadata: Mutex<DiskAnswers<PathBuf, MetadataAnswer>>,
}

type MetadataAnswer = Result<Arc<FileMetadata>, Refusal>;

impl PolicySnapshot {
    pub(super) fn file_metadata(&self, spelling: &PathBuf) -> MetadataAnswer {
        let cached = self
            .metadata
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(spelling);
        if let Some(answer) = cached {
            return answer;
        }
        let answer = self.policy.file_metadata(spelling).map(Arc::new);
        self.metadata
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remember(spelling.clone(), answer.clone());
        answer
    }
}

#[derive(Default)]
pub(super) struct SnapshotCell {
    current: Mutex<Option<(Instant, Arc<PolicySnapshot>)>>,
    published: Condvar,
}

impl SnapshotCell {
    pub(super) fn get(&self) -> Option<Arc<PolicySnapshot>> {
        // Age schedules the next rebuild. Readers keep the published policy
        // while that build is pending.
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(_, snapshot)| Arc::clone(snapshot))
    }

    fn publish(&self, policy: Policy) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        *current = Some((
            Instant::now(),
            Arc::new(PolicySnapshot {
                policy,
                answers: Mutex::default(),
                metadata: Mutex::default(),
            }),
        ));
        self.published.notify_all();
    }

    fn fresh_for(&self, period: Duration) -> Option<Duration> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|(built, _)| period.checked_sub(built.elapsed()))
            .filter(|remaining| !remaining.is_zero())
    }

    pub(super) fn wait_for_initial(&self) {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            self.published
                .wait_timeout_while(current, RELOAD_WAIT, |snapshot| snapshot.is_none()),
        );
    }
}

#[derive(Clone, Default)]
pub(super) struct PolicyWorker(Arc<OnceLock<Option<SyncSender<()>>>>);

impl PolicyWorker {
    pub(super) fn start(&self, listing: &Arc<RwLock<Arc<Listing>>>) {
        self.start_with(listing, REFRESH_INTERVAL, Policy::for_server);
    }

    pub(super) fn start_with(
        &self,
        listing: &Arc<RwLock<Arc<Listing>>>,
        period: Duration,
        build: impl Fn(&NamedFilesConfig) -> Policy + Send + 'static,
    ) {
        self.0.get_or_init(|| {
            let (wake, requests) = mpsc::sync_channel(1);
            let listing = Arc::downgrade(listing);
            match crate::thread_spawn::spawn_named("herdr-named-files-policy", move || {
                run(listing, requests, period, build);
            }) {
                Ok(_) => Some(wake),
                Err(error) => {
                    tracing::warn!(%error, "could not start named files policy refresh");
                    None
                }
            }
        });
    }

    pub(super) fn started(&self) -> bool {
        self.0.get().is_some_and(Option::is_some)
    }

    pub(super) fn reload(&self) {
        if let Some(Some(wake)) = self.0.get() {
            let _ = wake.try_send(());
        }
    }
}

fn run(
    listing: Weak<RwLock<Arc<Listing>>>,
    requests: mpsc::Receiver<()>,
    period: Duration,
    build: impl Fn(&NamedFilesConfig) -> Policy,
) {
    loop {
        let Some(shared) = listing.upgrade() else {
            return;
        };
        let current = shared
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        drop(shared);
        let delay = if current.config.enabled {
            current.policy.fresh_for(period).unwrap_or_else(|| {
                current.policy.publish(build(&current.config));
                period
            })
        } else {
            period
        };
        drop(current);
        if requests.recv_timeout(delay) == Err(mpsc::RecvTimeoutError::Disconnected) {
            return;
        }
    }
}
