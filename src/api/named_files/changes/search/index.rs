use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::Instant;

use crate::api::schema::ChangeCheckout;
use crate::platform::named_file::{self, Facts};

use super::super::super::{policy::Policy, policy_cache::PolicySnapshot};
use super::super::checkout::{ms, Answer, Work};
use super::super::git_lane::{path_from_git, Command, Git};
use super::super::repository::Repository;
use super::{read_record, Hold};

pub(in crate::api::named_files::changes) const PATH_LIMIT: usize = 200_000;
const CHUNK: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct Stamp(Option<Facts>);

impl Stamp {
    pub(in crate::api::named_files::changes) fn read(repo: &Repository) -> io::Result<Self> {
        facts(&repo.git_dir.join("index")).map(Self)
    }
}

pub(in crate::api::named_files::changes) fn facts(path: &Path) -> io::Result<Option<Facts>> {
    let facts = path
        .canonicalize()
        .and_then(|path| named_file::inspect(&path));
    match facts {
        Ok(facts) => Ok(Some(facts)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(in crate::api::named_files::changes) struct Index {
    pub(super) entries: Vec<Entry>,
    pub(super) truncated: bool,
    pub(super) took_ms: u64,
    pub(in crate::api::named_files::changes) checkout: Option<ChangeCheckout>,
    verdicts: Verdicts,
}

pub(in crate::api::named_files::changes) struct LevelPaths {
    pub(in crate::api::named_files::changes) folders: Vec<PathBuf>,
    pub(in crate::api::named_files::changes) files: Vec<PathBuf>,
    pub(in crate::api::named_files::changes) hidden: usize,
    pub(in crate::api::named_files::changes) truncated: bool,
    pub(in crate::api::named_files::changes) has_tracked: bool,
}

pub(super) struct Entry {
    pub(super) path: Box<Path>,
    pub(super) folded: Box<str>,
}

/// The name verdicts of one policy generation. One pass at a time works
/// them out for a list and a generation, apart from any request.
#[derive(Default)]
struct Verdicts {
    state: Mutex<VerdictState>,
    finished: Condvar,
}

#[derive(Default)]
struct VerdictState {
    generation: Option<u64>,
    entries: Option<Arc<[bool]>>,
    running: bool,
}

impl Index {
    #[cfg(test)]
    pub(super) fn for_test(paths: &[&Path], truncated: bool) -> Self {
        Self {
            entries: paths
                .iter()
                .map(|path| Entry {
                    path: (*path).into(),
                    folded: "".into(),
                })
                .collect(),
            truncated,
            took_ms: 0,
            checkout: None,
            verdicts: Verdicts::default(),
        }
    }

    pub(in crate::api::named_files::changes) fn path_count(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn locate(&self, path: &Path) -> Option<usize> {
        self.entries
            .binary_search_by(|entry| entry.path.as_os_str().cmp(path.as_os_str()))
            .ok()
    }

    pub(in crate::api::named_files::changes) fn tracks_folder(&self, folder: &Path) -> bool {
        let (start, end, _) = self.folder_range(folder);
        start < end
    }

    /// Git lists paths in byte order. Beyond a cut we cannot infer that
    /// a disk name is absent. A folder's descendants sort with its slash.
    pub(in crate::api::named_files::changes) fn covers_name(
        &self,
        parent: &Path,
        name: &Path,
        folder: bool,
    ) -> bool {
        if !self.truncated {
            return true;
        }
        let mut prefix = parent.join(name).into_os_string();
        if folder {
            prefix.push("/");
        }
        self.entries
            .last()
            .is_some_and(|last| prefix.as_os_str() <= last.path.as_os_str())
    }

    fn folder_range(&self, folder: &Path) -> (usize, usize, usize) {
        let mut prefix = Vec::new();
        for part in folder.components() {
            prefix.extend_from_slice(part.as_os_str().as_encoded_bytes());
            prefix.push(b'/');
        }
        let (start, end) = if prefix.is_empty() {
            (0, self.entries.len())
        } else {
            let start = self
                .entries
                .partition_point(|entry| bytes(entry) < prefix.as_slice());
            let last = prefix.len() - 1;
            prefix[last] = b'0';
            let end = start
                + self.entries[start..].partition_point(|entry| bytes(entry) < prefix.as_slice());
            (start, end)
        };
        (start, end, prefix.len())
    }

    /// Cut the raw-byte range before visiting its immediate children.
    /// A whole child subtree occupies one consecutive interval within it.
    pub(in crate::api::named_files::changes) fn level(
        &self,
        folder: &Path,
        allowed: Option<&[bool]>,
        alias: Option<&dyn Fn(&Path) -> bool>,
    ) -> LevelPaths {
        let (mut at, end, prefix_len) = self.folder_range(folder);
        let mut level = LevelPaths {
            folders: Vec::new(),
            files: Vec::new(),
            hidden: 0,
            truncated: self.truncated,
            has_tracked: at < end,
        };
        while at < end {
            let entry = &self.entries[at];
            let rest = &bytes(entry)[prefix_len..];
            if let Some(separator) = rest.iter().position(|&byte| byte == b'/') {
                let mut upper = bytes(entry)[..prefix_len + separator].to_vec();
                upper.push(b'0');
                let next = at
                    + self.entries[at..end]
                        .partition_point(|entry| bytes(entry) < upper.as_slice());
                let visible = allowed.is_none_or(|allowed| match alias {
                    Some(allows) => (at..next).any(|i| allowed[i] && allows(&self.entries[i].path)),
                    None => allowed[at..next].contains(&true),
                });
                if visible {
                    if let Some(name) = entry
                        .path
                        .strip_prefix(folder)
                        .ok()
                        .and_then(|path| path.components().next())
                    {
                        level.folders.push(name.as_os_str().into());
                    }
                } else {
                    level.hidden += 1;
                }
                at = next;
            } else {
                if allowed.is_none_or(|allowed| allowed[at])
                    && alias.is_none_or(|allows| allows(&entry.path))
                {
                    if let Some(name) = entry.path.file_name() {
                        level.files.push(name.into());
                    }
                } else {
                    level.hidden += 1;
                }
                at += 1;
            }
        }
        // A name sorts without its slash (for example "a" before "a-").
        level
            .folders
            .sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        level
    }

    fn retained_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self
                .entries
                .iter()
                .map(|entry| entry.path.as_os_str().len() + entry.folded.len())
                .sum::<usize>()
            + self.entries.len() * std::mem::size_of::<bool>()
    }
}

fn bytes(entry: &Entry) -> &[u8] {
    entry.path.as_os_str().as_encoded_bytes()
}

/// The kept name verdicts of `answer`'s list under `policy`. When they are
/// not complete, the one pass for this list and policy generation is started
/// or joined, and the caller waits for it within `hold`. A request
/// whose hold ends leaves the pass running; a later request finds it further
/// along or done. A pass ends early when `current` says its policy or its
/// listing was replaced, or when its list is dropped.
pub(in crate::api::named_files::changes) fn verdicts(
    answer: &Arc<Answer>,
    root: &Path,
    policy: &Arc<PolicySnapshot>,
    current: impl Fn() -> bool + Send + 'static,
    hold: Hold<'_>,
) -> io::Result<Arc<[bool]>> {
    let Answer::Indexed(index) = answer.as_ref() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let generation = policy.generation;
    let verdicts = &index.verdicts;
    let mut state = verdicts
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if state.generation > Some(generation) {
        // The caller's policy was replaced: the newer one's pass goes on.
        return Err(io::ErrorKind::Interrupted.into());
    }
    if state.generation != Some(generation) || (state.entries.is_none() && !state.running) {
        *state = VerdictState {
            generation: Some(generation),
            entries: None,
            running: true,
        };
        let pass = Pass {
            answer: Arc::downgrade(answer),
            root: root.to_path_buf(),
            policy: policy.clone(),
        };
        if crate::thread_spawn::spawn_named("herdr-search-names", move || pass.run(current))
            .is_err()
        {
            state.running = false;
            return Err(io::ErrorKind::Other.into());
        }
    }
    loop {
        if state.generation == Some(generation) {
            if let Some(entries) = &state.entries {
                return Ok(entries.clone());
            }
            if !state.running {
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
        let step = hold.step().ok_or(io::ErrorKind::TimedOut)?;
        state = verdicts
            .finished
            .wait_timeout(state, step)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

struct Pass {
    answer: Weak<Answer>,
    root: PathBuf,
    policy: Arc<PolicySnapshot>,
}

impl Pass {
    fn run(self, current: impl Fn() -> bool) {
        let generation = self.policy.generation;
        let mut judged = Vec::new();
        loop {
            // The pass holds its list only while it judges one chunk.
            let Some(answer) = self.answer.upgrade() else {
                return;
            };
            let Answer::Indexed(index) = answer.as_ref() else {
                return;
            };
            let verdicts = &index.verdicts;
            let mine = || {
                verdicts
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .generation
                    == Some(generation)
            };
            if !mine() {
                return;
            }
            if !current() {
                let mut state = verdicts
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if state.generation == Some(generation) {
                    state.running = false;
                    verdicts.finished.notify_all();
                }
                return;
            }
            let start = judged.len();
            let Some(chunk) = index
                .entries
                .get(start..(start + CHUNK).min(index.entries.len()))
            else {
                return;
            };
            if chunk.is_empty() {
                let mut state = verdicts
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if state.generation == Some(generation) {
                    super::test_log(&format!("names {}", judged.len()));
                    state.entries = Some(std::mem::take(&mut judged).into());
                    state.running = false;
                    verdicts.finished.notify_all();
                }
                return;
            }
            test_delay();
            judged.extend(
                chunk
                    .iter()
                    .map(|entry| allowed_path(&self.policy.policy, &self.root, &entry.path)),
            );
        }
    }
}

pub(super) fn allowed_path(policy: &Policy, root: &Path, path: &Path) -> bool {
    // Git's validated relative path is under the canonical checkout root.
    // Only the path is judged here. A named-file read checks the filesystem.
    policy.allows_canonical(&root.join(path))
}

pub(super) fn judge_in_job(
    index: &Index,
    root: &Path,
    policy: &PolicySnapshot,
    git: &Git<'_>,
) -> io::Result<Arc<[bool]>> {
    let lock = || {
        index
            .verdicts
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    {
        let state = lock();
        if state.generation == Some(policy.generation) {
            if let Some(entries) = &state.entries {
                return Ok(entries.clone());
            }
        }
    }
    let mut entries = Vec::with_capacity(index.entries.len());
    for chunk in index.entries.chunks(CHUNK) {
        git.check()?;
        entries.extend(
            chunk
                .iter()
                .map(|entry| allowed_path(&policy.policy, root, &entry.path)),
        );
    }
    let entries: Arc<[bool]> = entries.into();
    let mut state = lock();
    if state.generation <= Some(policy.generation) {
        *state = VerdictState {
            generation: Some(policy.generation),
            running: false,
            entries: Some(entries.clone()),
        };
        index.verdicts.finished.notify_all();
    }
    Ok(entries)
}

pub(in crate::api::named_files::changes) fn read(
    work: &Work,
    git: &Git<'_>,
    stamp: Stamp,
) -> io::Result<Answer> {
    let start = Instant::now();
    // Facts still valid by their own inputs are not read again: an index
    // change then costs the lane's check and ls-files.
    let checkout = match git.known_checkout() {
        Some(checkout) => {
            git.publish_checkout(checkout.clone());
            checkout
        }
        None => work.identify_index(git)?,
    };
    read_paths(work, git, stamp, checkout, start)
}

pub(super) fn read_paths(
    work: &Work,
    git: &Git<'_>,
    stamp: Stamp,
    checkout: ChangeCheckout,
    start: Instant,
) -> io::Result<Answer> {
    let limit = path_limit();
    // Paths are folded as git prints them, so the job ends, and frees the
    // checkout's git slot, when ls-files exits. Names are judged apart from
    // the job, by the pass of `verdicts`.
    let (entries, truncated) = git
        .run(&work.repo.root, Command::Index, &[], None, |stdout| {
            let mut input = BufReader::new(stdout);
            let mut record = Vec::new();
            let mut entries = Vec::new();
            while read_record(&mut input, &mut record)? {
                if entries.len() == limit {
                    io::copy(&mut input, &mut io::sink())?;
                    return Ok((entries, true));
                }
                let path = path_from_git(&record).ok_or(io::ErrorKind::InvalidData)?;
                let folded = path.to_string_lossy().to_lowercase().into_boxed_str();
                entries.push(Entry {
                    path: path.into_boxed_path(),
                    folded,
                });
            }
            Ok((entries, false))
        })?
        .ok_or(io::ErrorKind::InvalidData)?;
    if Stamp::read(&work.repo)? != stamp {
        return Ok(Answer::Superseded);
    }
    let index = Index {
        entries,
        truncated,
        took_ms: ms(start.elapsed()),
        checkout: Some(checkout),
        verdicts: Verdicts::default(),
    };
    tracing::debug!(
        paths = index.entries.len(),
        bytes = index.retained_bytes(),
        "kept tracked paths"
    );
    Ok(Answer::Indexed(Box::new(index)))
}

/// A test-only pause per chunk of judged names, to make a pass longer than
/// the hold.
fn test_delay() {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("HERDR_TEST_SEARCH_JUDGE_DELAY_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

fn path_limit() -> usize {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var_os("HERDR_TEST_SEARCH_PATH_LIMIT")
        .and_then(|value| value.to_str()?.parse::<usize>().ok())
    {
        return limit.clamp(1, PATH_LIMIT);
    }
    PATH_LIMIT
}

#[cfg(test)]
mod level_tests {
    use super::*;
    use std::ffi::OsStr;

    fn cut(
        index: &Index,
        folder: &Path,
        allowed: &[bool],
    ) -> (Vec<PathBuf>, Vec<PathBuf>, usize, bool) {
        let level = index.level(folder, Some(allowed), None);
        (level.folders, level.files, level.hidden, level.truncated)
    }

    #[test]
    fn tree_slice_range_distinguishes_slash_from_adjacent_bytes_and_shared_prefixes() {
        let list = Index::for_test(
            &[
                "a",
                "a-",
                "a./leaf",
                "a/child/leaf",
                "a/entry",
                "a0",
                "ab/leaf",
            ]
            .map(Path::new),
            false,
        );
        assert_eq!(
            cut(&list, Path::new("a"), &[true; 7]),
            (vec!["child".into()], vec!["entry".into()], 0, false)
        );
        assert_eq!(
            cut(&list, Path::new(""), &[true; 7]),
            (
                vec!["a".into(), "a.".into(), "ab".into()],
                vec!["a".into(), "a-".into(), "a0".into()],
                0,
                false
            )
        );
    }

    #[test]
    fn tree_slice_range_keeps_a_cut_bound_and_counts_a_hidden_folder_once() {
        let list = Index::for_test(
            &["a/first", "a/second", "b/first", "b/second", "c"].map(Path::new),
            true,
        );
        assert_eq!(
            cut(&list, Path::new(""), &[false, false, false, true, true]),
            (vec!["b".into()], vec!["c".into()], 1, true)
        );
        assert_eq!(
            cut(&list, Path::new("b"), &[false, false, false, true, true]),
            (vec![], vec!["second".into()], 1, true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn tree_slice_range_preserves_non_utf8_name_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let paths = [b"a/\x80.txt".as_slice(), b"a/\xff.txt", b"ab/file"];
        let paths = paths.map(|path| Path::new(OsStr::from_bytes(path)));
        let list = Index::for_test(&paths, false);
        assert_eq!(
            cut(&list, Path::new("a"), &[true; 3]),
            (
                vec![],
                paths[..2]
                    .iter()
                    .map(|path| path.file_name().unwrap().into())
                    .collect(),
                0,
                false
            )
        );
    }
}

#[cfg(test)]
mod verdict_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_request_with_an_older_policy_leaves_the_pass_of_the_newer_one_running() {
        let index = Index::for_test(&[], false);
        *index.verdicts.state.lock().unwrap() = VerdictState {
            generation: Some(2),
            entries: None,
            running: true,
        };
        let answer = Arc::new(Answer::Indexed(Box::new(index)));
        let older = Arc::new(PolicySnapshot {
            policy: Policy::for_server(&crate::config::NamedFilesConfig::default()),
            answers: Mutex::default(),
            generation: 1,
        });
        let hold = Hold {
            deadline: Instant::now() + Duration::from_millis(20),
            cancelled: &|| false,
        };
        assert!(verdicts(&answer, Path::new("/"), &older, || true, hold).is_err());
        let Answer::Indexed(index) = answer.as_ref() else {
            unreachable!()
        };
        let state = index.verdicts.state.lock().unwrap();
        assert_eq!(state.generation, Some(2));
        assert!(state.running);
    }
}
