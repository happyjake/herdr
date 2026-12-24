use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, SyncSender},
    Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock, Weak,
};
use std::time::{Duration, Instant};

use crate::config::NamedFilesConfig;

use super::{policy::Policy, DiskAnswers, Listing};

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
    pub(super) answers: Mutex<DiskAnswers>,
    /// Names what the policy says: a refresh that builds an equal policy
    /// keeps the generation of the one it replaces.
    pub(super) generation: u64,
}

static GENERATIONS: AtomicU64 = AtomicU64::new(1);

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

    pub(super) fn publish(&self, policy: Policy) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = match current.as_ref() {
            Some((_, previous)) if previous.policy == policy => previous.generation,
            _ => GENERATIONS.fetch_add(1, Ordering::Relaxed),
        };
        *current = Some((
            Instant::now(),
            Arc::new(PolicySnapshot {
                policy,
                answers: Mutex::default(),
                generation,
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
        self.start_with(listing, refresh_interval(), Policy::for_server);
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

fn refresh_interval() -> Duration {
    // Lets a test observe routine refreshes without waiting 30 seconds.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("HERDR_TEST_POLICY_REFRESH_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(50));
    }
    REFRESH_INTERVAL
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
