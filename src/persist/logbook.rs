//! Append-only session history, owned by the server and kept beside session.json.
//!
//! `logbook.jsonl` is never rotated or cleared by layout persistence. Each line
//! is an [`Event`]. [`read`] supplies the typed file interface.
//! Repeated reports are deduplicated by pane and
//! session key, while changes to label text or provenance remain separate events.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use serde::{Deserialize, Serialize};

pub use crate::api::schema::{DebriefOutcome, PaneCloseBy as CloseBy};

mod background;
pub(crate) use background::BackgroundWriter;
#[cfg(unix)]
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
        terminal: crate::terminal::TerminalId,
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

// Replayed and updated by the logbook worker so a terminal lookup never has
// to read the history file on the app thread.
type RecordedPanes = Arc<RwLock<HashMap<crate::terminal::TerminalId, String>>>;

pub(crate) struct Writer {
    path: PathBuf,
    sessions: HashSet<(String, SessionKey)>,
    labels: HashMap<(String, SessionKey), (Option<String>, LabelSource)>,
    parents: HashSet<(SessionKey, SessionKey)>,
    recorded_panes: RecordedPanes,
}

impl Writer {
    pub(crate) fn open(
        path: &Path,
        seed: &[Event],
        live_panes: &HashSet<String>,
        recorded_panes: RecordedPanes,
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
            sessions: HashSet::new(),
            labels: HashMap::new(),
            parents: HashSet::new(),
            recorded_panes,
        };
        let mut replayed_panes = HashMap::new();
        for_each_event(path, |event| {
            writer.remember(&event);
            if let Event::SessionReported { pane, terminal, .. } = event {
                replayed_panes.insert(terminal, pane);
            }
        })?;
        *writer
            .recorded_panes
            .write()
            .unwrap_or_else(PoisonError::into_inner) = replayed_panes;
        // A predecessor may still be writing a close after a handoff timeout.
        // The imported layout, not that delayed event, determines which pane
        // identities can retain deduplication entries in the new writer.
        writer
            .sessions
            .retain(|(pane, _)| live_panes.contains(pane));
        writer
            .labels
            .retain(|(pane, _), _| live_panes.contains(pane));
        Ok(writer)
    }

    pub(crate) fn append(&mut self, event: &Event) -> io::Result<()> {
        match event {
            Event::Parent { child, parent }
                if self.parents.contains(&(child.clone(), parent.clone())) =>
            {
                return Ok(())
            }
            Event::SessionReported { pane, key, .. }
                if self.sessions.contains(&(pane.clone(), key.clone())) =>
            {
                return Ok(())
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
            _ => {}
        }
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
        if let Event::SessionReported { pane, terminal, .. } = event {
            self.recorded_panes
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(terminal.clone(), pane.clone());
        }
        Ok(())
    }

    fn remember(&mut self, event: &Event) {
        match event {
            Event::SessionReported { pane, key, .. } => {
                self.sessions.insert((pane.clone(), key.clone()));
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
                    .retain(|(recorded_pane, _)| recorded_pane != pane);
                self.labels
                    .retain(|(recorded_pane, _), _| recorded_pane != pane);
            }
            Event::WouldClose { .. }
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
