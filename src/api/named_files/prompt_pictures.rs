//! A pane publishes immutable snapshots. Only the follower opens a record
//! to find pictures, and only an open by id reads the recorded slice.
mod agy;
mod claude;
mod codex;
mod index;
mod labels;
mod matcher;
mod parsed;
mod window;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::{
    written::{Audit, Cursor, Record},
    WrittenSession,
};
use crate::api::schema::{PaneReadResult, PromptPictureMark, PromptTrailAgent};
use crate::prompt_trail;
use index::Index;
pub(super) use index::{fingerprint, Found, Source, MAX_SIZE};

const LINE_LIMIT: usize = 64 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct Pictures(Mutex<Option<Arc<Follower>>>);

impl std::fmt::Debug for Pictures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pictures").finish_non_exhaustive()
    }
}

struct Follower {
    window: window::Window,
    session: WrittenSession,
    agent: PromptTrailAgent,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    hint: Option<String>,
    cursor: Cursor,
    index: Option<Arc<Index>>,
    running: bool,
    finished: Option<Instant>,
}

impl Pictures {
    pub fn sync(&self, session: Option<&WrittenSession>) {
        let mut current = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((follower, next)) = current
            .as_ref()
            .zip(session)
            .filter(|(f, s)| f.session.same_conversation(s))
        {
            follower.update_hint(&next.0.record_path);
            return;
        }
        *current = session.and_then(|session| {
            let agent = prompt_trail::trail_agent(&session.0.agent)?;
            (agent != PromptTrailAgent::Pi).then(|| {
                Arc::new(Follower {
                    window: window::Window::default(),
                    session: session.clone(),
                    agent,
                    state: Mutex::new(State {
                        hint: session.0.record_path.clone(),
                        ..State::default()
                    }),
                })
            })
        });
    }

    fn current(&self) -> Option<Arc<Follower>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn find(&self, id: &str) -> Option<Found> {
        let follower = self.current()?;
        let index = follower
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .index
            .clone()?;
        index.find(id)
    }

    pub fn marks(&self, text: &str, read: &PaneReadResult) -> Vec<PromptPictureMark> {
        let Some(follower) = self.current() else {
            return Vec::new();
        };
        let Some(index) = follower.kick().filter(|index| !index.is_empty()) else {
            return Vec::new();
        };
        follower.window.marks(&index, text, read)
    }
}

fn lane() -> Option<&'static mpsc::Sender<Weak<Follower>>> {
    static LANE: OnceLock<mpsc::Sender<Weak<Follower>>> = OnceLock::new();
    if let Some(sender) = LANE.get() {
        return Some(sender);
    }
    let (send, receive) = mpsc::channel::<Weak<Follower>>();
    crate::thread_spawn::spawn_named("herdr-prompt-pictures", move || {
        crate::platform::lower_background_thread_priority();
        for pending in receive {
            if let Some(follower) = pending.upgrade() {
                follower.run();
            }
        }
    })
    .ok()?;
    Some(LANE.get_or_init(|| send))
}

impl Follower {
    fn update_hint(self: &Arc<Self>, hint: &Option<String>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.hint == *hint {
            return;
        }
        state.hint.clone_from(hint);
        state.finished = None;
        if state.index.is_some() && !state.running {
            state.running = lane().is_some_and(|lane| lane.send(Arc::downgrade(self)).is_ok());
        }
    }

    fn kick(self: &Arc<Self>) -> Option<Arc<Index>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.running && state.finished.is_none_or(|at| at.elapsed() >= INTERVAL) {
            state.running = lane().is_some_and(|lane| lane.send(Arc::downgrade(self)).is_ok());
        }
        state.index.clone()
    }

    fn run(self: &Arc<Self>) {
        let (mut cursor, index, hint) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                std::mem::take(&mut state.cursor),
                state.index.clone(),
                state.hint.clone(),
            )
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let home = crate::worktree::home_dir()?.canonicalize().ok()?;
            let session = &self.session.0;
            let path = prompt_trail::record_path(
                Some(&home),
                self.agent,
                session.kind,
                &session.value,
                hint.as_deref(),
            )?
            .canonicalize()
            .ok()?;
            if !path.starts_with(&home) || path.extension()? != "jsonl" {
                return None;
            }
            if index.as_ref().is_some_and(|held| *held.path != path) {
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .index = None;
            }
            let started = Instant::now();
            let mut audit = Audit::new(Some(&home));
            let mut file = Record::open(&path, &mut audit).ok()?;
            if index.as_ref().is_some_and(|held| *held.path == path) && file.unchanged(&cursor) {
                audit.finish(started);
                return index;
            }
            let mut index = match index {
                Some(index)
                    if *index.path == path && file.continues(&cursor, &mut audit).ok()? =>
                {
                    index
                }
                _ => {
                    self.state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .index = None;
                    cursor = Cursor::default();
                    Arc::new(Index::new(self.agent, path, file.identity)?)
                }
            };
            follow(file, &mut cursor, &mut audit, &mut index, || {
                Arc::strong_count(self) > 1
            })
            .ok()?;
            audit.finish(started);
            Some(index)
        }))
        .ok()
        .flatten();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if result.is_some() {
            state.cursor = cursor
        }
        state.index = result;
        state.running = state.hint != hint
            && lane().is_some_and(|lane| lane.send(Arc::downgrade(self)).is_ok());
        state.finished = Some(Instant::now());
    }
}

fn follow(
    file: Record,
    cursor: &mut Cursor,
    audit: &mut Audit,
    index: &mut Arc<Index>,
    active: impl Fn() -> bool,
) -> std::io::Result<()> {
    file.read(cursor, audit, active, LINE_LIMIT, |line, start, _| {
        let prompt = match index.agent {
            PromptTrailAgent::Claude => claude::parse_line(line, start, index.path.as_path()),
            PromptTrailAgent::Codex => codex::parse_line(line, start, index.path.as_path()),
            PromptTrailAgent::Agy => agy::parse_line(line, start, index.path.as_path()),
            PromptTrailAgent::Pi => None,
        };
        // Ignore unrelated text before touching the published snapshot.
        if let Some(prompt) = prompt.filter(|p| match index.agent {
            PromptTrailAgent::Claude | PromptTrailAgent::Codex => matcher::has_label(&p.text),
            PromptTrailAgent::Agy => p.upload_count != 0,
            PromptTrailAgent::Pi => false,
        }) {
            Arc::make_mut(index).push(prompt, line, start);
        }
    })
}

#[cfg(test)]
pub(super) mod measure;
