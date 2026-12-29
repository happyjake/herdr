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
    drive: Option<PathBuf>,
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
    let (cached, below, drive) = {
        let projects = base.projects.lock().unwrap_or_else(PoisonError::into_inner);
        // Ancestors only help budget the job. A nested folder still needs
        // its own marker walk before it can use any grant.
        let drive = if snapshot.policy.in_area(path) {
            path.ancestors()
                .find_map(|root| projects.get(root, snapshot.generation))
                .and_then(|p| {
                    p.roots
                        .first()
                        .or(p.bare.as_ref())
                        .map(|root| drive_key(root))
                })
        } else {
            Some(drive_key(path))
        };
        let cached = projects.get(path, snapshot.generation);
        let below = if cached.is_none() {
            projects.below(path, snapshot.generation)
        } else {
            None
        };
        (cached, below, drive)
    };
    #[cfg(debug_assertions)]
    let confirm = confirm || std::env::var_os("HERDR_TEST_REACH_CHECKS").is_some();
    let known = cached.as_ref().or_else(|| below.as_ref().map(|(p, _)| p));
    if let Some(project) = known {
        let marker_fresh = below
            .as_ref()
            .is_none_or(|(_, at)| since.saturating_duration_since(*at) < Duration::from_secs(2));
        if marker_fresh && project.fresh(since, confirm) {
            return Some(Arc::new(Folder::checked(path, project.clone())));
        }
    }
    // Serve the old local answer while one worker checks the project.
    // A fresh explicit name can request an early confirmation.
    let local = known.filter(|p| p.local_root().is_some()).cloned();
    let background = local.as_ref().and_then(|p| {
        if confirm && p.fresh(since, false) {
            None
        } else if below.is_some() {
            Some(path)
        } else {
            p.local_root()
        }
    });
    let base = base.clone();
    let snapshot = snapshot.clone();
    let generation = snapshot.generation;
    let answer = probe(
        background.unwrap_or(path),
        generation,
        drive,
        background.is_none().then_some(deadline),
        move |key| {
            if let Some(project) = cached.as_ref().filter(|project| project.current()) {
                return Some(Folder::checked(key, project.clone()));
            }
            let result = inspect(&base, &snapshot.policy, generation, key, since, confirm)?;
            if let Some(old) = &cached {
                base.projects
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .forget(old);
            }
            Some(result)
        },
    );
    answer.or_else(|| local.map(|old| Arc::new(Folder::checked(path, old))))
}

// A mount may be asleep. Never query its device or resolve names here.
fn drive_key(path: &Path) -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(mounts) = std::env::var_os("HERDR_TEST_FILE_MOUNTS") {
        if let Ok(rest) = path.strip_prefix(&mounts) {
            return PathBuf::from(mounts).join(rest.iter().next().unwrap_or_default());
        }
    }
    let parts = if ["/Volumes", "/mnt", "/media"]
        .iter()
        .any(|base| path.starts_with(base))
    {
        3
    } else {
        2
    };
    path.components().take(parts).collect()
}

fn probe(
    path: &Path,
    generation: u64,
    drive: Option<PathBuf>,
    deadline: Option<Instant>,
    work: impl FnOnce(&Path) -> Option<Folder> + Send + 'static,
) -> Option<Arc<Folder>> {
    let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
    let flight = if let Some((held_generation, job)) = jobs.get(path) {
        if *held_generation != generation || Instant::now() >= job.deadline {
            return None;
        }
        job.clone()
    } else {
        let external = jobs.values().filter(|(_, job)| job.drive.is_some()).count();
        let full = match &drive {
            Some(key) => {
                external >= 6
                    || jobs
                        .values()
                        .filter(|(_, job)| job.drive.as_ref() == Some(key))
                        .count()
                        >= 2
            }
            None => jobs.len() - external >= 4,
        };
        if full {
            return None;
        }
        let flight = Arc::new(Flight {
            drive,
            deadline: deadline.unwrap_or_else(Instant::now),
            result: OnceLock::new(),
            done: Condvar::new(),
        });
        let job = flight.clone();
        let key = path.to_owned();
        crate::thread_spawn::spawn_named("herdr-file-folder", move || {
            let pending = PendingFolder { key, flight: job };
            if let Some(folder) = work(&pending.key) {
                let _ = pending.flight.result.set(Arc::new(folder));
            }
        })
        .ok()?;
        jobs.insert(path.to_owned(), (generation, flight.clone()));
        flight
    };
    let deadline = deadline?;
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
) -> Option<Folder> {
    let mut answer = Folder {
        path: folder.to_owned(),
        checkout: None,
        flat: false,
    };
    let Ok(canonical) = folder.canonicalize() else {
        return Some(answer);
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
        return Some(answer);
    };
    if answer.path.starts_with(root.join(".git")) {
        return Some(answer);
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
        _ => project(root, policy, generation, &base.projects).transpose()?,
    };
    if root != folder
        && policy.in_area(folder)
        && answer.path == folder
        && result.as_ref().is_ok_and(|p| p.local_root().is_some())
    {
        base.projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remember_folder(folder, root);
    }
    answer.checkout = Some((root.to_owned(), result));
    Some(answer)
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
        let failed = probe(
            &path,
            snapshot.generation,
            None,
            Some(deadline),
            move |_| {
                started.send(()).unwrap();
                panic!("folder inspection failed");
            },
        );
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
