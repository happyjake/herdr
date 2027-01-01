//! Append-only session history, owned by the server and kept beside session.json.
//!
//! `logbook.jsonl` is never rotated or cleared by layout persistence. Each line
//! is an [`Event`]. [`read`] supplies the typed file interface.
//! Repeated reports are deduplicated by pane, session key, and terminal
//! generation. Label text and provenance changes remain separate events.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use serde::{Deserialize, Serialize};

use crate::terminal::TerminalId;

pub use crate::api::schema::{DebriefOutcome, PaneCloseBy as CloseBy};

mod background;
pub(crate) use background::BackgroundWriter;
#[cfg(any(unix, test))]
pub(crate) use background::DRAIN_TIMEOUT;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseDebrief {
    pub outcome: DebriefOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memories: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CloseSession {
    pub agent: String,
    pub id: String,
}

/// Resume identity without the reporting hook's source or record-file hint.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub agent: String,
    pub kind: crate::agent_resume::AgentSessionRefKind,
    pub value: String,
}

impl From<&crate::agent_resume::PersistedAgentSession> for SessionKey {
    fn from(session: &crate::agent_resume::PersistedAgentSession) -> Self {
        Self {
            agent: session.agent.clone(),
            kind: session.session_ref.kind,
            value: session.session_ref.value.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelSource {
    Editor,
    Person,
}

/// `at` is Unix time in milliseconds. A null label ends the previous label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    SessionReported {
        pane: String,
        terminal: TerminalId,
        key: SessionKey,
        cwd: PathBuf,
        /// The checkout `cwd` belongs to when it is not that checkout's own
        /// root — above all, the repository a linked worktree was added
        /// from. Kept because removing a worktree removes every trace of
        /// that link from both sides, and a directory that is gone should
        /// still be able to say where its work came from. Absent outside a
        /// repository and on lines written before it was recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
        at: u64,
    },
    PaneMoved {
        pane: String,
        terminal: TerminalId,
        at: u64,
    },
    /// A runtime changed during restore without a new agent session report.
    TerminalRestored {
        pane: String,
        terminal: TerminalId,
        key: SessionKey,
        at: u64,
    },
    /// A repeated report refreshed terminal history without new session activity.
    TerminalSeen {
        pane: String,
        terminal: TerminalId,
        at: u64,
    },
    LabelWorn {
        key: SessionKey,
        pane: String,
        label: Option<String>,
        source: LabelSource,
        at: u64,
    },
    PaneClosed {
        pane: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<CloseBy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        age_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        debrief: Option<CloseDebrief>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<CloseSession>,
        at: u64,
    },
    WouldClose {
        pane: String,
        by: CloseBy,
        reason: String,
        age_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        debrief: Option<CloseDebrief>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<CloseSession>,
        at: u64,
    },
    Parent {
        child: SessionKey,
        parent: SessionKey,
    },
    DebriefSent {
        pane: String,
        state: crate::app::auto_close::debrief::Debrief,
        at: u64,
    },
    DebriefProgress {
        pane: String,
        state: crate::app::auto_close::debrief::Debrief,
        at: u64,
    },
    DebriefOutcome {
        pane: String,
        state: crate::app::auto_close::debrief::Debrief,
        outcome: CloseDebrief,
        at: u64,
    },
}

impl Event {
    fn terminal_pane(&self) -> Option<(&TerminalId, &str)> {
        match self {
            Self::SessionReported { terminal, pane, .. }
            | Self::PaneMoved { terminal, pane, .. }
            | Self::TerminalRestored { terminal, pane, .. }
            | Self::TerminalSeen { terminal, pane, .. } => Some((terminal, pane)),
            _ => None,
        }
    }
}

pub fn path() -> PathBuf {
    crate::session::data_dir().join("logbook.jsonl")
}

/// Read complete events in file order. Missing files are empty histories.
/// Invalid lines are skipped, including a torn tail and tails subsequently
/// delimited by an append. Filesystem errors are returned to the caller.
// Kept as the typed consumer interface; the writer streams replay without collecting.
#[cfg_attr(not(test), allow(dead_code))]
pub fn read(path: &Path) -> io::Result<Vec<Event>> {
    let mut events = Vec::new();
    for_each_event(path, |event| events.push(event))?;
    Ok(events)
}

pub(crate) fn for_each_event(path: &Path, mut visit: impl FnMut(Event)) -> io::Result<()> {
    if let Some(file) = open_for_read(path)? {
        for_each_event_with_line(BufReader::new(file), |event, _| visit(event))?;
    }
    Ok(())
}

pub(crate) fn open_for_read(path: &Path) -> io::Result<Option<File>> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn for_each_event_with_line(
    reader: impl BufRead,
    mut visit: impl FnMut(Event, &[u8]),
) -> io::Result<()> {
    for (index, line) in reader.split(b'\n').enumerate() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice(&line) {
            Ok(event) => visit(event, &line),
            Err(err) => {
                tracing::warn!(line = index + 1, %err, "skipping incomplete or invalid logbook event")
            }
        }
    }
    Ok(())
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

const RECENT_TERMINAL_LIMIT: usize = 4096;

#[derive(Default)]
struct RecentPanes {
    panes: HashMap<TerminalId, (String, u64)>,
    order: BTreeMap<u64, TerminalId>,
    next_sequence: u64,
}

impl RecentPanes {
    fn pane(&self, terminal: &str) -> Option<&str> {
        self.panes.get(terminal).map(|(pane, _)| pane.as_str())
    }

    fn record(&mut self, terminal: &TerminalId, pane: &str) {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        if let Some((previous_pane, previous_sequence)) = self.panes.get_mut(terminal) {
            self.order.remove(previous_sequence);
            if previous_pane.as_str() != pane {
                pane.clone_into(previous_pane);
            }
            *previous_sequence = sequence;
        } else {
            self.panes.insert(terminal.clone(), (pane.into(), sequence));
        }
        self.order.insert(sequence, terminal.clone());
        if self.order.len() > RECENT_TERMINAL_LIMIT {
            if let Some((_, oldest)) = self.order.pop_first() {
                self.panes.remove(&oldest);
            }
        }
    }

    fn record_event(&mut self, event: &Event) {
        if let Some((terminal, pane)) = event.terminal_pane() {
            self.record(terminal, pane);
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Replay {
    #[default]
    Loading,
    Complete,
    Unavailable,
}

#[derive(Default)]
struct TerminalHistory {
    recent: RecentPanes,
    replay: Replay,
}

type RecordedPanes = Arc<RwLock<TerminalHistory>>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TerminalPaneLookup {
    Found(String),
    Missing,
    Loading,
    Unavailable,
}

pub(crate) struct Writer {
    path: PathBuf,
    sessions: HashMap<(String, SessionKey), TerminalId>,
    labels: HashMap<(String, SessionKey), (Option<String>, LabelSource)>,
    parents: HashSet<(SessionKey, SessionKey)>,
    latest_terminal: Option<(TerminalId, String)>,
}

impl Writer {
    fn open(
        path: &Path,
        seed: &[Event],
        live_panes: &HashSet<String>,
        recorded_panes: &RecordedPanes,
    ) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(io::Error::other("logbook is not a regular file")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => seed_once(path, seed)?,
            Err(err) => return Err(err),
        }
        let mut writer = Self {
            path: path.to_owned(),
            sessions: HashMap::new(),
            labels: HashMap::new(),
            parents: HashSet::new(),
            latest_terminal: None,
        };
        let mut replayed_panes = RecentPanes::default();
        for_each_event(path, |event| {
            writer.remember(&event);
            replayed_panes.record_event(&event);
        })?;
        // The initial seed supplies metadata for sessions without a logbook.
        // In an existing logbook a new runtime is only an attribution update.
        let restored: Vec<_> = seed
            .iter()
            .filter_map(|event| match event {
                Event::SessionReported {
                    pane,
                    terminal,
                    key,
                    at,
                    ..
                } if replayed_panes.pane(terminal.as_str()) != Some(pane.as_str())
                    && writer.sessions.get(&(pane.clone(), key.clone())) != Some(terminal) =>
                {
                    Some(Event::TerminalRestored {
                        pane: pane.clone(),
                        terminal: terminal.clone(),
                        key: key.clone(),
                        at: *at,
                    })
                }
                _ => None,
            })
            .collect();
        {
            let mut history = recorded_panes
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            // Reports and moves observed while replay ran are newer than the
            // file snapshot, including observations queued during an I/O failure.
            for terminal in history.recent.order.values() {
                if let Some(pane) = history.recent.pane(terminal.as_str()) {
                    replayed_panes.record(terminal, pane);
                }
            }
            history.recent = replayed_panes;
            history.replay = Replay::Complete;
        }
        // A predecessor may still be writing a close after a handoff timeout.
        // The imported layout, not that delayed event, determines which pane
        // identities can retain deduplication entries in the new writer.
        writer
            .sessions
            .retain(|(pane, _), _| live_panes.contains(pane));
        writer
            .labels
            .retain(|(pane, _), _| live_panes.contains(pane));
        for event in &restored {
            writer.append(event)?;
        }
        Ok(writer)
    }

    pub(crate) fn append(&mut self, event: &Event) -> io::Result<()> {
        let seen;
        let event = match event {
            Event::Parent { child, parent }
                if self.parents.contains(&(child.clone(), parent.clone())) =>
            {
                return Ok(())
            }
            Event::SessionReported {
                pane,
                key,
                terminal,
                at,
                ..
            } if self.sessions.get(&(pane.clone(), key.clone())) == Some(terminal) => {
                // Replay only needs another row when this terminal would move
                // to the back of the recent history order.
                if self
                    .latest_terminal
                    .as_ref()
                    .is_some_and(|(id, previous)| id == terminal && previous == pane)
                {
                    return Ok(());
                }
                seen = Event::TerminalSeen {
                    pane: pane.clone(),
                    terminal: terminal.clone(),
                    at: *at,
                };
                &seen
            }
            Event::LabelWorn {
                pane,
                key,
                label,
                source,
                ..
            } if self.labels.get(&(pane.clone(), key.clone()))
                == Some(&(label.clone(), *source)) =>
            {
                return Ok(())
            }
            _ => event,
        };
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        if !std::fs::symlink_metadata(&self.path)?.is_file() {
            return Err(io::Error::other("logbook is not a regular file"));
        }
        let mut file = File::options().read(true).append(true).open(&self.path)?;
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        file.write_all(&line)?;
        self.remember(event);
        Ok(())
    }

    fn remember(&mut self, event: &Event) {
        if let Some((terminal, pane)) = event.terminal_pane() {
            self.latest_terminal = Some((terminal.clone(), pane.to_owned()));
        }
        match event {
            Event::SessionReported {
                pane,
                key,
                terminal,
                ..
            } => {
                self.sessions
                    .insert((pane.clone(), key.clone()), terminal.clone());
            }
            Event::TerminalRestored {
                pane,
                terminal,
                key,
                ..
            } => {
                // A repeat report from the same session should stay deduped
                // after restore. An unreported session still needs its first report.
                if let Some(previous) = self.sessions.get_mut(&(pane.clone(), key.clone())) {
                    previous.clone_from(terminal);
                }
            }
            Event::LabelWorn {
                pane,
                key,
                label,
                source,
                ..
            } => {
                self.labels
                    .insert((pane.clone(), key.clone()), (label.clone(), *source));
            }
            Event::PaneClosed { pane, .. } => {
                self.sessions
                    .retain(|(recorded_pane, _), _| recorded_pane != pane);
                self.labels
                    .retain(|(recorded_pane, _), _| recorded_pane != pane);
            }
            Event::PaneMoved { .. }
            | Event::TerminalSeen { .. }
            | Event::WouldClose { .. }
            | Event::DebriefSent { .. }
            | Event::DebriefProgress { .. }
            | Event::DebriefOutcome { .. } => {}
            Event::Parent { child, parent } => {
                self.parents.insert((child.clone(), parent.clone()));
            }
        }
    }
}

/// Publish a fully written seed, even an empty one, as the initialization marker.
/// A crash before publication leaves only a temporary file; a competing opener
/// cannot replace a logbook that has already been published.
fn seed_once(path: &Path, seed: &[Event]) -> io::Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pending = path.with_extension(format!("{}-{stamp}.pending", std::process::id()));
    let mut file = crate::platform::create_config_temporary(&pending, true)?;
    let result = (|| {
        for event in seed {
            serde_json::to_writer(&mut file, event)?;
            file.write_all(b"\n")?;
        }
        file.sync_all()?;
        drop(file);
        match std::fs::hard_link(&pending, path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    crate::platform::sync_parent_directory(parent)?;
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err),
        }
    })();
    let _ = std::fs::remove_file(pending);
    result
}

#[cfg(test)]
mod terminal_history_tests {
    use super::*;

    struct TestLogbook(PathBuf);

    impl Drop for TestLogbook {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn terminal_history_evicts_old_terminals_and_keeps_recent_moves() {
        let mut recent = RecentPanes::default();
        let oldest = TerminalId::alloc();
        let moved = TerminalId::alloc();
        recent.record(&oldest, "w1:p1");
        recent.record(&moved, "w1:p2");
        for _ in 2..RECENT_TERMINAL_LIMIT {
            recent.record(&TerminalId::alloc(), "w1:p3");
        }
        recent.record(&moved, "w2:p1");
        let newest = TerminalId::alloc();
        recent.record(&newest, "w1:p4");
        assert_eq!(recent.panes.len(), RECENT_TERMINAL_LIMIT);
        assert_eq!(recent.order.len(), RECENT_TERMINAL_LIMIT);
        assert_eq!(recent.pane(oldest.as_str()), None);
        assert_eq!(recent.pane(moved.as_str()), Some("w2:p1"));
        assert_eq!(recent.pane(newest.as_str()), Some("w1:p4"));
    }

    #[test]
    fn terminal_history_refreshes_a_session_report_in_the_same_pane() {
        let mut recent = RecentPanes::default();
        let terminal = TerminalId::alloc();
        let report = |value: &str| Event::SessionReported {
            pane: "w1:p1".into(),
            terminal: terminal.clone(),
            key: SessionKey {
                agent: "claude".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: value.into(),
            },
            cwd: "/".into(),
            project: None,
            at: 1000,
        };
        recent.record_event(&report("first"));
        let next_oldest = TerminalId::alloc();
        recent.record(&next_oldest, "w1:p2");
        for _ in 2..RECENT_TERMINAL_LIMIT {
            recent.record(&TerminalId::alloc(), "w1:p3");
        }
        recent.record_event(&report("second"));
        let replacement = TerminalId::alloc();
        recent.record(&replacement, "w1:p1");
        assert_eq!(recent.panes.len(), RECENT_TERMINAL_LIMIT);
        assert_eq!(recent.order.len(), RECENT_TERMINAL_LIMIT);
        assert_eq!(recent.pane(next_oldest.as_str()), None);
        assert_eq!(recent.pane(terminal.as_str()), Some("w1:p1"));
        assert_eq!(recent.pane(replacement.as_str()), Some("w1:p1"));
    }

    #[test]
    fn terminal_history_replays_same_session_recency_after_writer_replacement() {
        use std::time::Duration;

        let temp = TestLogbook(std::env::temp_dir().join(TerminalId::alloc().as_str()));
        let path = temp.0.join("logbook.jsonl");
        let live = HashSet::from(["w1:p1".to_owned()]);
        let original = TerminalId::alloc();
        let replacement = TerminalId::alloc();
        let report = |terminal: &TerminalId, at| Event::SessionReported {
            pane: "w1:p1".into(),
            terminal: terminal.clone(),
            key: SessionKey {
                agent: "claude".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: "same-session".into(),
            },
            cwd: "/".into(),
            project: None,
            at,
        };
        let first_report = report(&original, 1000);
        let next_oldest = TerminalId::alloc();
        let mut seed = vec![first_report.clone()];
        seed.extend(
            std::iter::once(next_oldest.clone())
                .chain((2..RECENT_TERMINAL_LIMIT).map(|_| TerminalId::alloc()))
                .map(|terminal| Event::PaneMoved {
                    pane: "w2:p1".into(),
                    terminal,
                    at: 2000,
                }),
        );
        let timeout = Duration::from_secs(5);
        let predecessor = BackgroundWriter::start(path.clone(), seed, live.clone()).unwrap();
        assert!(predecessor.drain_timeout(timeout));
        predecessor.append(vec![report(&original, 3000), report(&original, 3001)]);
        assert!(predecessor.drain_timeout(timeout));
        drop(predecessor);

        let successor =
            BackgroundWriter::start(path.clone(), vec![report(&replacement, 4000)], live).unwrap();
        assert!(successor.drain_timeout(timeout));
        for terminal in [&original, &replacement] {
            assert_eq!(
                successor.pane_for_terminal(terminal.as_str()),
                TerminalPaneLookup::Found("w1:p1".into())
            );
        }
        assert_eq!(
            successor.pane_for_terminal(next_oldest.as_str()),
            TerminalPaneLookup::Missing
        );
        let original_events: Vec<_> = read(&path)
            .unwrap()
            .into_iter()
            .filter(|event| {
                event
                    .terminal_pane()
                    .is_some_and(|(terminal, _)| terminal == &original)
            })
            .collect();
        assert_eq!(
            original_events,
            [
                first_report,
                Event::TerminalSeen {
                    pane: "w1:p1".into(),
                    terminal: original,
                    at: 3000,
                }
            ]
        );
    }
}
