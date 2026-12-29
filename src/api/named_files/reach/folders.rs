//! Disk probes run before a request claims a file permit or checkout slot.
//! A stalled folder occupies a single worker until the filesystem returns.
use super::*;
use std::sync::{Condvar, LazyLock, Mutex};

pub(super) struct Folder {
    pub(super) path: PathBuf,
    pub(super) checkout: Option<(PathBuf, Result<Arc<Project>, Why>)>,
    pub(super) flat: bool,
}

impl Folder {
    fn checked(path: &Path, project: Arc<Project>) -> Self {
        Self {
            path: path.into(),
            checkout: Some((path.into(), Ok(project))),
            flat: false,
        }
    }
}

struct Flight {
    deadline: Instant,
    result: OnceLock<Arc<Folder>>,
    done: Condvar,
}

type Jobs = HashMap<PathBuf, (u64, Arc<Flight>)>;
static JOBS: LazyLock<Mutex<Jobs>> = LazyLock::new(Mutex::default);

struct PendingFolder {
    key: PathBuf,
    flight: Arc<Flight>,
}

impl Drop for PendingFolder {
    fn drop(&mut self) {
        JOBS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        self.flight.done.notify_all();
    }
}

pub(super) fn lookup(
    base: &Arc<Listing>,
    snapshot: &Arc<super::super::policy_cache::PolicySnapshot>,
    path: &Path,
    since: Instant,
    confirm: bool,
    deadline: Instant,
) -> Option<Arc<Folder>> {
    let cached = base
        .projects
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path, snapshot.generation);
    if let Some(project) = cached
        .as_ref()
        .filter(|project| project.fresh(since, confirm))
    {
        return Some(Arc::new(Folder::checked(path, project.clone())));
    }
    let base = base.clone();
    let snapshot = snapshot.clone();
    let generation = snapshot.generation;
    probe(
        path,
        generation,
        snapshot.policy.in_area(path),
        deadline,
        move |key| match cached {
            Some(project) if project.current() => Folder::checked(key, project),
            _ => inspect(&base, &snapshot.policy, generation, key, since, confirm),
        },
    )
}

fn probe(
    path: &Path,
    generation: u64,
    local: bool,
    deadline: Instant,
    work: impl FnOnce(&Path) -> Folder + Send + 'static,
) -> Option<Arc<Folder>> {
    let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
    let flight = if let Some((held_generation, job)) = jobs.get(path) {
        if *held_generation != generation || Instant::now() >= job.deadline {
            return None;
        }
        job.clone()
    } else {
        // Leave capacity for a configured checkout even when all external
        // drives are sleeping. Do not queue another lookup on each poll.
        let limit = if local { 4 } else { 3 };
        if jobs.len() >= limit {
            return None;
        }
        let flight = Arc::new(Flight {
            deadline,
            result: OnceLock::new(),
            done: Condvar::new(),
        });
        let job = flight.clone();
        let key = path.to_owned();
        crate::thread_spawn::spawn_named("herdr-file-folder", move || {
            let pending = PendingFolder { key, flight: job };
            let folder = work(&pending.key);
            let _ = pending.flight.result.set(Arc::new(folder));
        })
        .ok()?;
        jobs.insert(path.to_owned(), (generation, flight.clone()));
        flight
    };
    // Removal completes this flight even on unwind. A later job for
    // the same path must not keep its predecessor's waiters asleep.
    let (_jobs, _) = flight
        .done
        .wait_timeout_while(
            jobs,
            deadline.saturating_duration_since(Instant::now()),
            |jobs| {
                jobs.get(path)
                    .is_some_and(|(_, current)| Arc::ptr_eq(current, &flight))
            },
        )
        .unwrap_or_else(PoisonError::into_inner);
    flight.result.get().cloned()
}

fn inspect(
    base: &Listing,
    policy: &Policy,
    generation: u64,
    folder: &Path,
    since: Instant,
    confirm: bool,
) -> Folder {
    let mut answer = Folder {
        path: folder.to_owned(),
        checkout: None,
        flat: false,
    };
    let Ok(canonical) = folder.canonicalize() else {
        return answer;
    };
    answer.path = policy.first_name(&canonical);
    let Some(root) =
        answer
            .path
            .ancestors()
            .find(|ancestor| match ancestor.join(".git").symlink_metadata() {
                Ok(_) => true,
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            })
    else {
        answer.flat = super::super::changes::admits_folder(&answer.path, policy);
        return answer;
    };
    if answer.path.starts_with(root.join(".git")) {
        return answer;
    }
    // A nested working folder still has to find its nearest marker.
    // The common records have already been checked at the checkout root.
    let cached = if root != folder {
        base.projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(root, generation)
    } else {
        None
    };
    let result = match cached {
        Some(held) if held.fresh(since, confirm) || held.current() => Ok(held),
        _ => project(root, policy, generation, &base.projects),
    };
    answer.checkout = Some((root.to_owned(), result));
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwinding_folder_probe_releases_its_waiter_and_allows_the_next_lookup() {
        let path = std::env::temp_dir().canonicalize().unwrap();
        let base = Arc::new(Listing::default());
        base.policy
            .publish(Policy::new(Some(path.clone()), [], &[], &[], []));
        let snapshot = base.policy.get().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (started, observed) = std::sync::mpsc::channel();
        let failed = probe(&path, snapshot.generation, true, deadline, move |_| {
            started.send(()).unwrap();
            panic!("folder inspection failed");
        });
        observed.try_recv().unwrap();
        assert!(failed.is_none());
        assert!(!JOBS.lock().unwrap().contains_key(&path));
        let now = Instant::now();
        assert!(now < deadline, "waiter stayed asleep until the deadline");
        let answer = lookup(&base, &snapshot, &path, now, false, deadline).unwrap();
        assert_eq!(answer.path, path);
        assert!(!JOBS.lock().unwrap().contains_key(&path));
    }
}
