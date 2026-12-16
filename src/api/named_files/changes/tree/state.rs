use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use crate::api::schema::{ChangeCheckout, FileCheckout, FlatFile};

use super::super::{checkout::Answer, Lane, ListedFile};
use super::{DiskLevel, FlatListing};

const NAMED_LIMIT: usize = 512;
const JOB_LIMIT: usize = 16;
pub(super) const FLAT_TTL: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(in crate::api::named_files) struct TreeState(Mutex<State>);

impl fmt::Debug for TreeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TreeState").finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(super) struct State {
    sequence: u64,
    names: HashMap<String, Named>,
    by_path: HashMap<(PathBuf, PathBuf), String>,
    oldest: BTreeMap<u64, String>,
    flats: HashMap<String, (u64, Arc<Job<FlatListing>>)>,
    levels: Vec<(LevelKey, Arc<Job<DiskLevel>>)>,
    reach: Memory,
}

struct Named {
    file: Arc<ListedFile>,
    sequence: u64,
    opened: bool,
}

#[derive(Default)]
pub(super) struct Memory {
    pub(super) generation: u64,
    pub(super) judged_at: Option<Instant>,
    pub(super) own: Option<PathBuf>,
    pub(super) family: Vec<PathBuf>,
    pub(super) changed: Vec<PathBuf>,
    pub(super) main: Vec<PathBuf>,
    pub(super) checkouts: Vec<(PathBuf, ChangeCheckout)>,
}

pub(super) fn new_id(prefix: &str) -> Option<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

impl TreeState {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(in crate::api::named_files) fn name(
        &self,
        file: Arc<ListedFile>,
        newly_printed: bool,
    ) -> Option<String> {
        let mut state = self.lock();
        let key = (file.canonical.clone(), file.spelling.clone());
        let id = match state.by_path.get(&key) {
            Some(id) if !newly_printed => return Some(id.clone()),
            Some(id) => id.clone(),
            None => new_id("d_named")?,
        };
        state.sequence += 1;
        let sequence = state.sequence;
        let previous = state.names.insert(
            id.clone(),
            Named {
                file: file.clone(),
                sequence,
                opened: false,
            },
        );
        if let Some(previous) = previous {
            state.oldest.remove(&previous.sequence);
            state.names.get_mut(&id)?.opened = previous.opened;
        } else {
            state.by_path.insert(key, id.clone());
        }
        state.oldest.insert(sequence, id.clone());
        if state.names.len() > NAMED_LIMIT {
            if let Some((_, evicted)) = state.oldest.pop_first() {
                if let Some(named) = state.names.remove(&evicted) {
                    state
                        .by_path
                        .remove(&(named.file.canonical.clone(), named.file.spelling.clone()));
                }
                state.flats.remove(&evicted);
            }
        }
        Some(id)
    }

    pub(in crate::api::named_files) fn opened_folders(&self) -> Vec<Arc<ListedFile>> {
        let state = self.lock();
        state
            .oldest
            .values()
            .rev()
            .filter_map(|id| {
                let named = state.names.get(id)?;
                named.opened.then(|| named.file.clone())
            })
            .collect()
    }

    pub(in crate::api::named_files) fn relative_roots(&self, generation: u64) -> Arc<[PathBuf]> {
        let state = self.lock();
        let reach = &state.reach;
        let mut roots = Vec::new();
        if reach.generation == generation {
            for root in reach
                .own
                .iter()
                .chain(&reach.family)
                .chain(&reach.changed)
                .chain(&reach.main)
            {
                if !roots.contains(root) {
                    roots.push(root.clone());
                    if roots.len() == 8 {
                        break;
                    }
                }
            }
        }
        roots.into()
    }

    pub(in crate::api::named_files) fn file_checkout(
        &self,
        generation: u64,
        path: &Path,
    ) -> Option<FileCheckout> {
        let state = self.lock();
        if state.reach.generation != generation {
            return None;
        }
        let (_, checkout) = state
            .reach
            .checkouts
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.as_os_str().len())?;
        Some(FileCheckout {
            id: checkout.id.clone(),
            name: checkout.name.clone(),
            branch: checkout.branch.clone(),
        })
    }

    pub(super) fn replace_reach(&self, next: Memory) {
        let mut state = self.lock();
        if next.generation >= state.reach.generation && next.judged_at >= state.reach.judged_at {
            state.reach = next;
        }
    }

    pub(in crate::api::named_files::changes) fn remember_checkout(
        &self,
        generation: u64,
        judged_at: Instant,
        grant: &super::super::checkouts::Grant,
        checkout: &ChangeCheckout,
        own: bool,
    ) {
        let mut state = self.lock();
        if generation < state.reach.generation
            || state.reach.judged_at.is_some_and(|last| last > judged_at)
        {
            return;
        }
        let reach = state.memory(generation);
        let root = &grant.root;
        if own {
            reach.own = Some(root.clone());
        }
        if reach.main.len() < 40 {
            if let Some(main) = grant
                .main
                .as_ref()
                .filter(|main| !reach.main.contains(main))
            {
                reach.main.push(main.clone());
            }
        }
        if let Some((_, held)) = reach.checkouts.iter_mut().find(|(held, _)| held == root) {
            *held = checkout.clone();
        } else if reach.checkouts.len() < 40 {
            reach.checkouts.push((root.clone(), checkout.clone()));
        }
    }

    pub(in crate::api::named_files) fn forget_checkout(&self, root: &Path, judged_at: Instant) {
        let mut state = self.lock();
        let reach = &mut state.reach;
        if reach.judged_at.is_some_and(|last| last > judged_at) {
            return;
        }
        if reach.own.as_deref() == Some(root) {
            reach.own = None;
        }
        reach.family.retain(|held| held != root);
        reach.changed.retain(|held| held != root);
        reach.main.retain(|held| held != root);
        reach.checkouts.retain(|(held, _)| held != root);
        reach.judged_at = Some(judged_at);
    }

    pub(in crate::api::named_files) fn flat_file(&self, id: &str) -> Option<(ListedFile, PathBuf)> {
        let state = self.lock();
        for (folder_id, (_, job)) in &state.flats {
            let Some(Ok((finished, list))) = job.ready() else {
                continue;
            };
            if finished.elapsed() >= FLAT_TTL {
                continue;
            }
            if let Some(path) = list.paths.get(id) {
                let folder = &state.names.get(folder_id)?.file;
                let relative = path.strip_prefix(&folder.canonical).ok()?;
                return Some((
                    ListedFile {
                        canonical: path.clone(),
                        spelling: folder.spelling.join(relative),
                    },
                    folder.canonical.clone(),
                ));
            }
        }
        None
    }
}

impl State {
    fn memory(&mut self, generation: u64) -> &mut Memory {
        if self.reach.generation != generation {
            self.reach = Memory {
                generation,
                ..Memory::default()
            };
        }
        &mut self.reach
    }

    pub(super) fn named_folder(&self, id: &str) -> Option<Arc<ListedFile>> {
        self.names.get(id).map(|named| named.file.clone())
    }

    pub(super) fn opened(&mut self, id: &str) -> bool {
        let Some(named) = self.names.get_mut(id) else {
            return false;
        };
        named.opened = true;
        true
    }

    pub(super) fn flat_job(
        &mut self,
        id: &str,
        generation: u64,
        lane: &Lane,
        walk: impl FnOnce() -> Option<FlatListing> + Send + 'static,
    ) -> Option<Arc<Job<FlatListing>>> {
        self.flats.retain(|_, (generation_held, job)| {
            *generation_held == generation
                && job.ready().is_none_or(|answer| match answer {
                    Ok((held, _)) | Err(held) => held.elapsed() < FLAT_TTL,
                })
        });
        if let Some((_, job)) = self.flats.get(id) {
            return Some(job.clone());
        }
        self.names.get(id)?;
        let job = Job::start(lane, walk)?;
        self.flats.insert(id.to_owned(), (generation, job.clone()));
        Some(job)
    }

    pub(super) fn level_job(
        &mut self,
        key: LevelKey,
        lane: &Lane,
        judge: impl FnOnce() -> Option<DiskLevel> + Send + 'static,
    ) -> Option<Arc<Job<DiskLevel>>> {
        self.levels.retain(|(held, job)| {
            held.answer.strong_count() > 0
                && job.ready().is_none_or(|result| match result {
                    Ok((finished, _)) | Err(finished) => finished.elapsed() < FLAT_TTL,
                })
        });
        if let Some((_, job)) = self.levels.iter().find(|(held, _)| held.same(&key)) {
            return Some(job.clone());
        }
        if self.levels.len() >= JOB_LIMIT {
            let oldest = self
                .levels
                .iter()
                .position(|(_, job)| job.ready().is_some())?;
            self.levels.remove(oldest);
        }
        let job = Job::start(lane, judge)?;
        self.levels.push((key, job.clone()));
        Some(job)
    }

    pub(super) fn forget_level(&mut self, job: &Arc<Job<DiskLevel>>) {
        self.levels.retain(|(_, held)| !Arc::ptr_eq(held, job));
    }
}

pub(super) struct LevelKey {
    pub(super) answer: Weak<Answer>,
    pub(super) folder: PathBuf,
    pub(super) generation: u64,
    pub(super) directory: crate::platform::named_file::Facts,
    pub(super) spelling: Option<PathBuf>,
}

impl LevelKey {
    fn same(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.directory == other.directory
            && self.spelling == other.spelling
            && self.answer.ptr_eq(&other.answer)
            && self.folder == other.folder
    }
}

type Finished<T> = Result<(Instant, Arc<T>), Instant>;

pub(super) struct Job<T> {
    ready: Mutex<Option<Finished<T>>>,
    changed: Condvar,
}

impl<T: Send + Sync + 'static> Job<T> {
    fn start(lane: &Lane, run: impl FnOnce() -> Option<T> + Send + 'static) -> Option<Arc<Self>> {
        let job = Arc::new(Self {
            ready: Mutex::new(None),
            changed: Condvar::new(),
        });
        let worker = job.clone();
        lane.resolve(move || {
            let result = run();
            let finished = Instant::now();
            *worker.ready.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(result.map_or(Err(finished), |result| Ok((finished, Arc::new(result)))));
            worker.changed.notify_all();
        })?;
        Some(job)
    }

    fn ready(&self) -> Option<Finished<T>> {
        self.ready
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn wait(&self, deadline: Instant) -> Option<Finished<T>> {
        let state = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        self.changed
            .wait_timeout_while(
                state,
                deadline.saturating_duration_since(Instant::now()),
                |ready| ready.is_none(),
            )
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }
}

pub(super) fn flat_row(
    id: String,
    relative: &Path,
    facts: crate::platform::named_file::Facts,
) -> FlatFile {
    FlatFile {
        id,
        name: relative
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        folder: relative
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_string_lossy()
            .into_owned(),
        modified_ms: facts.modified_ms,
        size: facts.size,
    }
}
