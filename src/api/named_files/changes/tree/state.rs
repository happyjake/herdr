use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use crate::api::schema::{ChangeCheckout, FileCheckout, FlatFile, NamedFileMark};

use super::super::super::{ConfirmedMark, NamedAt};
use super::super::{checkout::Answer, checkouts::NamedReach, Lane, ListedFile};
use super::{flat::FlatLists, DiskLevel};

const NAMED_LIMIT: usize = 512;
const JOB_LIMIT: usize = 16;
const LEVEL_TTL: Duration = Duration::from_secs(10);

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
    opened: BTreeMap<(NamedAt, u64), String>,
    pub(super) flats: FlatLists,
    levels: Vec<(LevelKey, Arc<Job<DiskLevel>>)>,
    reach: Memory,
    work_headers: Headers,
    checkout_headers: Headers,
    scoped_headers: Headers,
}

struct Named {
    file: Arc<ListedFile>,
    sequence: u64,
    opened_at: Option<NamedAt>,
}

#[derive(Default)]
pub(super) struct Memory {
    pub(super) generation: u64,
    pub(super) judged_at: Option<Instant>,
    pub(super) own: Option<PathBuf>,
    pub(super) family: Vec<PathBuf>,
    pub(super) written: Vec<PathBuf>,
    pub(super) changed: Vec<PathBuf>,
    pub(super) main: Vec<PathBuf>,
    pub(super) named: Vec<(Instant, NamedReach)>,
}

struct Header {
    at: Instant,
    generation: u64,
    checkout: ChangeCheckout,
}

type Headers = HashMap<PathBuf, Header>;

pub(in crate::api::named_files::changes) enum Judgment {
    Work,
    Checkouts,
}

pub(super) struct HeldScope {
    pub(super) roots: HashSet<PathBuf>,
    pub(super) named: Vec<(Instant, NamedReach)>,
    pub(super) changed: Vec<PathBuf>,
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

    pub(in crate::api::named_files) fn name_marks(
        &self,
        folders: Vec<ConfirmedMark>,
        new_rows: &[bool],
        read_at: Instant,
    ) -> Vec<NamedFileMark> {
        if folders.is_empty() {
            return Vec::new();
        }
        let skip = folders.len().saturating_sub(128);
        let mut state = self.lock();
        let marks: Vec<_> = folders
            .into_iter()
            .skip(skip)
            .filter_map(|mark| {
                let newly_printed = mark
                    .parts
                    .iter()
                    .any(|part| new_rows.get(part.line) == Some(&true));
                Some(NamedFileMark {
                    id: state.name(
                        mark.file,
                        newly_printed,
                        NamedAt::printed(read_at, &mark.parts),
                    )?,
                    parts: mark.parts,
                    at: None,
                })
            })
            .collect();
        state.evict_names_except(&marks);
        marks
    }

    pub(in crate::api::named_files) fn opened_folders(
        &self,
    ) -> Vec<(NamedAt, String, Arc<ListedFile>)> {
        let state = self.lock();
        state
            .opened
            .iter()
            .rev()
            .filter_map(|((at, _), id)| {
                let named = state.names.get(id)?;
                Some((*at, id.clone(), named.file.clone()))
            })
            .collect()
    }

    pub(in crate::api::named_files) fn has_opened_folders(&self) -> bool {
        !self.lock().opened.is_empty()
    }

    pub(in crate::api::named_files::changes) fn opened_folder(
        &self,
        id: &str,
    ) -> Option<Arc<ListedFile>> {
        let state = self.lock();
        let named = state.names.get(id)?;
        named.opened_at.map(|_| named.file.clone())
    }

    pub(in crate::api::named_files) fn relative_roots(&self, generation: u64) -> Arc<[PathBuf]> {
        self.known_relative_roots(generation).unwrap_or_default()
    }

    pub(in crate::api::named_files) fn known_relative_roots(
        &self,
        generation: u64,
    ) -> Option<Arc<[PathBuf]>> {
        let state = self.lock();
        let reach = &state.reach;
        if reach.generation != generation {
            return None;
        }
        let mut roots = Vec::new();
        for root in reach
            .own
            .iter()
            .chain(&reach.family)
            .chain(&reach.written)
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
        Some(roots.into())
    }

    pub(super) fn seed_preview_reach(&self, reach: Memory) {
        let mut state = self.lock();
        if state.reach.generation < reach.generation {
            state.reach = reach;
        }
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
        let (root, header) = state
            .work_headers
            .iter()
            .chain(&state.checkout_headers)
            .chain(&state.scoped_headers)
            .filter(|(root, header)| header.generation == generation && path.starts_with(root))
            .max_by_key(|(root, header)| (root.as_os_str().len(), header.at))?;
        let relative = path.strip_prefix(root).ok()?;
        let path = relative
            .iter()
            .map(|component| component.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let checkout = &header.checkout;
        Some(FileCheckout {
            id: checkout.id.clone(),
            name: checkout.name.clone(),
            branch: checkout.branch.clone(),
            path: Some(path),
        })
    }

    pub(super) fn held_scope(&self) -> HeldScope {
        let state = self.lock();
        HeldScope {
            roots: state
                .work_headers
                .keys()
                .chain(state.checkout_headers.keys())
                .chain(state.scoped_headers.keys())
                .cloned()
                .collect(),
            named: state.reach.named.clone(),
            changed: state.reach.changed.clone(),
        }
    }

    pub(super) fn replace_reach(
        &self,
        next: Memory,
        judgment: Judgment,
        headers: HashMap<PathBuf, ChangeCheckout>,
        still_reachable: &HashSet<PathBuf>,
    ) {
        let mut state = self.lock();
        if next.generation >= state.reach.generation && next.judged_at >= state.reach.judged_at {
            let Some(at) = next.judged_at else { return };
            let generation = next.generation;
            let keep = |root: &PathBuf, header: &mut Header| {
                if still_reachable.contains(root) {
                    header.generation = generation;
                    true
                } else {
                    header.at > at && header.generation == generation
                }
            };
            state.work_headers.retain(keep);
            state.checkout_headers.retain(keep);
            state.scoped_headers.retain(keep);
            let source = match judgment {
                Judgment::Work => &mut state.work_headers,
                Judgment::Checkouts => &mut state.checkout_headers,
            };
            source.retain(|_, header| header.at > at);
            for (root, checkout) in headers {
                source.entry(root).or_insert(Header {
                    at,
                    generation,
                    checkout,
                });
            }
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
        named: Option<NamedReach>,
    ) {
        let mut state = self.lock();
        if generation < state.reach.generation
            || state.reach.judged_at.is_some_and(|last| last > judged_at)
        {
            return;
        }
        if state
            .scoped_headers
            .get(&grant.root)
            .is_some_and(|header| header.at > judged_at)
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
        if let Some(named) = named {
            reach.named.retain(|(_, old)| !old.same_witness(&named));
            if reach.named.len() < 40 {
                reach.named.push((judged_at, named));
            }
        }
        if state.scoped_headers.len() < 40 || state.scoped_headers.contains_key(root) {
            state.scoped_headers.insert(
                root.clone(),
                Header {
                    at: judged_at,
                    generation,
                    checkout: checkout.clone(),
                },
            );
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
        reach.written.retain(|held| held != root);
        reach.changed.retain(|held| held != root);
        reach.main.retain(|held| held != root);
        reach.judged_at = Some(judged_at);
        let forget = |held: &PathBuf, header: &mut Header| held != root || header.at > judged_at;
        state.work_headers.retain(forget);
        state.checkout_headers.retain(forget);
        state.scoped_headers.retain(forget);
    }

    pub(in crate::api::named_files) fn flat_file(&self, id: &str) -> Option<(ListedFile, PathBuf)> {
        let State { flats, names, .. } = &mut *self.lock();
        let (folder_id, path) = flats.file(id)?;
        let folder = &names.get(folder_id)?.file;
        let relative = path.strip_prefix(&folder.canonical).ok()?;
        Some((
            ListedFile {
                canonical: path.to_owned(),
                spelling: folder.spelling.join(relative),
            },
            folder.canonical.clone(),
        ))
    }
}

impl State {
    fn name(
        &mut self,
        file: Arc<ListedFile>,
        newly_printed: bool,
        printed_at: NamedAt,
    ) -> Option<String> {
        let key = (file.canonical.clone(), file.spelling.clone());
        let id = match self.by_path.get(&key) {
            Some(id) if !newly_printed => return Some(id.clone()),
            Some(id) => id.clone(),
            None => new_id("d_named")?,
        };
        self.sequence += 1;
        let sequence = self.sequence;
        let previous = self.names.insert(
            id.clone(),
            Named {
                file,
                sequence,
                opened_at: None,
            },
        );
        if let Some(previous) = previous {
            self.oldest.remove(&previous.sequence);
            if let Some(at) = previous.opened_at {
                self.opened.remove(&(at, previous.sequence));
                let at = at.max(printed_at);
                self.names.get_mut(&id)?.opened_at = Some(at);
                self.opened.insert((at, sequence), id.clone());
            }
        } else {
            self.by_path.insert(key, id.clone());
        }
        self.oldest.insert(sequence, id.clone());
        Some(id)
    }

    fn evict_names_except(&mut self, marks: &[NamedFileMark]) {
        let excess = self.names.len().saturating_sub(NAMED_LIMIT);
        if excess == 0 {
            return;
        }
        let published: HashSet<_> = marks.iter().map(|mark| mark.id.as_str()).collect();
        let evicted: Vec<_> = self
            .oldest
            .iter()
            .filter(|(_, id)| !published.contains(id.as_str()))
            .take(excess)
            .map(|(&sequence, _)| sequence)
            .collect();
        for sequence in evicted {
            if let Some(id) = self.oldest.remove(&sequence) {
                if let Some(named) = self.names.remove(&id) {
                    if let Some(at) = named.opened_at {
                        self.opened.remove(&(at, named.sequence));
                    }
                    self.by_path
                        .remove(&(named.file.canonical.clone(), named.file.spelling.clone()));
                }
                self.flats.drop_folder(&id);
            }
        }
    }

    fn memory(&mut self, generation: u64) -> &mut Memory {
        if self.reach.generation != generation {
            self.reach = Memory {
                generation,
                named: std::mem::take(&mut self.reach.named),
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
        let sequence = named.sequence;
        let now = NamedAt::opened();
        if let Some(at) = named.opened_at.replace(now) {
            self.opened.remove(&(at, sequence));
        }
        self.opened.insert((now, sequence), id.to_owned());
        true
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
                    Ok((finished, _)) | Err(finished) => finished.elapsed() < LEVEL_TTL,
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

pub(super) type Finished<T> = Result<(Instant, Arc<T>), Instant>;

pub(super) struct Job<T> {
    ready: Mutex<Option<Finished<T>>>,
    changed: Condvar,
}

impl<T: Send + Sync + 'static> Job<T> {
    pub(super) fn start(
        lane: &Lane,
        run: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<Arc<Self>> {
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

    pub(super) fn ready(&self) -> Option<Finished<T>> {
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
