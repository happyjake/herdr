//! Disk probes run before a request claims a file permit or checkout slot.
//! A stalled folder occupies a single worker until the filesystem returns.
use super::*;
use crate::platform::named_file::directory_identity;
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
    result: Mutex<Option<Arc<Folder>>>,
    done: Condvar,
}

type Jobs = HashMap<PathBuf, (u64, Arc<Flight>)>;
static JOBS: LazyLock<Mutex<Jobs>> = LazyLock::new(Mutex::default);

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
    let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
    let flight = if let Some((generation, job)) = jobs.get(path) {
        if *generation != snapshot.generation || Instant::now() >= job.deadline {
            return None;
        }
        job.clone()
    } else {
        // Leave capacity for a configured checkout even when all external
        // drives are sleeping. Do not queue another lookup on each poll.
        let limit = if snapshot.policy.in_area(path) { 4 } else { 3 };
        if jobs.len() >= limit {
            return None;
        }
        let flight = Arc::new(Flight {
            deadline,
            result: Mutex::default(),
            done: Condvar::new(),
        });
        let job = flight.clone();
        let base = base.clone();
        let generation = snapshot.generation;
        let snapshot = snapshot.clone();
        let key = path.to_owned();
        crate::thread_spawn::spawn_named("herdr-file-folder", move || {
            let folder = match cached {
                Some(project) if project.current() => Folder::checked(&key, project),
                _ => inspect(&base, &snapshot.policy, generation, &key, since, confirm),
            };
            let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
            jobs.remove(&key);
            *job.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(folder));
            job.done.notify_all();
        })
        .ok()?;
        jobs.insert(path.to_owned(), (generation, flight.clone()));
        flight
    };
    drop(jobs);
    let result = flight.result.lock().unwrap_or_else(PoisonError::into_inner);
    let (answer, _) = flight
        .done
        .wait_timeout_while(
            result,
            deadline.saturating_duration_since(Instant::now()),
            |result| result.is_none(),
        )
        .unwrap_or_else(PoisonError::into_inner);
    answer.clone()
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
    if let Some(first) = answer
        .path
        .strip_prefix(root)
        .ok()
        .and_then(|relative| relative.iter().next())
    {
        if first.eq_ignore_ascii_case(".git") {
            let actual = directory_identity(&root.join(first));
            if first == ".git"
                || actual.is_some() && actual == directory_identity(&root.join(".git"))
            {
                return answer;
            }
        }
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
