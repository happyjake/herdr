//! Admission, cancellation and the complete allowlist of Git invocations.
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex, OnceLock, PoisonError, Weak,
};
use std::time::{Duration, Instant};

use super::super::PaneFiles;
use super::checkout::{Answer, Cache, Query, Report, Work};

const JOBS: usize = 4;
const CHECKOUTS: usize = 64;
const BUDGET: Duration = Duration::from_secs(2);
const JOB_LIMIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(2);
const WAITER_LEASE: Duration = Duration::from_secs(3);
const METADATA_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Clone, Default)]
pub(in crate::api::named_files) struct Lane {
    state: Arc<Mutex<State>>,
    resolving: Arc<AtomicUsize>,
}

#[derive(Default)]
struct State {
    running: usize,
    checkouts: HashMap<PathBuf, Checkout>,
}

#[derive(Default)]
struct Checkout {
    running: Option<Arc<Flight>>,
    waiting: VecDeque<Arc<Flight>>,
    cache: Cache,
    recent_failure: Option<(Query, Instant, Arc<Answer>)>,
    used: Option<Instant>,
}

pub(super) struct Flight {
    work: Work,
    cancelled: AtomicBool,
    result: Mutex<Option<Arc<Answer>>>,
    partial: Mutex<Option<Arc<Report>>>,
    waiters: Mutex<Vec<(Weak<PaneFiles>, Instant)>>,
    ready: Condvar,
}

impl Flight {
    fn new(work: Work) -> Self {
        let waiters = Mutex::new(vec![(work.owner.clone(), Instant::now() + WAITER_LEASE)]);
        Self {
            work,
            cancelled: AtomicBool::new(false),
            result: Mutex::default(),
            partial: Mutex::default(),
            waiters,
            ready: Condvar::new(),
        }
    }

    fn finish(&self, answer: Arc<Answer>) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
        self.ready.notify_all();
    }

    fn renew(&self, owner: &Weak<PaneFiles>) {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        waiters.retain(|(existing, until)| !existing.ptr_eq(owner) && *until > now);
        waiters.push((owner.clone(), now + WAITER_LEASE));
    }

    fn has_waiter(&self) -> bool {
        let now = Instant::now();
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(owner, until)| {
                *until > now && owner.upgrade().is_some_and(|pane| !pane.is_retired())
            })
    }

    pub(super) fn wait(&self, remaining: Duration) -> Option<Arc<Answer>> {
        let result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        self.ready
            .wait_timeout_while(result, remaining, |result| result.is_none())
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }

    pub(super) fn partial(&self) -> Option<Arc<Report>> {
        self.partial
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Lane {
    pub(super) fn resolve<T: Send + 'static>(
        &self,
        prepare: impl FnOnce() -> T + Send + 'static,
    ) -> Option<std::sync::mpsc::Receiver<T>> {
        self.resolving
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |active| {
                (active < JOBS).then_some(active + 1)
            })
            .ok()?;
        let (send, receive) = std::sync::mpsc::channel();
        let resolving = self.resolving.clone();
        let spawned = crate::thread_spawn::spawn_named("herdr-change-checkout", move || {
            let result = prepare();
            resolving.fetch_sub(1, Ordering::Release);
            let _ = send.send(result);
        });
        if spawned.is_err() {
            self.resolving.fetch_sub(1, Ordering::Release);
            return None;
        }
        Some(receive)
    }

    pub(super) fn submit(&self, work: Work) -> Option<Arc<Flight>> {
        let root = work.repo.repo_root.clone();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let full = state.running >= JOBS;
        if let Some(entry) = state.checkouts.get_mut(&root) {
            if let Some(existing) = entry
                .running
                .iter()
                .chain(&entry.waiting)
                .find(|job| !job.cancelled.load(Ordering::Acquire) && job.work.covers(&work))
            {
                existing.renew(&work.owner);
                return Some(existing.clone());
            }
            if let Some((query, until, result)) = &entry.recent_failure {
                if Instant::now() < *until && *query == work.query {
                    let flight = Arc::new(Flight::new(work));
                    flight.finish(result.clone());
                    return Some(flight);
                }
            }
            if let Some(running) = &entry.running {
                if full && !running.work.query.same_kind(&work.query) {
                    return None;
                }
                if running.work.query.same_kind(&work.query) {
                    running.cancelled.store(true, Ordering::Release);
                }
                entry.waiting.retain(|waiting| {
                    if waiting.work.query.same_kind(&work.query) {
                        waiting.finish(Arc::new(Answer::Superseded));
                        return false;
                    }
                    true
                });
                let flight = Arc::new(Flight::new(work));
                entry.waiting.push_back(flight.clone());
                return Some(flight);
            }
        }
        if state.running >= JOBS {
            return None;
        }
        if state.checkouts.len() >= CHECKOUTS && !state.checkouts.contains_key(&root) {
            let oldest = state
                .checkouts
                .iter()
                .filter(|(_, entry)| entry.running.is_none())
                .min_by_key(|(_, entry)| entry.used)
                .map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                state.checkouts.remove(&oldest);
            }
        }
        let flight = Arc::new(Flight::new(work));
        state.checkouts.entry(root.clone()).or_default().running = Some(flight.clone());
        state.running += 1;
        let lane = self.clone();
        let key = root.clone();
        if crate::thread_spawn::spawn_named("herdr-git-changes", move || lane.run(&key)).is_err() {
            state.running -= 1;
            state.checkouts.remove(&root);
            return None;
        }
        Some(flight)
    }

    fn run(&self, root: &Path) {
        loop {
            let (flight, mut cache) = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(entry) = state.checkouts.get_mut(root) else {
                    return;
                };
                let Some(flight) = entry.running.clone() else {
                    return;
                };
                (flight, std::mem::take(&mut entry.cache))
            };
            let job = Git {
                flight: &flight,
                deadline: Instant::now() + JOB_LIMIT,
                command_timed_out: AtomicBool::new(false),
            };
            let mut answer = flight.work.run(&job, &mut cache, |report| {
                *flight
                    .partial
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(report);
            });
            if flight.cancelled.load(Ordering::Acquire) {
                answer = Answer::Superseded;
            }
            let answer = Arc::new(answer);
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = state.checkouts.get_mut(root) else {
                return;
            };
            entry.cache = cache;
            entry.used = Some(Instant::now());
            if job.command_timed_out.load(Ordering::Relaxed)
                && matches!(&*answer, Answer::GitFailed(_))
            {
                entry.recent_failure = Some((
                    flight.work.query.clone(),
                    Instant::now() + Duration::from_millis(500),
                    answer.clone(),
                ));
            }
            entry.running = entry.waiting.pop_front();
            let done = entry.running.is_none();
            if done {
                state.running -= 1;
            }
            flight.finish(answer);
            if done {
                return;
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Command {
    Version,
    Verify,
    Head,
    Refs,
    OriginHead,
    Default,
    MergeBase,
    Index,
    Untracked,
    Tree,
    Renames,
    Attribute,
    Blob,
    Hash,
    Diff,
}

impl Command {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Version => &["version"],
            Self::Verify => &["rev-parse", "--is-inside-work-tree"],
            Self::Head => &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            Self::Refs => &[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                "refs/heads",
            ],
            Self::OriginHead => &[
                "symbolic-ref",
                "--quiet",
                "--no-recurse",
                "refs/remotes/origin/HEAD",
            ],
            Self::Default => &[
                "config",
                "--local",
                "--no-includes",
                "--get",
                "land.default",
            ],
            Self::MergeBase => &["merge-base"],
            Self::Index => &["ls-files", "--cached", "--stage", "--debug", "-z"],
            Self::Untracked => &["ls-files", "--others", "--exclude-standard", "-z"],
            Self::Tree => &["ls-tree", "-r", "-z"],
            Self::Renames => &[
                "diff-index",
                "--cached",
                "--name-status",
                "-z",
                "--find-renames",
                "--no-ext-diff",
                "--no-textconv",
            ],
            Self::Attribute => &["check-attr", "-z", "--stdin", "diff"],
            Self::Blob => &["cat-file", "blob"],
            Self::Hash => &["hash-object", "--stdin", "--no-filters"],
            Self::Diff => &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--text",
                "--indent-heuristic",
                "--diff-algorithm=myers",
                "-U3",
                "--",
            ],
        }
    }
}

pub(super) struct Git<'a> {
    flight: &'a Flight,
    deadline: Instant,
    command_timed_out: AtomicBool,
}

impl Git<'_> {
    fn timed_out(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub(super) fn check(&self) -> io::Result<()> {
        if self.flight.cancelled.load(Ordering::Acquire)
            || self.timed_out()
            || !self.flight.has_waiter()
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    pub(super) fn supports_piped_diff(&self, root: &Path) -> io::Result<bool> {
        if !cfg!(unix) {
            return Ok(false);
        }
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        if let Some(supported) = SUPPORTED.get() {
            return Ok(*supported);
        }
        let output = self
            .output(root, Command::Version, &[], None)?
            .ok_or(io::ErrorKind::InvalidData)?;
        let text = String::from_utf8_lossy(&output);
        let mut version = text
            .split_whitespace()
            .nth(2)
            .unwrap_or_default()
            .split('.');
        let major: u32 = version
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or_default();
        let minor: u32 = version
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or_default();
        let supported = (major, minor) >= (2, 42);
        let _ = SUPPORTED.set(supported);
        Ok(supported)
    }

    pub(super) fn output(
        &self,
        root: &Path,
        command: Command,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> io::Result<Option<Vec<u8>>> {
        self.run(root, command, args, input, None, |stdout| {
            let mut output = Vec::new();
            stdout.take(METADATA_LIMIT + 1).read_to_end(&mut output)?;
            if output.len() as u64 > METADATA_LIMIT {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(output)
        })
    }

    pub(super) fn run<T: Send>(
        &self,
        root: &Path,
        operation: Command,
        args: &[&str],
        input: Option<&[u8]>,
        second: Option<&[u8]>,
        read: impl FnOnce(ChildStdout) -> io::Result<T> + Send,
    ) -> io::Result<Option<T>> {
        self.check()?;
        let deadline = Instant::now() + BUDGET;
        let mut command = crate::noninteractive_process::command("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let mut safe = OsString::from("safe.directory=");
        safe.push(root);
        command
            .args([
                "--no-optional-locks",
                "--no-pager",
                "--literal-pathspecs",
                "-c",
            ])
            .arg(safe)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={null}"))
            .arg("-C")
            .arg(root)
            .args(operation.args())
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("LC_ALL", "C")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        if matches!(operation, Command::Diff) {
            // Both sides come from server-owned pipes. In particular, Git
            // cannot apply a checkout's filters to a worktree path.
            command.env("GIT_DIR", null);
        }
        let second_pipe = second.map(|_| io::pipe()).transpose()?;
        crate::platform::git_job::configure(
            &mut command,
            second_pipe.as_ref().map(|(read, _)| read),
        );
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let stdin = child.stdin.take();
        std::thread::scope(|scope| {
            let reader = scope.spawn(move || read(stdout));
            let stdin_writer = stdin.zip(input).map(|(mut stdin, bytes)| {
                scope.spawn(move || {
                    let _ = stdin.write_all(bytes);
                })
            });
            let second_writer = second_pipe.zip(second).map(|((read, mut write), bytes)| {
                drop(read);
                scope.spawn(move || {
                    let _ = write.write_all(bytes);
                })
            });
            let status = loop {
                if Instant::now() >= deadline {
                    self.command_timed_out.store(true, Ordering::Relaxed);
                }
                if self.command_timed_out.load(Ordering::Relaxed) || self.check().is_err() {
                    crate::platform::git_job::kill(&mut child);
                    let _ = child.wait();
                    return Err(io::ErrorKind::TimedOut.into());
                }
                // Keep the group leader unreaped until its pipes close. A
                // descendant holding one open stays subject to cancellation.
                if !reader.is_finished()
                    || stdin_writer
                        .as_ref()
                        .is_some_and(|writer| !writer.is_finished())
                    || second_writer
                        .as_ref()
                        .is_some_and(|writer| !writer.is_finished())
                {
                    std::thread::sleep(POLL);
                    continue;
                }
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => std::thread::sleep(POLL),
                    Err(error) => {
                        crate::platform::git_job::kill(&mut child);
                        let _ = child.wait();
                        return Err(error);
                    }
                }
            };
            let output = reader.join().map_err(|_| io::ErrorKind::Other)??;
            let code = status.code();
            if status.success() || (matches!(operation, Command::Diff) && code == Some(1)) {
                return Ok(Some(output));
            }
            if code == Some(1)
                && matches!(
                    operation,
                    Command::Head | Command::OriginHead | Command::Default | Command::MergeBase
                )
            {
                return Ok(None);
            }
            Err(io::ErrorKind::InvalidData.into())
        })
    }
}

pub(super) fn path_from_git(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt as _;
        Path::new(OsStr::from_bytes(bytes))
    };
    #[cfg(not(unix))]
    let path = Path::new(std::str::from_utf8(bytes).ok()?);
    if bytes.is_empty()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(path.to_path_buf())
}
