use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::layout::Direction;
use serde::{Deserialize, Serialize};

use crate::layout::Node;
use crate::pane::PaneState;
use crate::terminal::TerminalRuntimeRegistry;
use crate::workspace::Workspace;

/// Current snapshot format version.
pub(super) const SNAPSHOT_VERSION: u32 = 3;

/// Serializable snapshot of the entire herdr session.
#[derive(Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Format version — used to detect incompatible changes.
    #[serde(default)]
    pub version: u32,
    pub workspaces: Vec<WorkspaceSnapshot>,
    pub active: Option<usize>,
    pub selected: usize,
    #[serde(default)]
    pub sidebar_width: Option<u16>,
    #[serde(default)]
    pub sidebar_section_split: Option<f32>,
    #[serde(default)]
    pub collapsed_space_keys: std::collections::HashSet<String>,
}

#[derive(Serialize, Deserialize)]
pub struct SessionHistorySnapshot {
    /// Format version follows the matching session snapshot version.
    #[serde(default)]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_fingerprint: Option<String>,
    pub workspaces: Vec<WorkspaceHistorySnapshot>,
}

#[derive(Serialize, Deserialize)]
pub struct WorkspaceHistorySnapshot {
    pub tabs: Vec<TabHistorySnapshot>,
}

#[derive(Serialize, Deserialize)]
pub struct TabHistorySnapshot {
    pub panes: HashMap<u32, PaneHistorySnapshot>,
}

#[derive(Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub custom_name: Option<String>,
    pub identity_cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_space: Option<crate::workspace::WorktreeSpaceMembership>,
    #[serde(default)]
    pub public_pane_numbers: HashMap<u32, usize>,
    #[serde(default)]
    pub next_public_pane_number: usize,
    #[serde(default)]
    pub public_tab_numbers: Vec<usize>,
    #[serde(default)]
    pub next_public_tab_number: usize,
    pub tabs: Vec<TabSnapshot>,
    #[serde(default)]
    pub active_tab: usize,
}

#[derive(Deserialize)]
struct LegacyWorkspaceSnapshot {
    #[serde(default)]
    custom_name: Option<String>,
    layout: LayoutSnapshot,
    panes: HashMap<u32, PaneSnapshot>,
    zoomed: bool,
    #[serde(default)]
    focused: Option<u32>,
    #[serde(default)]
    root_pane: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct TabSnapshot {
    #[serde(default)]
    pub custom_name: Option<String>,
    pub layout: LayoutSnapshot,
    pub panes: HashMap<u32, PaneSnapshot>,
    pub zoomed: bool,
    #[serde(default)]
    pub focused: Option<u32>,
    #[serde(default)]
    pub root_pane: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct PaneSnapshot {
    /// Last delivered input or foreground-job change, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_or_command_at: Option<u64>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_agent_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<PaneAgentSessionSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_resume: Option<PaneAgentResumeSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_argv: Option<Vec<String>>,
    /// How the captured terminal was launched. Older snapshots infer this from argv.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_as_command: Option<bool>,
    /// Effective agent status the pane was reporting when this was captured,
    /// under the same name the socket API uses.
    ///
    /// Held as a name rather than the wire enum so a snapshot written by a
    /// build that knows a status this one does not still restores; the
    /// unreadable name is dropped instead of failing the whole session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<String>,
    /// Unix seconds at which that status began. Restored together with
    /// `agent_status` so pane ages survive a restart or a live handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status_changed_at: Option<u64>,
    /// Unix second past which this claim is no longer worth honouring,
    /// present only while the pane it came from was still waiting to be
    /// classified.
    ///
    /// The deadline travels with the claim so every reader can check it
    /// against its own clock. A manifest that takes half a minute to reach the
    /// process that reads it cannot renew a claim by being slow, and no future
    /// reader has to remember to re-check anything the writer thought it knew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status_resolve_by: Option<u64>,
    /// Legacy inheritance guard. Current writers set it for every dated claim
    /// so an older reader cannot publish a placeholder and then rewind to the
    /// captured date. Current readers use `agent_status_captured_pair_reported`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_status_saw_other: bool,
    /// The latest status date the pane had published when this was captured.
    ///
    /// Clients name a transition by its date, so the process that restores
    /// the pane dates everything after this and never hands a client a date it
    /// already holds for another status. Absent from a snapshot written before
    /// it existed, and ignored by a process that predates it: both fall back
    /// to `agent_status_changed_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status_reported_through: Option<u64>,
    /// The captured pair remained the reported pair throughout this writer's
    /// restore window. Missing in older snapshots: an unresolved legacy claim
    /// must be rebased past its published date before it can be reported.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_status_captured_pair_reported: bool,
    /// Distinguishes a deferred launch from an ordinary restore deadline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_status_resume_settling: bool,
    /// Whether the user had pinned this pane's terminal.
    ///
    /// Defaulted rather than required, so a snapshot written before the pin
    /// existed restores every pane unpinned instead of failing the session.
    #[serde(default)]
    pub pinned: bool,
    // Omitting an absent ended agent preserves legacy history fingerprints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_agent: Option<String>,
    /// Unix seconds when the agent ended. Missing legacy dates stay unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    // Keep legacy layout fingerprints stable when the pane has no starter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<crate::api::schema::PaneStartedBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_starter: Option<crate::api::schema::ClaimedPaneStarter>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_reported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starter_label: Option<String>,
    #[serde(default)]
    pub flag: Option<crate::api::schema::PaneFlag>,
    /// Latest flag date, retained even when the flag has been cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag_set_through: Option<u64>,
    /// Who wrote the label, when it was not a person. Absent from a
    /// snapshot written before provenance was kept, which restores a label
    /// that is nobody's — the same thing it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_source: Option<crate::api::schema::LabelSource>,
    /// Unix seconds at which the label was written, absent for the same
    /// reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_kept_through: Option<String>,
}

/// The socket API's name for a status, as stored in a snapshot.
pub fn agent_status_snapshot_name(status: crate::api::schema::AgentStatus) -> &'static str {
    use crate::api::schema::AgentStatus;
    match status {
        AgentStatus::Idle => "idle",
        AgentStatus::Working => "working",
        AgentStatus::Blocked => "blocked",
        AgentStatus::Done => "done",
        AgentStatus::Unknown => "unknown",
    }
}

/// Read back a name written by [`agent_status_snapshot_name`], or `None` when
/// the snapshot names a status this build does not know.
pub fn agent_status_from_snapshot_name(name: &str) -> Option<crate::api::schema::AgentStatus> {
    use crate::api::schema::AgentStatus;
    match name {
        "idle" => Some(AgentStatus::Idle),
        "working" => Some(AgentStatus::Working),
        "blocked" => Some(AgentStatus::Blocked),
        "done" => Some(AgentStatus::Done),
        "unknown" => Some(AgentStatus::Unknown),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgentResumeSnapshot {
    pub source: String,
    pub agent: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgentSessionSnapshot {
    pub source: String,
    pub agent: String,
    pub kind: crate::agent_resume::AgentSessionRefKind,
    pub value: String,
    /// The record file the harness reported for this session, when it named
    /// one its `value` does not already name.
    ///
    /// Captured so a restart or a handoff keeps reading the record the
    /// harness itself pointed at, rather than falling back to a derivation
    /// that may not find a conversation filed somewhere unusual. Absent
    /// from a snapshot written before it was kept, and from a session whose
    /// harness reported no path; a reader derives the file from `value`
    /// then, exactly as it did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_path: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct PaneHistorySnapshot {
    pub ansi: String,
    pub lines: usize,
}

/// Serializable BSP tree.
#[derive(Serialize, Deserialize)]
pub enum LayoutSnapshot {
    Pane(u32),
    Split {
        direction: DirectionSnapshot,
        ratio: f32,
        first: Box<LayoutSnapshot>,
        second: Box<LayoutSnapshot>,
    },
}

#[derive(Serialize, Deserialize)]
pub enum DirectionSnapshot {
    Horizontal,
    Vertical,
}

impl From<LegacyWorkspaceSnapshot> for WorkspaceSnapshot {
    fn from(snap: LegacyWorkspaceSnapshot) -> Self {
        let identity_cwd = legacy_identity_cwd(&snap);
        let tab = TabSnapshot {
            custom_name: None,
            layout: snap.layout,
            panes: snap.panes,
            zoomed: snap.zoomed,
            focused: snap.focused,
            root_pane: snap.root_pane,
        };

        Self {
            id: None,
            custom_name: snap.custom_name,
            identity_cwd,
            worktree_space: None,
            public_pane_numbers: HashMap::new(),
            next_public_pane_number: 0,
            public_tab_numbers: Vec::new(),
            next_public_tab_number: 0,
            tabs: vec![tab],
            active_tab: 0,
        }
    }
}

#[derive(Deserialize)]
struct RawSessionSnapshot {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    workspaces: Vec<serde_json::Value>,
    #[serde(default)]
    active: Option<usize>,
    #[serde(default)]
    selected: usize,
    #[serde(default)]
    sidebar_width: Option<u16>,
    #[serde(default)]
    sidebar_section_split: Option<f32>,
    #[serde(default)]
    collapsed_space_keys: std::collections::HashSet<String>,
}

fn migrate_snapshot(raw: RawSessionSnapshot) -> Result<SessionSnapshot, String> {
    Ok(SessionSnapshot {
        version: raw.version,
        workspaces: raw
            .workspaces
            .into_iter()
            .map(migrate_workspace)
            .collect::<Result<Vec<_>, _>>()?,
        active: raw.active,
        selected: raw.selected,
        sidebar_width: raw.sidebar_width,
        sidebar_section_split: raw.sidebar_section_split,
        collapsed_space_keys: raw.collapsed_space_keys,
    })
}

fn migrate_workspace(raw: serde_json::Value) -> Result<WorkspaceSnapshot, String> {
    if raw.get("identity_cwd").is_some() {
        return serde_json::from_value(raw).map_err(|e| e.to_string());
    }

    if raw.get("layout").is_some() {
        let legacy =
            serde_json::from_value::<LegacyWorkspaceSnapshot>(raw).map_err(|e| e.to_string())?;
        return Ok(legacy.into());
    }

    Err("workspace snapshot is neither current nor legacy format".to_string())
}

fn legacy_identity_cwd(snap: &LegacyWorkspaceSnapshot) -> PathBuf {
    let root_pane = snap
        .root_pane
        .or_else(|| first_pane_id_in_layout(&snap.layout));

    root_pane
        .and_then(|pane_id| snap.panes.get(&pane_id))
        .map(|pane| pane.cwd.clone())
        .or_else(|| {
            first_pane_id_in_layout(&snap.layout)
                .and_then(|pane_id| snap.panes.get(&pane_id))
                .map(|pane| pane.cwd.clone())
        })
        .or_else(|| {
            snap.panes
                .keys()
                .min()
                .and_then(|pane_id| snap.panes.get(pane_id))
                .map(|pane| pane.cwd.clone())
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()))
}

fn first_pane_id_in_layout(layout: &LayoutSnapshot) -> Option<u32> {
    match layout {
        LayoutSnapshot::Pane(id) => Some(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            first_pane_id_in_layout(first).or_else(|| first_pane_id_in_layout(second))
        }
    }
}

/// Capture the current app state into a serializable snapshot.
pub fn capture(
    workspaces: &[Workspace],
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &TerminalRuntimeRegistry,
    active: Option<usize>,
    selected: usize,
) -> SessionSnapshot {
    let index = |original: usize| {
        workspaces
            .get(original)
            .filter(|w| !w.is_private())
            .map(|_| {
                workspaces[..original]
                    .iter()
                    .filter(|w| !w.is_private())
                    .count()
            })
    };
    SessionSnapshot {
        version: SNAPSHOT_VERSION,
        workspaces: workspaces
            .iter()
            .filter(|w| !w.is_private())
            .map(|workspace| capture_workspace(workspace, terminals, terminal_runtimes))
            .collect(),
        active: active.and_then(index),
        selected: index(selected).unwrap_or(0),
        sidebar_width: None,
        sidebar_section_split: None,
        collapsed_space_keys: std::collections::HashSet::new(),
    }
}

pub(crate) fn capture_workspace(
    ws: &Workspace,
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> WorkspaceSnapshot {
    let tabs: Vec<_> = ws
        .tabs
        .iter()
        .map(|tab| capture_tab(tab, terminals, terminal_runtimes))
        .collect();
    let identity_cwd = tabs
        .first()
        .and_then(|tab| tab.root_pane.and_then(|id| tab.panes.get(&id)))
        .map(|pane| pane.cwd.clone())
        .unwrap_or_else(|| ws.identity_cwd.clone());
    WorkspaceSnapshot {
        id: Some(ws.id.clone()),
        custom_name: ws.custom_name.clone(),
        identity_cwd,
        worktree_space: ws.worktree_space.clone(),
        public_pane_numbers: ws
            .public_pane_numbers
            .iter()
            .map(|(pane_id, number)| (pane_id.raw(), *number))
            .collect(),
        next_public_pane_number: ws.next_public_pane_number,
        public_tab_numbers: ws.tabs.iter().map(|tab| tab.number).collect(),
        next_public_tab_number: ws.next_public_tab_number,
        tabs,
        active_tab: ws.active_tab,
    }
}

fn capture_tab(
    tab: &crate::workspace::Tab,
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> TabSnapshot {
    let mut panes = HashMap::new();
    for id in tab.panes.keys() {
        let terminal_id = tab.terminal_id(*id);
        let terminal = terminal_id.and_then(|id| terminals.get(id));
        let cwd = terminal_id
            .and_then(|id| terminal_runtimes.get(id))
            .and_then(|runtime| runtime.cwd_for_persistence())
            .or_else(|| terminal.map(|terminal| terminal.cwd.clone()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));
        let pane_state = tab.panes.get(id);
        let durable_agent_status = pane_state.map(PaneState::durable_agent_status);
        let agent_status =
            durable_agent_status.map(|claim| agent_status_snapshot_name(claim.status).to_string());
        let agent_status_changed_at = durable_agent_status.map(|claim| claim.changed_at);
        let agent_status_resolve_by = durable_agent_status.and_then(|claim| claim.resolve_by);
        let agent_status_saw_other = durable_agent_status
            .is_some_and(|claim| claim.saw_other_status || claim.captured_pair_reported);
        let agent_status_captured_pair_reported =
            durable_agent_status.is_some_and(|claim| claim.captured_pair_reported);
        let agent_status_reported_through =
            durable_agent_status.and_then(|claim| claim.reported_through);
        let label = terminal.and_then(|terminal| terminal.manual_label.clone());
        let label_source = terminal.and_then(|terminal| terminal.label_source);
        let label_at = terminal.and_then(|terminal| terminal.label_at);
        let name_kept_through = terminal.and_then(|terminal| terminal.name_kept_through.clone());
        let pinned = terminal.is_some_and(|terminal| terminal.pinned);
        let (agent_name, managed_agent_kind) = terminal
            .filter(|terminal| !terminal.managed_agent_launch_pending())
            .map(|terminal| {
                (
                    terminal.agent_name.clone(),
                    terminal
                        .managed_agent_kind()
                        .map(|agent| crate::detect::agent_label(agent).to_string()),
                )
            })
            .unwrap_or_default();
        let launch_argv = terminal.and_then(|terminal| terminal.launch_argv.clone());
        let agent_session = terminal.and_then(|terminal| {
            if let Some(authority) = terminal.hook_authority.as_ref() {
                if let Some(session_ref) = authority.session_ref.as_ref() {
                    return Some(PaneAgentSessionSnapshot {
                        source: authority.source.clone(),
                        agent: authority.agent_label.clone(),
                        kind: session_ref.kind,
                        value: session_ref.value.clone(),
                        record_path: session_ref.record_path.clone(),
                    });
                }
            }
            terminal
                .persisted_agent_session
                .as_ref()
                .map(|session| PaneAgentSessionSnapshot {
                    source: session.source.clone(),
                    agent: session.agent.clone(),
                    kind: session.session_ref.kind,
                    value: session.session_ref.value.clone(),
                    record_path: session.session_ref.record_path.clone(),
                })
        });
        let agent_resume = terminal
            .and_then(|terminal| terminal.reported_resume())
            .map(|resume| PaneAgentResumeSnapshot {
                source: resume.source.clone(),
                agent: resume.agent.clone(),
                argv: resume.argv.clone(),
            });
        panes.insert(
            id.raw(),
            PaneSnapshot {
                cwd,
                label,
                agent_name,
                managed_agent_kind,
                agent_session,
                agent_resume,
                launch_argv,
                launched_as_command: terminal.map(|terminal| terminal.launched_as_command),
                agent_status,
                agent_status_changed_at,
                agent_status_resolve_by,
                agent_status_saw_other,
                agent_status_reported_through,
                agent_status_captured_pair_reported,
                agent_status_resume_settling: durable_agent_status
                    .is_some_and(|claim| claim.resume_settling),
                pinned,
                input_or_command_at: terminal_id
                    .and_then(|id| terminal_runtimes.get(id))
                    .map(|runtime| runtime.input_or_command_at())
                    .or_else(|| terminal.map(|terminal| terminal.input_or_command_at)),
                ended_agent: terminal.and_then(|terminal| terminal.ended_agent.clone()),
                ended_at: terminal.and_then(|terminal| terminal.ended_at),
                started_by: terminal.and_then(|terminal| terminal.started_by.clone()),
                claimed_starter: terminal.and_then(|terminal| terminal.claimed_starter.clone()),
                session_reported: terminal.is_some_and(|terminal| terminal.session_reported),
                starter_label: terminal.and_then(|terminal| terminal.starter_label.clone()),
                flag: terminal.and_then(|terminal| terminal.flag.clone()),
                flag_set_through: terminal.and_then(|terminal| terminal.flag_set_through),
                label_source,
                label_at,
                name_kept_through,
            },
        );
    }
    TabSnapshot {
        custom_name: tab.custom_name.clone(),
        layout: capture_node(tab.layout.root()),
        panes,
        zoomed: tab.zoomed,
        focused: Some(tab.layout.focused().raw()),
        root_pane: Some(tab.root_pane.raw()),
    }
}

pub(super) fn layout_fingerprint(snapshot: &SessionSnapshot) -> Option<String> {
    use sha2::{Digest, Sha256};

    let mut value = serde_json::to_value(snapshot).ok()?;
    // Sets serialize as arrays; normalize their order as well as JSON object keys.
    let mut collapsed: Vec<_> = snapshot.collapsed_space_keys.iter().collect();
    collapsed.sort_unstable();
    value["collapsed_space_keys"] = serde_json::to_value(collapsed).ok()?;
    let bytes = serde_json::to_vec(&value).ok()?;
    Some(format!("{:x}", Sha256::digest(bytes)))
}

/// Capture pane screen history separately from the structural session snapshot.
pub fn capture_history(
    snapshot: &SessionSnapshot,
    workspaces: &[Workspace],
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> SessionHistorySnapshot {
    SessionHistorySnapshot {
        version: SNAPSHOT_VERSION,
        layout_fingerprint: layout_fingerprint(snapshot),
        workspaces: workspaces
            .iter()
            .filter(|w| !w.is_private())
            .map(|workspace| WorkspaceHistorySnapshot {
                tabs: workspace
                    .tabs
                    .iter()
                    .map(|tab| TabHistorySnapshot {
                        panes: capture_tab_history(tab, terminal_runtimes),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn capture_tab_history(
    tab: &crate::workspace::Tab,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> HashMap<u32, PaneHistorySnapshot> {
    let mut panes = HashMap::new();
    for (id, pane) in &tab.panes {
        if let Some(history) = capture_pane_history(Some(pane), terminal_runtimes) {
            panes.insert(id.raw(), history);
        }
    }
    panes
}

fn capture_pane_history(
    pane: Option<&crate::pane::PaneState>,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> Option<PaneHistorySnapshot> {
    let ansi = terminal_runtimes
        .get(&pane?.attached_terminal_id)?
        .snapshot_history()?;
    let lines = ansi.lines().count();
    Some(PaneHistorySnapshot { ansi, lines })
}

pub(super) fn capture_node(node: &Node) -> LayoutSnapshot {
    match node {
        Node::Pane(id) => LayoutSnapshot::Pane(id.raw()),
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => LayoutSnapshot::Split {
            direction: match direction {
                Direction::Horizontal => DirectionSnapshot::Horizontal,
                Direction::Vertical => DirectionSnapshot::Vertical,
            },
            ratio: *ratio,
            first: Box::new(capture_node(first)),
            second: Box::new(capture_node(second)),
        },
    }
}

pub(super) fn parse_snapshot(content: &str) -> Result<SessionSnapshot, String> {
    let raw = serde_json::from_str::<RawSessionSnapshot>(content).map_err(|e| e.to_string())?;
    if raw.version > SNAPSHOT_VERSION {
        return Err(format!(
            "snapshot version {} is newer than supported {}",
            raw.version, SNAPSHOT_VERSION
        ));
    }
    migrate_snapshot(raw)
}

pub(super) fn parse_history_snapshot(content: &str) -> Result<SessionHistorySnapshot, String> {
    let snapshot =
        serde_json::from_str::<SessionHistorySnapshot>(content).map_err(|e| e.to_string())?;
    if snapshot.version > SNAPSHOT_VERSION {
        return Err(format!(
            "history snapshot version {} is newer than supported {}",
            snapshot.version, SNAPSHOT_VERSION
        ));
    }
    Ok(snapshot)
}

pub(super) fn snapshot_file_version(content: &str) -> Option<u32> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }
    serde_json::from_str::<Header>(content)
        .ok()
        .map(|header| header.version)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use ratatui::layout::{Direction, Rect};

    use super::*;
    use crate::app::{AppState, Mode};
    use crate::layout::NavDirection;
    use crate::workspace::Workspace;

    #[allow(dead_code)] // The deployed serde models must read the actual new snapshot.
    mod legacy_snapshot {
        include!("../../tests/fixtures/session-snapshot-52294cb5.rs");
    }

    #[allow(dead_code)] // Verify rollback using the deployed transition implementation.
    mod legacy_state {
        include!("../../tests/fixtures/agent-status-52294cb5.rs");
    }

    #[test]
    fn legacy_readers_accept_the_marker_and_cannot_inherit_a_rewound_date() {
        use crate::api::schema::AgentStatus;
        use crate::terminal::TerminalId;
        let now = crate::pane::unix_now_secs();
        for settled in [false, true] {
            let mut workspace = Workspace::test_new("rollback");
            let root = workspace.tabs[0].root_pane;
            let terminal = workspace.terminal_id(root).unwrap().clone();
            let mut pane = PaneState::restored(terminal, AgentStatus::Working, 1_000, now);
            if settled {
                pane.resolve_agent_status_at(AgentStatus::Working, now);
            }
            assert!(!pane.durable_agent_status().saw_other_status);
            workspace.tabs[0].panes.insert(root, pane);
            let snapshot = capture(
                &[workspace],
                &HashMap::new(),
                &Default::default(),
                Some(0),
                0,
            );
            let json = serde_json::to_string(&snapshot).unwrap();
            let current: SessionSnapshot = serde_json::from_str(&json).unwrap();
            let current = current.workspaces[0].tabs[0].panes.values().next().unwrap();
            assert!(current.agent_status_captured_pair_reported);
            assert!(
                current.agent_status_saw_other,
                "rollback must disable old inheritance even for settled claims"
            );

            // Real old serde definitions: the added field is accepted and
            // disappears if that reader saves the snapshot again.
            let old: legacy_snapshot::SessionSnapshot = serde_json::from_str(&json).unwrap();
            assert!(!serde_json::to_string(&old)
                .unwrap()
                .contains("agent_status_captured_pair_reported"));
            let old = old.workspaces[0].tabs[0].panes.values().next().unwrap();
            let mut pane = legacy_state::PaneState::restored_from(
                TerminalId::alloc(),
                legacy_state::AgentStatusClaim {
                    status: agent_status_from_snapshot_name(old.agent_status.as_deref().unwrap())
                        .unwrap(),
                    changed_at: old.agent_status_changed_at.unwrap(),
                    resolve_by: old.agent_status_resolve_by,
                    saw_other_status: old.agent_status_saw_other,
                    reported_through: old.agent_status_reported_through,
                },
                now + 1,
            );
            let placeholder_date = pane.agent_status_changed_at();
            assert!(placeholder_date > current.agent_status_changed_at.unwrap());
            pane.resolve_agent_status_at(AgentStatus::Working, now + 2);
            assert!(pane.agent_status_changed_at() > placeholder_date);
        }
    }

    #[test]
    fn a_legacy_snapshot_defaults_the_captured_pair_marker_to_false() {
        let pane: PaneSnapshot = serde_json::from_str(r#"{"cwd":"/tmp","agent_status":"working","agent_status_changed_at":1000,"agent_status_resolve_by":5015,"agent_status_saw_other":true,"agent_status_reported_through":5001}"#).unwrap();
        assert!(!pane.agent_status_captured_pair_reported);
    }

    fn session_fixture(name: &str) -> &'static str {
        match name {
            "current-herdr" => {
                include_str!("../../tests/fixtures/session/current-herdr-session.json")
            }
            "current-herdr-dev" => {
                include_str!("../../tests/fixtures/session/current-herdr-dev-session.json")
            }
            "legacy-pre-tabs-v2" => {
                include_str!("../../tests/fixtures/session/legacy-pre-tabs-v2.json")
            }
            other => panic!("unknown session fixture: {other}"),
        }
    }

    fn test_session_path(name: &str) -> String {
        std::env::current_dir()
            .unwrap()
            .join(name)
            .display()
            .to_string()
    }

    fn state_with_workspaces(names: &[&str]) -> AppState {
        let mut state = AppState::test_new();
        state.workspaces = names.iter().map(|name| Workspace::test_new(name)).collect();
        state.ensure_test_terminals();
        if !state.workspaces.is_empty() {
            state.active = Some(0);
            state.selected = 0;
            state.mode = Mode::Terminal;
        }
        state
    }

    fn capture_from_state(state: &AppState) -> SessionSnapshot {
        let terminal_runtimes = TerminalRuntimeRegistry::new();
        capture_from_state_with_runtimes(state, &terminal_runtimes)
    }

    fn capture_from_state_with_runtimes(
        state: &AppState,
        terminal_runtimes: &TerminalRuntimeRegistry,
    ) -> SessionSnapshot {
        capture(
            &state.workspaces,
            &state.terminals,
            terminal_runtimes,
            state.active,
            state.selected,
        )
    }

    fn capture_history_from_state_with_runtimes(
        state: &AppState,
        terminal_runtimes: &TerminalRuntimeRegistry,
    ) -> SessionHistorySnapshot {
        let snapshot = capture_from_state_with_runtimes(state, terminal_runtimes);
        capture_history(&snapshot, &state.workspaces, terminal_runtimes)
    }

    fn root_split_ratio(tab: &TabSnapshot) -> Option<f32> {
        match &tab.layout {
            LayoutSnapshot::Split { ratio, .. } => Some(*ratio),
            LayoutSnapshot::Pane(_) => None,
        }
    }

    #[test]
    fn managed_agent_snapshot_omits_pending_and_persists_active_ownership() {
        let mut state = state_with_workspaces(&["managed-snapshot"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let now = std::time::Instant::now();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .begin_managed_agent(
                "reviewer".into(),
                crate::detect::Agent::Pi,
                now,
                std::time::Duration::ZERO,
                std::time::Duration::from_secs(1),
            );

        let pending = capture_from_state(&state);
        let pending_pane = &pending.workspaces[0].tabs[0].panes[&root.raw()];
        assert_eq!(pending_pane.agent_name, None);
        assert_eq!(pending_pane.managed_agent_kind, None);

        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_detected_state(
            Some(crate::detect::Agent::Pi),
            crate::detect::AgentState::Idle,
        );
        assert!(terminal.reconcile_managed_agent_at(now, false));
        let active = capture_from_state(&state);
        let active_pane = &active.workspaces[0].tabs[0].panes[&root.raw()];
        assert_eq!(active_pane.agent_name.as_deref(), Some("reviewer"));
        assert_eq!(active_pane.managed_agent_kind.as_deref(), Some("pi"));
    }

    #[test]
    fn ended_at_snapshot_roundtrip_preserves_the_date_and_legacy_fingerprint() {
        let mut state = state_with_workspaces(&["snapshot"]);
        let terminal = state.terminals.values_mut().next().unwrap();
        terminal.ended_agent = Some("pi".into());
        terminal.ended_at = Some(123);
        let snapshot = capture_from_state(&state);
        let mut json = serde_json::to_value(&snapshot).unwrap();
        let pane = json["workspaces"][0]["tabs"][0]["panes"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap();
        assert_eq!(pane["ended_at"], 123);
        let captured: PaneSnapshot = serde_json::from_value(pane.clone()).unwrap();
        assert_eq!(captured.ended_at, Some(123));
        pane.as_object_mut().unwrap().remove("ended_at");
        let legacy: SessionSnapshot = serde_json::from_value(json.clone()).unwrap();
        assert!(legacy.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .unwrap()
            .ended_at
            .is_none());
        assert_eq!(serde_json::to_value(&legacy).unwrap(), json);
        use sha2::{Digest, Sha256};
        assert_eq!(
            layout_fingerprint(&legacy),
            Some(format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&json).unwrap())
            ))
        );
    }

    #[test]
    fn layout_fingerprint_survives_json_round_trip() {
        let mut snapshot = parse_snapshot(include_str!(
            "../../tests/fixtures/session/current-herdr-session.json"
        ))
        .unwrap();
        snapshot.collapsed_space_keys = ["z", "a", "m"].map(String::from).into();
        let expected = layout_fingerprint(&snapshot).unwrap();
        for _ in 0..16 {
            snapshot = parse_snapshot(&serde_json::to_string(&snapshot).unwrap()).unwrap();
            assert_eq!(
                layout_fingerprint(&snapshot).as_deref(),
                Some(expected.as_str())
            );
        }
        snapshot.workspaces.swap(0, 1);
        assert_ne!(
            layout_fingerprint(&snapshot).as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn round_trip_empty_session() {
        let snap = SessionSnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![],
            active: None,
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: std::collections::HashSet::new(),
        };
        let json = serde_json::to_string(&snap).unwrap();
        let restored = parse_snapshot(&json).unwrap();
        assert!(restored.workspaces.is_empty());
        assert_eq!(restored.active, None);
        assert_eq!(restored.sidebar_width, Some(26));
        assert_eq!(restored.sidebar_section_split, Some(0.5));
    }

    #[test]
    fn agent_status_snapshot_names_match_the_socket_api_names() {
        use crate::api::schema::AgentStatus;

        for status in [
            AgentStatus::Idle,
            AgentStatus::Working,
            AgentStatus::Blocked,
            AgentStatus::Done,
            AgentStatus::Unknown,
        ] {
            let wire = serde_json::to_value(status).unwrap();
            assert_eq!(
                wire.as_str(),
                Some(agent_status_snapshot_name(status)),
                "snapshot name must not drift from the wire name"
            );
            assert_eq!(
                agent_status_from_snapshot_name(agent_status_snapshot_name(status)),
                Some(status)
            );
        }
    }

    #[test]
    fn an_unreadable_status_name_is_dropped_rather_than_guessed() {
        assert_eq!(agent_status_from_snapshot_name("supervising"), None);
    }

    #[test]
    fn a_captured_pane_carries_the_status_clock_a_handoff_has_to_preserve() {
        let mut workspace = Workspace::test_new("one");
        let root = workspace.tabs[0].root_pane;
        let terminal_id = workspace
            .pane_state(root)
            .expect("root pane exists")
            .attached_terminal_id
            .clone();
        workspace.tabs[0].panes.insert(
            root,
            PaneState::restored(
                terminal_id,
                crate::api::schema::AgentStatus::Working,
                1_700,
                crate::pane::unix_now_secs(),
            ),
        );

        let snapshot = capture(
            std::slice::from_ref(&workspace),
            &std::collections::HashMap::new(),
            &Default::default(),
            Some(0),
            0,
        );

        // Survives the write and the read, which is what a live handoff does.
        let json = serde_json::to_string(&snapshot).unwrap();
        let restored: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let pane = restored.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("captured pane");
        assert_eq!(pane.agent_status.as_deref(), Some("working"));
        assert_eq!(pane.agent_status_changed_at, Some(1_700));
    }

    #[test]
    fn a_captured_pane_carries_the_latest_date_it_published() {
        let mut workspace = Workspace::test_new("one");
        let root = workspace.tabs[0].root_pane;
        let pane = workspace.tabs[0]
            .panes
            .get_mut(&root)
            .expect("root pane exists");
        pane.backdate_agent_status_for_test(0);
        // Two moves inside one second: the second is dated a second later,
        // and the next process has to start past it.
        pane.record_agent_status_at(
            crate::api::schema::AgentStatus::Done,
            2_000,
            crate::events::StatusReading::Verdict,
        );
        pane.record_agent_status_at(
            crate::api::schema::AgentStatus::Working,
            2_000,
            crate::events::StatusReading::Verdict,
        );

        let snapshot = capture(
            std::slice::from_ref(&workspace),
            &std::collections::HashMap::new(),
            &Default::default(),
            Some(0),
            0,
        );

        let json = serde_json::to_string(&snapshot).unwrap();
        let restored: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let pane = restored.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("captured pane");
        assert_eq!(pane.agent_status_changed_at, Some(2_001));
        assert_eq!(pane.agent_status_reported_through, Some(2_001));
    }

    #[test]
    fn a_capture_racing_the_deadline_preserves_the_pair_and_its_expired_deadline() {
        let mut workspace = Workspace::test_new("one");
        let root = workspace.tabs[0].root_pane;
        let terminal_id = workspace
            .pane_state(root)
            .expect("root pane exists")
            .attached_terminal_id
            .clone();
        // A handoff started while the window was alive, reaching the capture
        // just after its deadline. The pane was never classified, so nothing
        // has closed the window yet.
        let restored_at = crate::pane::unix_now_secs() - crate::pane::RESTORE_DEADLINE_PROBE_SECS;
        let mut pane = PaneState::restored(
            terminal_id,
            crate::api::schema::AgentStatus::Working,
            1_700,
            restored_at,
        );
        assert!(pane.awaits_agent_status_resolution());
        pane.seen = true;
        workspace.tabs[0].panes.insert(root, pane);

        let snapshot = capture(
            std::slice::from_ref(&workspace),
            &std::collections::HashMap::new(),
            &Default::default(),
            Some(0),
            0,
        );

        let pane_snapshot = snapshot.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("captured pane");
        assert_eq!(
            pane_snapshot.agent_status.as_deref(),
            Some("working"),
            "capture does not publish an unobserved transition"
        );
        assert_eq!(pane_snapshot.agent_status_changed_at, Some(1_700));
        let due = pane_snapshot
            .agent_status_resolve_by
            .expect("original deadline travels");
        assert!(due < crate::pane::unix_now_secs());
        let adopted = PaneState::restored_from(
            crate::terminal::TerminalId::alloc(),
            crate::pane::AgentStatusClaim {
                status: crate::api::schema::AgentStatus::Working,
                changed_at: pane_snapshot.agent_status_changed_at.unwrap(),
                resolve_by: Some(due),
                saw_other_status: pane_snapshot.agent_status_saw_other,
                reported_through: pane_snapshot.agent_status_reported_through,
                captured_pair_reported: pane_snapshot.agent_status_captured_pair_reported,
                resume_settling: pane_snapshot.agent_status_resume_settling,
            },
            crate::pane::unix_now_secs(),
        );
        assert!(!adopted.awaits_agent_status_resolution());
        assert_eq!(
            adopted.agent_status(),
            crate::api::schema::AgentStatus::Unknown
        );
    }

    #[test]
    fn flag_snapshot_captures_the_whole_flag_and_retains_its_date_after_clear() {
        let mut state = state_with_workspaces(&["flag-capture"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_flag(Some("review".into()), Some(123))
            .unwrap();
        let expected = serde_json::to_value(&state.terminals[&terminal_id].flag).unwrap();
        let capture_pane = |state: &AppState| {
            let json = serde_json::to_value(capture_from_state(state)).unwrap();
            json["workspaces"][0]["tabs"][0]["panes"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .clone()
        };
        let captured = capture_pane(&state);
        assert_eq!(captured.get("flag"), Some(&expected));
        state.terminals.get_mut(&terminal_id).unwrap().clear_flag();
        let cleared = capture_pane(&state);
        assert_eq!(cleared.get("flag"), Some(&serde_json::Value::Null));
        assert_eq!(cleared["flag_set_through"], expected["set_at"]);
    }

    #[test]
    fn a_captured_pane_carries_the_pin_its_terminal_holds() {
        let mut state = state_with_workspaces(&["pinned-capture"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_pinned(true);

        let snapshot = capture_from_state(&state);
        let pane = snapshot.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("captured pane");
        assert!(pane.pinned, "the pin is captured with the session");

        let json = serde_json::to_value(pane).expect("serialize pane");
        let read_back: PaneSnapshot =
            serde_json::from_value(json).expect("a captured pane reads back");
        assert!(read_back.pinned);
    }

    #[test]
    fn a_captured_pane_keeps_the_prompt_covered_by_a_verdict() {
        let mut state = state_with_workspaces(&["keep-capture"]);
        let terminal = state.terminals.values_mut().next().unwrap();
        terminal.set_manual_label_from_at("beacon relay".into(), None, 1_700_000_000);
        terminal
            .keep_manual_label_through("beacon relay", "2026-10-28T01:02:03.456Z")
            .unwrap();
        let snapshot = capture_from_state(&state);
        let pane = snapshot.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .unwrap();
        let json = serde_json::to_value(pane).unwrap();
        assert_eq!(json["name_kept_through"], "2026-10-28T01:02:03.456Z");
        let restored: PaneSnapshot = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), json);
    }

    #[test]
    fn a_captured_pane_carries_whose_its_label_is_and_when_it_was_written() {
        let mut state = state_with_workspaces(&["provenance-capture"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_manual_label_from_at(
                "beacon relay".into(),
                Some(crate::api::schema::LabelSource::Editor),
                1_700_000_000,
            );

        let snapshot = capture_from_state(&state);
        let pane = snapshot.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("captured pane");
        assert_eq!(pane.label.as_deref(), Some("beacon relay"));
        assert_eq!(
            pane.label_source,
            Some(crate::api::schema::LabelSource::Editor)
        );
        assert_eq!(pane.label_at, Some(1_700_000_000));

        let json = serde_json::to_value(pane).expect("serialize pane");
        assert_eq!(json["label_source"], "editor");
        assert_eq!(json["label_at"], 1_700_000_000u64);
        let read_back: PaneSnapshot =
            serde_json::from_value(json).expect("a captured pane reads back");
        assert_eq!(
            read_back.label_source,
            Some(crate::api::schema::LabelSource::Editor)
        );
        assert_eq!(read_back.label_at, Some(1_700_000_000));

        // A name nobody in particular gave carries no source, and the keys
        // it has nothing to say with stay out of the file.
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_manual_label("beacon relay".into());
        let snapshot = capture_from_state(&state);
        let pane = snapshot.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("captured pane");
        let json = serde_json::to_value(pane).expect("serialize pane");
        assert!(json.get("label_source").is_none());
        assert!(json.get("label_at").is_some());
    }

    #[test]
    fn a_snapshot_written_before_the_pin_restores_every_pane_unpinned() {
        let json = r#"{
            "cwd": "/tmp",
            "label": "reviewer"
        }"#;

        let pane: PaneSnapshot = serde_json::from_str(json).expect("older snapshots stay readable");

        assert!(
            !pane.pinned,
            "a pane written before the pin existed restores unpinned"
        );
        assert_eq!(
            (pane.label_source, pane.label_at),
            (None, None),
            "and one written before provenance restores a name that is nobody's"
        );
    }

    #[test]
    fn a_snapshot_written_before_the_status_clock_still_restores() {
        let json = r#"{
            "cwd": "/tmp",
            "label": null
        }"#;

        let pane: PaneSnapshot = serde_json::from_str(json).expect("older snapshots stay readable");

        assert_eq!(pane.agent_status, None);
        assert_eq!(pane.agent_status_changed_at, None);
        assert_eq!(pane.agent_status_reported_through, None);
    }

    #[test]
    fn round_trip_layout_snapshot() {
        let layout = LayoutSnapshot::Split {
            direction: DirectionSnapshot::Horizontal,
            ratio: 0.6,
            first: Box::new(LayoutSnapshot::Pane(0)),
            second: Box::new(LayoutSnapshot::Split {
                direction: DirectionSnapshot::Vertical,
                ratio: 0.5,
                first: Box::new(LayoutSnapshot::Pane(1)),
                second: Box::new(LayoutSnapshot::Pane(2)),
            }),
        };
        let json = serde_json::to_string(&layout).unwrap();
        let restored: LayoutSnapshot = serde_json::from_str(&json).unwrap();

        match restored {
            LayoutSnapshot::Split { ratio, .. } => assert!((ratio - 0.6).abs() < 0.01),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn round_trip_full_workspace_snapshot() {
        let mut panes = HashMap::new();
        panes.insert(
            0,
            PaneSnapshot {
                ended_agent: None,
                ended_at: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                session_reported: false,
                starter_label: None,
                cwd: PathBuf::from("/home/can/Projects/herdr"),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                agent_resume: None,
                launch_argv: None,
                launched_as_command: None,
                agent_status: None,
                agent_status_changed_at: None,
                agent_status_resolve_by: None,
                agent_status_saw_other: false,
                agent_status_reported_through: None,
                agent_status_captured_pair_reported: true,
                agent_status_resume_settling: false,
                pinned: false,
                flag: None,
                flag_set_through: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            },
        );
        panes.insert(
            1,
            PaneSnapshot {
                ended_agent: None,
                ended_at: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                session_reported: false,
                starter_label: None,
                cwd: PathBuf::from("/home/can/Projects/website"),
                label: Some("website".into()),
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                agent_resume: None,
                launch_argv: None,
                launched_as_command: None,
                agent_status: None,
                agent_status_changed_at: None,
                agent_status_resolve_by: None,
                agent_status_saw_other: false,
                agent_status_reported_through: None,
                agent_status_captured_pair_reported: true,
                agent_status_resume_settling: false,
                pinned: false,
                flag: None,
                flag_set_through: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            },
        );

        let snap = SessionSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                id: Some("wproj".to_string()),
                custom_name: Some("pi-mono".to_string()),
                identity_cwd: PathBuf::from("/home/can/Projects/herdr"),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(0, 1), (1, 2)]),
                next_public_pane_number: 3,
                public_tab_numbers: vec![1],
                next_public_tab_number: 2,
                tabs: vec![TabSnapshot {
                    custom_name: Some("api".to_string()),
                    layout: LayoutSnapshot::Split {
                        direction: DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(0)),
                        second: Box::new(LayoutSnapshot::Pane(1)),
                    },
                    panes,
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: std::collections::HashSet::new(),
            version: SNAPSHOT_VERSION,
        };

        let json = serde_json::to_string_pretty(&snap).unwrap();
        let restored = parse_snapshot(&json).unwrap();

        assert_eq!(restored.workspaces.len(), 1);
        assert_eq!(restored.workspaces[0].id.as_deref(), Some("wproj"));
        assert_eq!(
            restored.workspaces[0].custom_name.as_deref(),
            Some("pi-mono")
        );
        assert_eq!(restored.workspaces[0].tabs.len(), 1);
        assert_eq!(restored.workspaces[0].tabs[0].panes.len(), 2);
        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&0].cwd,
            PathBuf::from("/home/can/Projects/herdr")
        );
        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&1].label.as_deref(),
            Some("website")
        );
        assert_eq!(restored.sidebar_width, Some(26));
        assert_eq!(restored.sidebar_section_split, Some(0.5));
    }

    #[test]
    fn current_session_fixture_parses() {
        let snap = parse_snapshot(session_fixture("current-herdr")).unwrap();

        assert_eq!(snap.version, 3);
        assert_eq!(snap.workspaces.len(), 2);
        assert_eq!(snap.active, Some(0));
        assert_eq!(snap.selected, 0);
        assert_eq!(snap.sidebar_width, None);
        assert_eq!(snap.sidebar_section_split, None);
        assert_eq!(snap.workspaces[0].tabs.len(), 2);
        assert_eq!(
            snap.workspaces[1].identity_cwd,
            PathBuf::from("/home/test/projects/project-b")
        );
    }

    #[test]
    fn current_dev_session_fixture_parses_additive_fields() {
        let snap = parse_snapshot(session_fixture("current-herdr-dev")).unwrap();

        assert_eq!(snap.version, 3);
        assert_eq!(snap.workspaces.len(), 2);
        assert_eq!(snap.sidebar_section_split, Some(0.4));
        assert_eq!(snap.workspaces[0].active_tab, 1);
        assert_eq!(snap.workspaces[1].tabs[0].panes.len(), 2);
    }

    #[test]
    fn old_snapshot_defaults_sidebar_fields() {
        let json = serde_json::json!({
            "version": SNAPSHOT_VERSION,
            "workspaces": [],
            "active": null,
            "selected": 0
        })
        .to_string();

        let restored = parse_snapshot(&json).unwrap();

        assert_eq!(restored.sidebar_width, None);
        assert_eq!(restored.sidebar_section_split, None);
    }

    #[test]
    fn old_pane_snapshot_with_embedded_history_is_ignored() {
        let json = serde_json::json!({
            "version": SNAPSHOT_VERSION,
            "workspaces": [{
                "id": "wtest",
                "identity_cwd": "/tmp",
                "tabs": [{
                    "layout": { "Pane": 0 },
                    "panes": {
                        "0": {
                            "cwd": "/tmp",
                            "history": {
                                "ansi": "legacy-secret",
                                "lines": 1
                            }
                        }
                    },
                    "zoomed": false,
                    "focused": 0,
                    "root_pane": 0
                }],
                "active_tab": 0
            }],
            "active": 0,
            "selected": 0
        })
        .to_string();

        let restored = parse_snapshot(&json).unwrap();

        let encoded = serde_json::to_string(&restored).unwrap();
        assert!(!encoded.contains("legacy-secret"));
        assert!(!encoded.contains("\"history\""));
    }

    #[test]
    fn legacy_workspace_snapshot_migrates_to_single_tab() {
        let snap = parse_snapshot(session_fixture("legacy-pre-tabs-v2")).unwrap();
        let ws = &snap.workspaces[0];

        assert_eq!(snap.version, 2);
        assert_eq!(snap.workspaces.len(), 1);
        assert_eq!(ws.custom_name.as_deref(), Some("legacy"));
        assert_eq!(ws.identity_cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(ws.active_tab, 0);
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].focused, Some(1));
        assert_eq!(ws.tabs[0].root_pane, Some(0));
        assert_eq!(ws.tabs[0].panes[&0].cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(ws.tabs[0].panes[&1].cwd, PathBuf::from("/tmp/herdr"));
    }

    #[test]
    fn capture_contract_tracks_workspace_order_active_and_selected() {
        let mut state = state_with_workspaces(&["a", "b", "c"]);
        state.active = Some(1);
        state.selected = 2;

        state.move_workspace(1, 0);

        let snapshot = capture_from_state(&state);
        let ids: Vec<_> = state.workspaces.iter().map(|ws| ws.id.clone()).collect();
        let captured_ids: Vec<_> = snapshot
            .workspaces
            .iter()
            .map(|ws| ws.id.clone().unwrap())
            .collect();
        assert_eq!(captured_ids, ids);
        assert_eq!(snapshot.active, state.active);
        assert_eq!(snapshot.selected, state.selected);
    }

    #[test]
    fn capture_contract_tracks_workspace_and_tab_names_and_active_tab() {
        let mut state = state_with_workspaces(&["one"]);
        state.workspaces[0].set_custom_name("renamed-workspace".into());
        let second_tab = state.workspaces[0].test_add_tab(Some("logs"));
        state.workspaces[0].switch_tab(second_tab);
        state.workspaces[0].tabs[0].set_custom_name("main".into());

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(workspace.custom_name.as_deref(), Some("renamed-workspace"));
        assert_eq!(workspace.active_tab, second_tab);
        assert_eq!(workspace.tabs[0].custom_name.as_deref(), Some("main"));
        assert_eq!(workspace.tabs[1].custom_name.as_deref(), Some("logs"));
    }

    #[test]
    fn capture_contract_tracks_workspace_closure() {
        let mut state = state_with_workspaces(&["one", "two"]);
        state.selected = 1;
        state.active = Some(1);

        state.close_selected_workspace();

        let snapshot = capture_from_state(&state);
        assert_eq!(snapshot.workspaces.len(), 1);
        assert_eq!(snapshot.workspaces[0].custom_name.as_deref(), Some("one"));
        assert_eq!(snapshot.active, Some(0));
        assert_eq!(snapshot.selected, 0);
    }

    #[test]
    fn capture_contract_omits_legacy_server_chrome_state() {
        let state = state_with_workspaces(&["one"]);

        let snapshot = capture_from_state(&state);
        assert_eq!(snapshot.sidebar_width, None);
        assert_eq!(snapshot.sidebar_section_split, None);
        assert!(snapshot.collapsed_space_keys.is_empty());
    }

    #[test]
    fn capture_contract_tracks_worktree_space_membership() {
        let mut state = state_with_workspaces(&["main"]);
        state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "herdr".into(),
            repo_root: PathBuf::from("/repo/herdr"),
            checkout_path: PathBuf::from("/repo/herdr/worktree-a"),
            is_linked_worktree: true,
        });

        let snapshot = capture_from_state(&state);

        assert_eq!(
            snapshot.workspaces[0].worktree_space,
            state.workspaces[0].worktree_space
        );
    }

    #[test]
    fn capture_contract_tracks_layout_focus_zoom_and_root_pane() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        state.workspaces[0].tabs[0].layout.focus_pane(second);
        state.toggle_zoom();

        let snapshot = capture_from_state(&state);
        let tab = &snapshot.workspaces[0].tabs[0];
        assert!(matches!(tab.layout, LayoutSnapshot::Split { .. }));
        assert_eq!(tab.focused, Some(second.raw()));
        assert_eq!(tab.root_pane, Some(root.raw()));
        assert!(tab.zoomed);
        assert_eq!(tab.panes.len(), 2);
    }

    #[test]
    fn capture_contract_tracks_focus_navigation() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        crate::ui::compute_view_with_runtime_registry(
            &mut state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            Rect::new(0, 0, 106, 20),
        );

        state.navigate_pane(NavDirection::Right);

        let snapshot = capture_from_state(&state);
        assert_eq!(snapshot.workspaces[0].tabs[0].focused, Some(second.raw()));
        assert_ne!(snapshot.workspaces[0].tabs[0].focused, Some(root.raw()));
    }

    #[test]
    fn capture_contract_tracks_resize_ratio_changes() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.workspaces[0].test_split(Direction::Horizontal);
        state.workspaces[0].layout.focus_pane(root);
        crate::ui::compute_view_with_runtime_registry(
            &mut state,
            &crate::terminal::TerminalRuntimeRegistry::new(),
            Rect::new(0, 0, 106, 20),
        );
        let before = capture_from_state(&state);

        state.resize_pane(NavDirection::Right);

        let after = capture_from_state(&state);
        let before_ratio = root_split_ratio(&before.workspaces[0].tabs[0]).unwrap();
        let after_ratio = root_split_ratio(&after.workspaces[0].tabs[0]).unwrap();
        assert_ne!(before_ratio, after_ratio);
    }

    #[test]
    fn capture_contract_tracks_tab_closure() {
        let mut state = state_with_workspaces(&["one"]);
        let second_tab = state.workspaces[0].test_add_tab(Some("logs"));
        state.switch_tab(second_tab);

        state.close_tab();

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(workspace.tabs.len(), 1);
        assert_eq!(workspace.active_tab, 0);
        assert!(workspace.tabs[0].custom_name.is_none());
    }

    #[test]
    fn capture_contract_tracks_pane_closure() {
        let mut state = state_with_workspaces(&["one"]);
        state.workspaces[0].test_split(Direction::Horizontal);

        state.close_pane();

        let snapshot = capture_from_state(&state);
        let tab = &snapshot.workspaces[0].tabs[0];
        assert_eq!(tab.panes.len(), 1);
        assert!(matches!(tab.layout, LayoutSnapshot::Pane(_)));
        assert!(!tab.zoomed);
    }

    #[test]
    fn capture_contract_tracks_public_id_counters() {
        let mut state = state_with_workspaces(&["one"]);
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        let third = state.workspaces[0].test_split(Direction::Vertical);
        let second_tab = state.workspaces[0].test_add_tab(None);

        state.workspaces[0].close_pane(second);

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(
            workspace.public_pane_numbers,
            HashMap::from([
                (state.workspaces[0].tabs[0].root_pane.raw(), 1),
                (third.raw(), 3),
                (state.workspaces[0].tabs[second_tab].root_pane.raw(), 4),
            ])
        );
        assert_eq!(workspace.next_public_pane_number, 5);
        assert_eq!(workspace.public_tab_numbers, vec![1, 2]);
        assert_eq!(workspace.next_public_tab_number, 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_prefers_live_shell_cwd_and_keeps_it_after_exit() {
        let old = std::env::current_dir().unwrap();
        let new = std::env::temp_dir().join(format!(
            "herdr-persist-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&new).unwrap();
        let new = std::fs::canonicalize(new).unwrap();
        let mut state = AppState::test_new();
        state.workspaces = vec![Workspace::test_new("cwd-source")];
        state.workspaces[0].identity_cwd = old.clone();
        state.active = Some(0);
        state.ensure_test_terminals();
        let pane_id = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].terminal_id(pane_id).unwrap().clone();
        let (events, _rx) = tokio::sync::mpsc::channel(32);
        let runtime = crate::terminal::TerminalRuntime::spawn(
            pane_id,
            24,
            80,
            old.clone(),
            0,
            Default::default(),
            None,
            crate::pane::PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::NonLogin),
            &crate::pane::PaneLaunchEnv::default(),
            events,
            std::sync::Arc::new(tokio::sync::Notify::new()),
            std::sync::Arc::new(crate::render_signal::RenderSignal::new()),
        )
        .unwrap();
        let pid = runtime.child_pid().unwrap();
        runtime
            .try_send_bytes(bytes::Bytes::from(format!(
                "cd '{}'; printf '\\033]7;file://{}\\007'; exec sleep 30\n",
                new.display(),
                old.display()
            )))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (crate::platform::process_cwd(pid).as_ref() != Some(&new)
            || runtime.cwd().as_ref() != Some(&old))
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(crate::platform::process_cwd(pid), Some(new.clone()));
        assert_eq!(
            runtime.cwd(),
            Some(old.clone()),
            "existing reported-cwd accessor is unchanged"
        );
        let mut runtimes = TerminalRuntimeRegistry::new();
        runtimes.insert(terminal_id, runtime);
        let before = capture_from_state_with_runtimes(&state, &runtimes);
        assert_eq!(
            before.workspaces[0].tabs[0]
                .panes
                .values()
                .next()
                .unwrap()
                .cwd,
            new
        );
        assert_eq!(before.workspaces[0].identity_cwd, new);
        assert_eq!(runtimes.values().next().unwrap().cwd(), Some(old.clone()));
        crate::platform::signal_processes(&[pid], crate::platform::Signal::Kill);
        let exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::platform::process_cwd(pid).is_some()
            && std::time::Instant::now() < exit_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(crate::platform::process_cwd(pid).is_none());
        let after = capture_from_state_with_runtimes(&state, &runtimes);
        assert_eq!(
            after.workspaces[0].tabs[0]
                .panes
                .values()
                .next()
                .unwrap()
                .cwd,
            new
        );
        assert_eq!(after.workspaces[0].identity_cwd, new);
        assert_eq!(runtimes.values().next().unwrap().cwd(), Some(old));
        for (_, runtime) in runtimes.drain() {
            runtime.shutdown();
        }
        std::fs::remove_dir(new).unwrap();
    }

    #[test]
    fn capture_contract_tracks_workspace_identity_and_pane_cwds() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.workspaces[0].identity_cwd = PathBuf::from("/tmp/pion");
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        state.ensure_test_terminals();
        let root_terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state.terminals.get_mut(&root_terminal_id).unwrap().cwd = PathBuf::from("/tmp/pion");
        let second_terminal_id = state.workspaces[0].tabs[0].panes[&second]
            .attached_terminal_id
            .clone();
        state.terminals.get_mut(&second_terminal_id).unwrap().cwd = PathBuf::from("/tmp/herdr");

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        let tab = &workspace.tabs[0];
        assert_eq!(workspace.identity_cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(tab.panes[&root.raw()].cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(tab.panes[&second.raw()].cwd, PathBuf::from("/tmp/herdr"));
    }

    #[tokio::test]
    async fn capture_contract_tracks_pane_history_from_runtime() {
        let state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let mut terminal_runtimes = TerminalRuntimeRegistry::new();
        terminal_runtimes.insert(
            terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                3,
                4096,
                b"alpha\r\nbeta\r\ngamma\r\n",
            ),
        );

        let snapshot = capture_from_state_with_runtimes(&state, &terminal_runtimes);
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("alpha"));
        assert!(!encoded.contains("\"history\""));

        let history_snapshot = capture_history_from_state_with_runtimes(&state, &terminal_runtimes);
        let history = &history_snapshot.workspaces[0].tabs[0].panes[&root.raw()];

        assert!(history.ansi.contains("alpha"));
        assert!(history.ansi.contains("gamma"));
        assert!(history.lines >= 3);
    }

    #[tokio::test]
    async fn capture_contract_tracks_history_for_each_pane() {
        let mut state = state_with_workspaces(&["one"]);
        let first = state.workspaces[0].tabs[0].root_pane;
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        let first_terminal_id = state.workspaces[0].tabs[0].panes[&first]
            .attached_terminal_id
            .clone();
        let second_terminal_id = state.workspaces[0].tabs[0].panes[&second]
            .attached_terminal_id
            .clone();
        let mut terminal_runtimes = TerminalRuntimeRegistry::new();
        terminal_runtimes.insert(
            first_terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                3,
                4096,
                b"first-pane-history\r\n",
            ),
        );
        terminal_runtimes.insert(
            second_terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                3,
                4096,
                b"second-pane-history\r\n",
            ),
        );

        let snapshot = capture_from_state_with_runtimes(&state, &terminal_runtimes);
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("first-pane-history"));
        assert!(!encoded.contains("second-pane-history"));

        let history_snapshot = capture_history_from_state_with_runtimes(&state, &terminal_runtimes);
        let tab = &history_snapshot.workspaces[0].tabs[0];
        let first_history = &tab.panes[&first.raw()];
        let second_history = &tab.panes[&second.raw()];

        assert!(first_history.ansi.contains("first-pane-history"));
        assert!(second_history.ansi.contains("second-pane-history"));
    }

    #[test]
    fn capture_contract_tracks_hook_authority_agent_session() {
        let mut state = state_with_workspaces(&["one"]);
        let session_path = test_session_path("pi-session.jsonl");
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_detected_state(
            Some(crate::detect::Agent::Pi),
            crate::detect::AgentState::Idle,
        );
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            session_ref: crate::agent_resume::AgentSessionRef::path(session_path.clone()).unwrap(),
        });
        terminal.set_hook_authority_with_session_ref(
            "herdr:pi".into(),
            "pi".into(),
            crate::detect::AgentState::Working,
            None,
            crate::agent_resume::AgentSessionRef::path(session_path.clone()),
            Some(20),
        );

        let snapshot = capture_from_state(&state);
        let agent_session = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_session
            .as_ref()
            .expect("agent session should be captured");

        assert_eq!(agent_session.source, "herdr:pi");
        assert_eq!(agent_session.agent, "pi");
        assert_eq!(
            agent_session.kind,
            crate::agent_resume::AgentSessionRefKind::Path
        );
        assert_eq!(agent_session.value, session_path);
    }

    /// A harness that says where it is writing has that kept with the
    /// session, so a restart reads the conversation where the harness
    /// pointed rather than where a derivation would look.
    #[test]
    fn capture_contract_keeps_the_record_path_a_harness_reported() {
        let mut state = state_with_workspaces(&["one"]);
        let record_path = test_session_path("records/beacon-relay.jsonl");
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr:claude".into(),
                agent: "claude".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id(
                    "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22",
                )
                .unwrap()
                .with_record_path(Some(record_path.clone())),
            });

        let snapshot = capture_from_state(&state);
        let agent_session = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_session
            .as_ref()
            .expect("agent session should be captured");

        assert_eq!(agent_session.value, "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22");
        assert_eq!(
            agent_session.record_path.as_deref(),
            Some(record_path.as_str())
        );

        let json = serde_json::to_value(agent_session).expect("serialize agent session");
        assert_eq!(json["record_path"], record_path);
        let read_back: PaneAgentSessionSnapshot =
            serde_json::from_value(json).expect("a captured session reads back");
        assert_eq!(read_back.record_path.as_deref(), Some(record_path.as_str()));

        // A session whose harness named no file says nothing about one.
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr:claude".into(),
                agent: "claude".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id(
                    "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22",
                )
                .unwrap(),
            });
        let snapshot = capture_from_state(&state);
        let agent_session = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_session
            .as_ref()
            .expect("agent session should be captured");
        let json = serde_json::to_value(agent_session).expect("serialize agent session");
        assert!(json.get("record_path").is_none());
    }

    #[test]
    fn capture_contract_includes_reported_agent_resume() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_hook_authority(
            "prime-agent".into(),
            "prime-agent".into(),
            crate::detect::AgentState::Idle,
            None,
            Some(1),
        );
        assert!(terminal.record_reported_resume(
            "prime-agent",
            "prime-agent",
            Some(1),
            vec!["prime-agent".into(), "--resume".into(), "a".into()],
        ));

        let snapshot = capture_from_state(&state);
        let resume = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_resume
            .as_ref()
            .expect("reported resume should be captured");

        assert_eq!(resume.source, "prime-agent");
        assert_eq!(resume.agent, "prime-agent");
        assert_eq!(resume.argv, vec!["prime-agent", "--resume", "a"]);
    }

    #[test]
    fn capture_contract_preserves_restored_agent_session() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr:opencode".into(),
                agent: "opencode".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id("opencode-session").unwrap(),
            });

        let snapshot = capture_from_state(&state);
        let agent_session = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_session
            .as_ref()
            .expect("persisted agent session should be captured");

        assert_eq!(agent_session.source, "herdr:opencode");
        assert_eq!(agent_session.agent, "opencode");
        assert_eq!(
            agent_session.kind,
            crate::agent_resume::AgentSessionRefKind::Id
        );
        assert_eq!(agent_session.value, "opencode-session");
    }

    #[test]
    fn old_unversioned_snapshot_loads_as_version_0() {
        let json = r#"{"workspaces":[],"active":null,"selected":0}"#;
        let snap = parse_snapshot(json).unwrap();
        assert_eq!(snap.version, 0);
    }

    #[test]
    fn future_version_is_rejected() {
        let json = r#"{"version":999,"workspaces":[],"active":null,"selected":0}"#;
        assert!(parse_snapshot(json).is_err());
    }

    #[test]
    fn active_tab_default_is_zero() {
        let json = r#"{"custom_name":"test","identity_cwd":"/tmp","tabs":[]}"#;
        let ws: WorkspaceSnapshot = serde_json::from_str(json).unwrap();
        assert_eq!(ws.active_tab, 0);
    }

    #[test]
    fn snapshot_parsing_preserves_missing_cwd() {
        let mut panes = HashMap::new();
        panes.insert(
            0,
            PaneSnapshot {
                ended_agent: None,
                ended_at: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                session_reported: false,
                starter_label: None,
                cwd: PathBuf::from("/tmp/this-directory-does-not-exist-for-herdr-test"),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                agent_resume: None,
                launch_argv: None,
                launched_as_command: None,
                agent_status: None,
                agent_status_changed_at: None,
                agent_status_resolve_by: None,
                agent_status_saw_other: false,
                agent_status_reported_through: None,
                agent_status_captured_pair_reported: true,
                agent_status_resume_settling: false,
                pinned: false,
                flag: None,
                flag_set_through: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            },
        );
        panes.insert(
            1,
            PaneSnapshot {
                ended_agent: None,
                ended_at: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                session_reported: false,
                starter_label: None,
                cwd: std::env::var("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| PathBuf::from("/tmp")),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                agent_resume: None,
                launch_argv: None,
                launched_as_command: None,
                agent_status: None,
                agent_status_changed_at: None,
                agent_status_resolve_by: None,
                agent_status_saw_other: false,
                agent_status_reported_through: None,
                agent_status_captured_pair_reported: true,
                agent_status_resume_settling: false,
                pinned: false,
                flag: None,
                flag_set_through: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            },
        );

        let snap = SessionSnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("test-ws".to_string()),
                custom_name: Some("fallback test".to_string()),
                identity_cwd: PathBuf::from("/tmp"),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(0)),
                        second: Box::new(LayoutSnapshot::Pane(1)),
                    },
                    panes,
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: std::collections::HashSet::new(),
        };

        let json = serde_json::to_string(&snap).unwrap();
        let restored = parse_snapshot(&json).unwrap();
        assert_eq!(restored.workspaces.len(), 1);
        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&0].cwd,
            PathBuf::from("/tmp/this-directory-does-not-exist-for-herdr-test")
        );
    }
}
