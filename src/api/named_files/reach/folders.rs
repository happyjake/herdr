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
    started: Instant,
    common: OnceLock<PathBuf>,
    result: OnceLock<Result<Arc<Folder>, Arc<Flight>>>,
}

type Jobs = HashMap<PathBuf, (u64, Arc<Flight>)>;
static JOBS: LazyLock<Mutex<Jobs>> = LazyLock::new(Mutex::default);

static AVAILABLE: Condvar = Condvar::new();

impl Flight {
    // Different live folders may resolve to the same common directory.
    // Return the current owner to the caller, freeing this worker first.
    fn claim(&self, generation: u64, common: PathBuf) -> Result<&Path, Arc<Flight>> {
        let jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, owner)) = jobs
            .values()
            .find(|(held, job)| *held == generation && job.common.get() == Some(&common))
        {
            return Err(owner.clone());
        }
        Ok(self.common.get_or_init(|| common))
    }
}

struct PendingFolder {
    key: PathBuf,
}

impl Drop for PendingFolder {
    fn drop(&mut self) {
        JOBS.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        AVAILABLE.notify_all();
    }
}

pub(super) fn lookup(
    base: &Arc<Listing>,
    snapshot: &Arc<super::super::policy_cache::PolicySnapshot>,
    path: &Path,
    since: Instant,
    request: &Request,
    deadline: Instant,
) -> Option<Arc<Folder>> {
    let confirm = !matches!(request, Request::Poll { confirm: false });
    loop {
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
            let marker_fresh = below.as_ref().is_none_or(|(_, at)| {
                since.saturating_duration_since(*at) < Duration::from_secs(2)
            });
            if marker_fresh && project.fresh(since, confirm) {
                return Some(Arc::new(Folder::checked(path, project.clone())));
            }
        }
        // Only polls may use an old absence, even if the probe times out.
        let local = known
            .filter(|p| matches!(request, Request::Poll { .. }) && p.local_root().is_some())
            .cloned();
        let background = local.as_ref().and_then(|p| {
            if confirm && p.fresh(since, false) {
                None
            } else if below.is_some() {
                Some(path)
            } else {
                p.local_root()
            }
        });
        let worker_base = base.clone();
        let worker_snapshot = snapshot.clone();
        let generation = snapshot.generation;
        let answer = probe(
            background.unwrap_or(path),
            generation,
            drive,
            since,
            deadline,
            background.is_some(),
            move |key, flight| {
                let base = worker_base;
                let snapshot = worker_snapshot;
                // A check may have finished while we waited for capacity.
                let latest = base
                    .projects
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(key, generation);
                if let Some(project) =
                    latest.filter(|project| project.fresh(since, confirm) || project.current())
                {
                    return Ok(Folder::checked(key, project));
                }
                let result = inspect(
                    &base,
                    &snapshot.policy,
                    generation,
                    key,
                    since,
                    confirm,
                    flight,
                )?;
                // An unfinished check says nothing about the previous answer.
                let finished = !matches!(result.checkout, Some((_, Err(Why::Changing))));
                if let Some(old) = cached.as_ref().filter(|_| finished) {
                    base.projects
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .forget(old);
                }
                Ok(result)
            },
        );
        match answer {
            Some(Probe::Ready(answer)) => return Some(answer),
            Some(Probe::Retry) if Instant::now() < deadline => continue,
            _ => return local.map(|old| Arc::new(Folder::checked(path, old))),
        }
    }
}

// A mount may be asleep. Never query its device or resolve names here.
fn drive_key(path: &Path) -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(mounts) = std::env::var_os("HERDR_TEST_FILE_MOUNTS") {
        if let Ok(rest) = path.strip_prefix(&mounts) {
            return PathBuf::from(mounts).join(rest.iter().next().unwrap_or_default());
        }
    }
    mount_prefix(path)
}

fn mount_prefix(path: &Path) -> PathBuf {
    let parts = if path.starts_with("/run/media") {
        5
    } else if path.starts_with("/media") {
        4
    } else if path.starts_with("/Volumes") || path.starts_with("/mnt") {
        3
    } else {
        2
    };
    path.components().take(parts).collect()
}

enum Probe {
    Ready(Arc<Folder>),
    Retry,
}

// The last deadline among the jobs holding a full quota. An exhausted
// quota held entirely by overdue probes must not charge every new poll.
fn full_until(jobs: &Jobs, drive: Option<&Path>) -> Option<Instant> {
    let blocking = |limit, same_drive| {
        let active = jobs
            .values()
            .map(|(_, job)| job)
            .filter(|job| {
                if same_drive {
                    job.drive.as_deref() == drive
                } else {
                    job.drive.is_some()
                }
            })
            .map(|job| job.deadline);
        (active.clone().count() >= limit)
            .then(|| active.max())
            .flatten()
    };
    if drive.is_none() {
        blocking(4, true)
    } else {
        blocking(2, true).or_else(|| blocking(6, false))
    }
}

fn probe(
    path: &Path,
    generation: u64,
    drive: Option<PathBuf>,
    since: Instant,
    deadline: Instant,
    background: bool,
    work: impl FnOnce(&Path, &Flight) -> Result<Folder, Arc<Flight>> + Send + 'static,
) -> Option<Probe> {
    let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
    let flight = loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        if let Some((held_generation, job)) = jobs.get(path) {
            if *held_generation != generation || now >= job.deadline {
                return None;
            }
            break job.clone();
        }
        if let Some(until) = full_until(&jobs, drive.as_deref()) {
            if background {
                return None;
            }
            let wait = deadline.min(until).checked_duration_since(now)?;
            jobs = AVAILABLE
                .wait_timeout(jobs, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        let flight = Arc::new(Flight {
            drive,
            started: now,
            deadline,
            common: OnceLock::new(),
            result: OnceLock::new(),
        });
        let job = flight.clone();
        let key = path.to_owned();
        crate::thread_spawn::spawn_named("herdr-file-folder", move || {
            let pending = PendingFolder { key };
            let result = work(&pending.key, &job);
            let _ = job.result.set(result.map(Arc::new));
        })
        .ok()?;
        jobs.insert(path.to_owned(), (generation, flight.clone()));
        break flight;
    };
    if background {
        return None;
    }
    let wait_for = |jobs, target: &Arc<Flight>| {
        let active = |jobs: &Jobs| jobs.values().any(|(_, job)| Arc::ptr_eq(job, target));
        let (jobs, _) = AVAILABLE
            .wait_timeout_while(
                jobs,
                deadline
                    .min(target.deadline)
                    .saturating_duration_since(Instant::now()),
                |jobs| active(jobs),
            )
            .unwrap_or_else(PoisonError::into_inner);
        (!active(&jobs)).then_some(jobs)
    };
    let jobs = wait_for(jobs, &flight)?;
    match flight.result.get()? {
        Ok(answer) if flight.started >= since => Some(Probe::Ready(answer.clone())),
        Ok(_) => Some(Probe::Retry),
        Err(owner) => wait_for(jobs, owner).map(|_| Probe::Retry),
    }
}

fn inspect(
    base: &Listing,
    policy: &Policy,
    generation: u64,
    folder: &Path,
    since: Instant,
    confirm: bool,
    flight: &Flight,
) -> Result<Folder, Arc<Flight>> {
    let mut answer = Folder {
        path: folder.to_owned(),
        checkout: None,
        flat: false,
    };
    let Ok(canonical) = folder.canonicalize() else {
        return Ok(answer);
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
        return Ok(answer);
    };
    if answer.path.starts_with(root.join(".git")) {
        return Ok(answer);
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
        _ => {
            let common = flight.claim(generation, Projects::common_key(root, policy))?;
            let _checks = super::super::changes::repository::Checks::until(flight.deadline);
            project(root, policy, generation, &base.projects, common)
        }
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
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn mount_prefix_groups_only_projects_on_the_same_drive() {
        for parent in ["/run/media/user", "/media/user", "/Volumes", "/mnt", ""] {
            for name in ["a", "b"] {
                let mount = PathBuf::from(format!("{parent}/{name}"));
                assert_eq!(mount_prefix(&mount.join("project/nested")), mount);
                assert_eq!(mount_prefix(&mount.join("other")), mount);
            }
        }
    }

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
            Instant::now(),
            deadline,
            false,
            move |_, _| {
                started.send(()).unwrap();
                panic!("folder inspection failed");
            },
        );
        observed.try_recv().unwrap();
        assert!(failed.is_none());
        assert!(!JOBS.lock().unwrap().contains_key(&path));
        let now = Instant::now();
        assert!(now < deadline, "waiter stayed asleep until the deadline");
        let answer = lookup(
            &base,
            &snapshot,
            &path,
            now,
            &Request::Poll { confirm: false },
            deadline,
        )
        .unwrap();
        assert_eq!(answer.path, path);
        assert!(!JOBS.lock().unwrap().contains_key(&path));
    }
}
