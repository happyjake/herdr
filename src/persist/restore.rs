use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use ratatui::layout::Direction;
use tokio::sync::{mpsc, Notify};
use tracing::{error, warn};

use crate::api::private_panes::PrivatePane;
use crate::detect::AgentState;
use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::{PaneLaunchEnv, PaneState};
use crate::render_signal::RenderSignal;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use crate::workspace::Workspace;

use super::snapshot::{
    PaneAgentResumeSnapshot, PaneAgentSessionSnapshot, PaneHistorySnapshot, TabHistorySnapshot,
    WorkspaceHistorySnapshot,
};
use super::{
    DirectionSnapshot, LayoutSnapshot, SessionHistorySnapshot, SessionSnapshot, TabSnapshot,
    WorkspaceSnapshot,
};

struct AgentRestoreState<'a> {
    enabled: bool,
    resumed_sessions: &'a mut HashSet<String>,
}

struct PaneRestoreStartup<'a> {
    restore_plan: Option<crate::agent_resume::AgentResumePlan>,
    initial_history_ansi: Option<&'a str>,
    duplicate_agent_session: bool,
    reserved_agent_session: Option<String>,
}

struct RestoreRuntimeContext<'a> {
    private: Option<PrivatePane>,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'a>,
    resume_agents_on_restore: bool,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
}

type RestoredSession = (
    Vec<Workspace>,
    HashMap<TerminalId, TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoredWorkspace = (
    Workspace,
    Vec<TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoredTab = (
    crate::workspace::Tab,
    Vec<TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
    HashMap<PaneId, u32>,
);
type RestoreFailures<T> = (T, usize);

/// Restore workspaces from a snapshot. Each pane gets a fresh shell in its saved cwd.
pub fn restore(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    default_shell: &str,
    shell_mode: crate::config::ShellModeConfig,
    resume_agents_on_restore: bool,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoredSession {
    let mut imported_panes = HashMap::new();
    restore_with_imports(
        snapshot,
        history,
        rows,
        cols,
        scrollback_limit_bytes,
        crate::pane::PaneShellConfig::new(default_shell, shell_mode),
        resume_agents_on_restore,
        &mut imported_panes,
        events,
        render_notify,
        render_dirty,
    )
}

#[cfg(unix)]
pub fn restore_handoff(
    snapshot: &SessionSnapshot,
    private_panes: &crate::server::handoff::PrivatePanes,
    scrollback_limit_bytes: usize,
    default_shell: &str,
    shell_mode: crate::config::ShellModeConfig,
    imports: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> std::io::Result<RestoredSession> {
    use std::io::ErrorKind::InvalidData;

    let mut privacy = HashMap::new();
    for (id, (rig, instance, _, _)) in private_panes {
        let workspace = snapshot
            .workspaces
            .iter()
            .find(|ws| ws.id.as_ref() == Some(id))
            .ok_or(InvalidData)?;
        let [tab] = workspace.tabs.as_slice() else {
            return Err(InvalidData.into());
        };
        let LayoutSnapshot::Pane(pane) = tab.layout else {
            return Err(InvalidData.into());
        };
        if tab.panes.len() != 1 || !tab.panes.contains_key(&pane) {
            return Err(InvalidData.into());
        }
        imports.get_mut(&pane).ok_or(InvalidData)?.state.private = true;
        privacy.insert(id.as_str(), PrivatePane::new(rig.clone(), instance));
    }
    let (restored, failed_imports) = restore_with_imports_and_failures(
        snapshot,
        Some(&privacy),
        None,
        (24, 80),
        scrollback_limit_bytes,
        crate::pane::PaneShellConfig::new(default_shell, shell_mode),
        true,
        imports,
        events,
        render_notify,
        render_dirty,
    );
    if failed_imports > 0 {
        return Err(std::io::Error::other(format!(
            "handoff failed to restore {failed_imports} imported pane runtime(s)"
        )));
    }
    if !imports.is_empty() {
        return Err(std::io::Error::other(format!(
            "handoff import did not consume {} pane runtime(s)",
            imports.len()
        )));
    }
    Ok(restored)
}

#[cfg(unix)]
pub fn handoff_pane_aliases(
    snapshot: &SessionSnapshot,
    workspaces: &[Workspace],
) -> HashMap<u32, PaneId> {
    let mut aliases = HashMap::new();
    for (ws_snap, workspace) in snapshot.workspaces.iter().zip(workspaces) {
        for (tab_snap, tab) in ws_snap.tabs.iter().zip(&workspace.tabs) {
            let old_ids = collect_snapshot_pane_ids(&tab_snap.layout);
            let new_ids = tab.layout.pane_ids();
            for (old_id, new_id) in old_ids.into_iter().zip(new_ids) {
                if old_id != new_id.raw() {
                    aliases.insert(old_id, new_id);
                }
            }
        }
    }
    aliases
}

#[cfg(unix)]
fn collect_snapshot_pane_ids(node: &LayoutSnapshot) -> Vec<u32> {
    let mut ids = Vec::new();
    collect_snapshot_ids_inner(node, &mut ids);
    ids
}

#[cfg(unix)]
fn collect_snapshot_ids_inner(node: &LayoutSnapshot, ids: &mut Vec<u32>) {
    match node {
        LayoutSnapshot::Pane(id) => ids.push(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            collect_snapshot_ids_inner(first, ids);
            collect_snapshot_ids_inner(second, ids);
        }
    }
}

fn migrated_public_pane_numbers_by_old_raw(
    snap: &WorkspaceSnapshot,
    next_public_pane_number: &mut usize,
) -> HashMap<u32, usize> {
    let mut public_numbers = snap.public_pane_numbers.clone();
    for tab in &snap.tabs {
        let mut pane_ids = Vec::new();
        collect_layout_snapshot_pane_ids(&tab.layout, &mut pane_ids);
        for old_raw in pane_ids {
            public_numbers.entry(old_raw).or_insert_with(|| {
                let number = *next_public_pane_number;
                *next_public_pane_number += 1;
                number
            });
        }
    }
    public_numbers
}

fn collect_layout_snapshot_pane_ids(node: &LayoutSnapshot, ids: &mut Vec<u32>) {
    match node {
        LayoutSnapshot::Pane(id) => ids.push(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            collect_layout_snapshot_pane_ids(first, ids);
            collect_layout_snapshot_pane_ids(second, ids);
        }
    }
}

fn restore_with_imports(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    resume_agents_on_restore: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoredSession {
    restore_with_imports_and_failures(
        snapshot,
        None,
        history,
        (rows, cols),
        scrollback_limit_bytes,
        shell_config,
        resume_agents_on_restore,
        imported_panes,
        events,
        render_notify,
        render_dirty,
    )
    .0
}

fn restore_with_imports_and_failures(
    snapshot: &SessionSnapshot,
    private_panes: Option<&HashMap<&str, PrivatePane>>,
    history: Option<&SessionHistorySnapshot>,
    (rows, cols): (u16, u16),
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    resume_agents_on_restore: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoreFailures<RestoredSession> {
    let history = history.filter(|history| {
        let matches = history.layout_fingerprint.is_some()
            && history.layout_fingerprint == super::snapshot::layout_fingerprint(snapshot);
        if !matches {
            tracing::warn!("Ignoring pane history without a matching session layout");
        }
        matches
    });
    // Legacy entries can need a new ID before later entries have been restored.
    super::workspace_ids::reserve_workspace_ids(
        snapshot.workspaces.iter().filter_map(|ws| ws.id.as_deref()),
    );
    let mut workspaces = Vec::new();
    let mut terminals = HashMap::new();
    let mut terminal_runtimes = HashMap::new();
    let mut resumed_agent_sessions = HashSet::new();
    let mut failed_imports = 0;
    for (idx, ws_snap) in snapshot.workspaces.iter().enumerate() {
        let runtime_context = RestoreRuntimeContext {
            private: ws_snap
                .id
                .as_deref()
                .and_then(|id| private_panes?.get(id).cloned()),
            scrollback_limit_bytes,
            shell_config,
            resume_agents_on_restore,
            events: events.clone(),
            render_notify: render_notify.clone(),
            render_dirty: render_dirty.clone(),
        };
        let (restored, workspace_failed_imports) = restore_workspace(
            ws_snap,
            history.and_then(|history| history.workspaces.get(idx)),
            rows,
            cols,
            &runtime_context,
            &mut resumed_agent_sessions,
            imported_panes,
        );
        failed_imports += workspace_failed_imports;
        if let Some((workspace, restored_terminals, restored_runtimes)) = restored {
            for terminal in restored_terminals {
                terminals.insert(terminal.id.clone(), terminal);
            }
            terminal_runtimes.extend(restored_runtimes);
            workspaces.push(workspace);
        }
    }
    ((workspaces, terminals, terminal_runtimes), failed_imports)
}

fn restore_workspace(
    snap: &WorkspaceSnapshot,
    history: Option<&WorkspaceHistorySnapshot>,
    rows: u16,
    cols: u16,
    runtime_context: &RestoreRuntimeContext<'_>,
    resumed_agent_sessions: &mut HashSet<String>,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
) -> RestoreFailures<Option<RestoredWorkspace>> {
    let mut tabs = Vec::new();
    let mut terminals = Vec::new();
    let mut terminal_runtimes = HashMap::new();
    let workspace_id = snap
        .id
        .clone()
        .unwrap_or_else(crate::workspace::generate_workspace_id);
    let mut next_public_pane_number = snap
        .public_pane_numbers
        .values()
        .copied()
        .max()
        .and_then(|max| max.checked_add(1))
        .unwrap_or(1)
        .max(snap.next_public_pane_number);
    let public_pane_numbers_by_old_raw =
        migrated_public_pane_numbers_by_old_raw(snap, &mut next_public_pane_number);
    let public_pane_ids_by_old_raw: HashMap<u32, String> = public_pane_numbers_by_old_raw
        .iter()
        .map(|(old_raw, public_number)| {
            (
                *old_raw,
                format!(
                    "{}:p{}",
                    workspace_id,
                    crate::workspace::encode_public_number(*public_number)
                ),
            )
        })
        .collect();
    let mut public_pane_numbers = HashMap::new();
    let mut next_public_tab_number = snap
        .public_tab_numbers
        .iter()
        .copied()
        .max()
        .and_then(|max| max.checked_add(1))
        .unwrap_or(1)
        .max(snap.next_public_tab_number);
    let mut failed_imports = 0;

    for (idx, tab_snap) in snap.tabs.iter().enumerate() {
        let tab_number = snap.public_tab_numbers.get(idx).copied().unwrap_or(idx + 1);
        let (restored_tab, tab_failed_imports) = restore_tab(
            tab_snap,
            history.and_then(|history| history.tabs.get(idx)),
            tab_number,
            &workspace_id,
            rows,
            cols,
            runtime_context,
            resumed_agent_sessions,
            imported_panes,
            &public_pane_ids_by_old_raw,
        );
        failed_imports += tab_failed_imports;
        let Some((mut tab, restored_terminals, restored_runtimes, reverse_id_map)) = restored_tab
        else {
            continue;
        };
        if let Some(public_tab_number) = snap.public_tab_numbers.get(idx).copied() {
            tab.number = public_tab_number;
        }
        next_public_tab_number = next_public_tab_number.max(tab.number + 1);
        for pane_id in tab.layout.pane_ids() {
            let public_number = public_pane_numbers_by_old_raw
                .get(
                    &reverse_id_map
                        .get(&pane_id)
                        .copied()
                        .unwrap_or(pane_id.raw()),
                )
                .copied()
                .unwrap_or_else(|| {
                    let number = next_public_pane_number;
                    next_public_pane_number += 1;
                    number
                });
            public_pane_numbers.insert(pane_id, public_number);
            next_public_pane_number = next_public_pane_number.max(public_number + 1);
        }
        terminals.extend(restored_terminals);
        terminal_runtimes.extend(restored_runtimes);
        tabs.push(tab);
    }

    if tabs.is_empty() {
        return (None, failed_imports);
    }

    (
        Some(Workspace {
            id: workspace_id,
            private: runtime_context.private.clone(),
            custom_name: snap.custom_name.clone(),
            identity_cwd: snap.identity_cwd.clone(),
            cached_identity_cwd: snap.identity_cwd.clone(),
            // Repository metadata is optional and may block on unavailable
            // storage. The app refreshes it after restoring the session.
            cached_auto_label: crate::workspace::fallback_label_from_cwd(&snap.identity_cwd),
            cached_git_status_key: snap.identity_cwd.clone(),
            cached_git_branch: None,
            cached_git_ahead_behind: None,
            cached_git_space: None,
            worktree_space: snap.worktree_space.clone(),
            metadata_tokens: crate::metadata_tokens::MetadataTokens::default(),
            metadata_token_sequences: HashMap::new(),
            public_pane_numbers,
            next_public_pane_number,
            next_public_tab_number,
            active_tab: snap.active_tab.min(tabs.len().saturating_sub(1)),
            tabs,
            #[cfg(test)]
            test_runtimes: HashMap::new(),
        })
        .map(|workspace| (workspace, terminals, terminal_runtimes)),
        failed_imports,
    )
}

/// An ended pane's end date as restored. A pane that ended before the date was
/// persisted has none saved; the restore time stands in for it, the latest the
/// agent can have left, so the ended clock never starts before the truth.
fn restored_ended_at(ended_agent: Option<&String>, saved: Option<u64>) -> Option<u64> {
    ended_agent.map(|_| saved.unwrap_or_else(crate::pane::unix_now_secs))
}

fn unavailable_restored_terminal(
    pane: Option<&super::snapshot::PaneSnapshot>,
    cwd: PathBuf,
    reason: String,
) -> TerminalState {
    warn!(cwd = %cwd.display(), reason = %reason, "preserving unavailable restored pane");
    let mut terminal = TerminalState::new(TerminalId::alloc(), cwd);
    if let Some(pane) = pane {
        terminal.manual_label = pane.label.clone();
        terminal.name_kept_through = pane
            .name_kept_through
            .clone()
            .filter(|_| terminal.manual_label.is_some());
        terminal.restore_flag(pane.flag.clone(), pane.flag_set_through);
        terminal.ended_agent = pane.ended_agent.clone();
        terminal.ended_at = restored_ended_at(terminal.ended_agent.as_ref(), pane.ended_at);
        terminal.input_or_command_at = pane
            .input_or_command_at
            .unwrap_or(terminal.input_or_command_at);
        terminal.started_by = pane.started_by.clone();
        terminal.claimed_starter = pane.claimed_starter.clone();
        terminal.session_reported = pane.session_reported;
        terminal.starter_label = pane.starter_label.clone();
        terminal.restore_launch(pane.launch_argv.clone(), pane.launched_as_command);
        if let Some(session) = restored_terminal_agent_session(pane.agent_session.as_ref(), false) {
            terminal.set_persisted_agent_session(session);
        }
        if let Some(resume) = saved_reported_resume(pane) {
            terminal.restore_reported_resume(reported_resume_from_snapshot(resume));
        }
        match (
            pane.agent_name.as_ref(),
            pane.managed_agent_kind
                .as_deref()
                .and_then(crate::detect::parse_canonical_agent_label),
        ) {
            (Some(name), Some(agent)) => terminal.restore_managed_agent(name.clone(), agent),
            (Some(name), None) => terminal.set_agent_name(name.clone()),
            _ => {}
        }
    }
    terminal.fail_restore(reason, pane.and_then(|pane| pane.ended_at));
    terminal
}

pub(crate) fn restored_worktree_space_membership(
    space: Option<crate::workspace::WorktreeSpaceMembership>,
) -> Option<crate::workspace::WorktreeSpaceMembership> {
    space.filter(|space| {
        crate::workspace::git_space_metadata(&space.checkout_path).is_none_or(|current| {
            // Discovery may find an ancestor repo, or fall back to a per-worktree
            // Git directory without objects when common-directory metadata is unreadable.
            current.checkout_key
                != crate::worktree::canonical_or_original(&space.checkout_path)
                    .display()
                    .to_string()
                || current.key == space.key
                || !std::path::Path::new(&current.key).join("objects").is_dir()
        })
    })
}

fn restore_tab(
    snap: &TabSnapshot,
    history: Option<&TabHistorySnapshot>,
    number: usize,
    workspace_id: &str,
    rows: u16,
    cols: u16,
    runtime_context: &RestoreRuntimeContext<'_>,
    resumed_agent_sessions: &mut HashSet<String>,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    public_pane_ids_by_old_raw: &HashMap<u32, String>,
) -> RestoreFailures<Option<RestoredTab>> {
    let (node, id_map) = restore_node_remapped(&snap.layout);
    let reverse_id_map: HashMap<PaneId, u32> = id_map
        .iter()
        .map(|(&old_id, &new_id)| (new_id, old_id))
        .collect();
    let pane_ids = collect_pane_ids(&node);

    let mut panes = HashMap::new();
    let mut terminals = Vec::new();
    let mut terminal_runtimes = HashMap::new();
    let mut failed_imports = 0;
    for id in &pane_ids {
        let old_id = reverse_id_map.get(id);
        let saved_pane = old_id.and_then(|old_id| snap.panes.get(old_id));
        let saved_cwd = saved_pane
            .map(|p| p.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));

        let cwd = saved_cwd;
        let has_import = old_id.is_some_and(|old_id| imported_panes.contains_key(old_id));
        if !has_import && !cwd.is_dir() {
            let terminal = unavailable_restored_terminal(
                saved_pane,
                cwd,
                "Saved directory is unavailable. Restore the directory and restart this session."
                    .into(),
            );
            panes.insert(*id, PaneState::new(terminal.id.clone()));
            terminals.push(terminal);
            continue;
        }

        let saved_label = saved_pane.and_then(|p| p.label.clone());
        // A snapshot written before provenance was kept leaves both absent,
        // and the label restores as nobody's and undated.
        let saved_label_source = saved_pane.and_then(|p| p.label_source);
        let saved_label_at = saved_pane.and_then(|p| p.label_at);
        // A snapshot written before the pin existed leaves this absent, and the
        // pane restores unpinned.
        let saved_pinned = saved_pane.is_some_and(|p| p.pinned);
        let saved_flag = saved_pane.and_then(|p| p.flag.clone());
        let saved_flag_set_through = saved_pane.and_then(|p| p.flag_set_through);
        let saved_agent_name = saved_pane.and_then(|p| p.agent_name.clone());
        let saved_managed_agent = saved_pane
            .and_then(|pane| pane.managed_agent_kind.as_deref())
            .and_then(crate::detect::parse_canonical_agent_label);
        // Restores the pane's age along with the pane. A snapshot written
        // before this field existed leaves it absent, and the pane falls back
        // to dating itself to the restore, as it always did.
        // Read the claim; do not judge it. Whether it is still worth honouring
        // is decided where it is adopted, against the clock at that moment,
        // because a pane's terminal is spawned or imported between here and
        // there and a claim can die in that interval.
        let saved_agent_status_claim = saved_pane.and_then(|p| {
            let status =
                super::snapshot::agent_status_from_snapshot_name(p.agent_status.as_ref()?)?;
            Some(crate::pane::AgentStatusClaim {
                status,
                changed_at: p.agent_status_changed_at?,
                resolve_by: p.agent_status_resolve_by,
                saw_other_status: p.agent_status_saw_other,
                reported_through: p.agent_status_reported_through,
                captured_pair_reported: p.agent_status_captured_pair_reported,
                resume_settling: p.agent_status_resume_settling,
            })
        });
        // A deferred launch can still be settling before its agent has
        // ever been identified. restored_from checks the carried deadline.
        let awaits_agent_resolution = saved_agent_status_claim.is_some_and(|claim| {
            claim.status != crate::api::schema::AgentStatus::Unknown || claim.resume_settling
        });
        // Build the observed live status alongside the reported captured pair.
        // A resume pre-seed is provisional and must not become an API transition.
        let restored_pane_state = |terminal: &TerminalState, imported: bool, claim| {
            let now_unix = crate::pane::unix_now_secs();
            let mut pane = match claim {
                Some(claim) => PaneState::restored_from(terminal.id.clone(), claim, now_unix),
                None => PaneState::new_at(terminal.id.clone(), now_unix),
            };
            pane.private_pane = runtime_context.private.clone();
            // A completion nobody had looked at is still unread after a
            // restart or a handoff: neither is a client viewing the pane. This
            // reads the saved claim rather than the adopted one, because a
            // claim whose deadline passed is a verdict about time, and nobody
            // having seen the pane is not. Only the agent that completed can
            // still be unread: a pane handed over live, or one whose agent is
            // queued for resume, even before its label is recognised. A plain shell
            // has nothing left to read.
            let still_holds_the_agent = imported
                || terminal.state == AgentState::Idle
                || terminal.pending_agent_resume_plan.is_some();
            pane.seen = !still_holds_the_agent
                || saved_agent_status_claim
                    .is_none_or(|claim| claim.status != crate::api::schema::AgentStatus::Done);
            let restored_status =
                crate::app::api_helpers::pane_agent_status(terminal.state, pane.seen);
            if awaits_agent_resolution {
                // A starting placeholder updates the observation while the
                // captured pair waits for classification or its deadline.
                pane.record_agent_status_at(
                    restored_status,
                    now_unix,
                    crate::events::StatusReading::Provisional,
                );
            } else {
                pane.resolve_agent_status_at(restored_status, now_unix);
            }
            pane
        };
        let saved_agent_session = saved_pane.and_then(|p| p.agent_session.as_ref());
        let saved_agent_resume = saved_pane.and_then(saved_reported_resume);
        let saved_history =
            old_id.and_then(|old_id| history.and_then(|history| history.panes.get(old_id)));
        let startup = {
            let mut agent_restore = AgentRestoreState {
                enabled: runtime_context.resume_agents_on_restore,
                resumed_sessions: resumed_agent_sessions,
            };
            pane_restore_startup(
                saved_agent_session,
                saved_agent_resume,
                &cwd,
                saved_history,
                &mut agent_restore,
            )
        };
        let restored_agent_resume = saved_agent_resume
            .filter(|_| !startup.duplicate_agent_session)
            .map(reported_resume_from_snapshot);
        let restored_agent_session =
            restored_terminal_agent_session(saved_agent_session, startup.duplicate_agent_session);
        let initial_restore_agent = startup
            .restore_plan
            .as_ref()
            .and_then(|plan| crate::detect::parse_agent_label(&plan.agent));

        let old_pane_id = reverse_id_map.get(id).copied();
        let public_pane_id = old_pane_id
            .and_then(|old_id| public_pane_ids_by_old_raw.get(&old_id))
            .map(String::as_str);
        let launch_env = public_pane_id
            .map(|pane_id| {
                PaneLaunchEnv::from_extra(Vec::new()).with_identity(
                    workspace_id.to_string(),
                    crate::workspace::public_tab_id_for_number(workspace_id, number),
                    pane_id.to_string(),
                )
            })
            .unwrap_or_default();
        let imported_runtime = old_pane_id.and_then(|old_id| imported_panes.remove(&old_id));
        let was_imported = imported_runtime.is_some();
        #[cfg(unix)]
        let handoff_agent_state = imported_runtime
            .as_ref()
            .and_then(|imported| imported.state.agent_state.clone());
        #[cfg(unix)]
        let handoff_sequences = imported_runtime.as_ref().map(|imported| {
            (
                imported.state.last_agent_state_change_seq,
                imported.state.last_agent_completion_seq,
                imported.state.sequence_baseline.clone(),
            )
        });
        let pending_native_agent_restore = if was_imported {
            None
        } else {
            startup.restore_plan.clone()
        };
        if let Some(plan) = pending_native_agent_restore {
            let terminal_id = TerminalId::alloc();
            let mut terminal = TerminalState::new(terminal_id.clone(), cwd.clone())
                .with_pending_agent_resume_plan(plan);
            terminal.restore_manual_label(saved_label, saved_label_source, saved_label_at);
            terminal.name_kept_through = saved_pane
                .and_then(|pane| pane.name_kept_through.clone())
                .filter(|_| terminal.manual_label.is_some());
            terminal.set_pinned(saved_pinned);
            terminal.restore_flag(saved_flag, saved_flag_set_through);
            terminal.ended_agent = saved_pane.and_then(|pane| pane.ended_agent.clone());
            terminal.ended_at = restored_ended_at(
                terminal.ended_agent.as_ref(),
                saved_pane.and_then(|pane| pane.ended_at),
            );
            terminal.input_or_command_at = saved_pane
                .and_then(|pane| pane.input_or_command_at)
                .unwrap_or(terminal.input_or_command_at);
            terminal.started_by = saved_pane.and_then(|pane| pane.started_by.clone());
            terminal.claimed_starter = saved_pane.and_then(|pane| pane.claimed_starter.clone());
            terminal.session_reported = saved_pane.is_some_and(|pane| pane.session_reported);
            terminal.starter_label = saved_pane.and_then(|pane| pane.starter_label.clone());
            if let Some(session) = restored_agent_session {
                terminal.set_persisted_agent_session(session);
            }
            if let Some(resume) = restored_agent_resume {
                terminal.restore_reported_resume(resume);
            }
            match (saved_agent_name, saved_managed_agent) {
                (Some(agent_name), Some(agent)) => {
                    terminal.restore_managed_agent(agent_name, agent)
                }
                (Some(_), None) => {}
                (None, _) => {}
            }
            if let Some(agent) = initial_restore_agent {
                let _ = terminal.set_detected_state_with_screen_signals_at(
                    Some(agent),
                    AgentState::Idle,
                    false,
                    false,
                    false,
                    false,
                    std::time::Instant::now(),
                );
            }
            // A previous launch's deadline cannot classify a runtime that
            // hasn't started yet. Legacy windows still need their rebase.
            let hold = saved_agent_status_claim
                .is_some_and(|claim| claim.resolve_by.is_none() || claim.resume_settling);
            let claim = saved_agent_status_claim.map(|mut claim| {
                if hold && claim.captured_pair_reported {
                    claim.resolve_by = None;
                }
                claim
            });
            let mut pane = restored_pane_state(&terminal, false, claim);
            if hold {
                pane.hold_for_agent_resume();
            }
            panes.insert(*id, pane);
            terminals.push(terminal);
            continue;
        }

        #[cfg(not(unix))]
        if imported_runtime.is_some() {
            failed_imports += 1;
            continue;
        }

        let runtime_result = {
            #[cfg(unix)]
            if let Some(imported) = imported_runtime {
                TerminalRuntime::from_handoff_fd(
                    crate::handoff_runtime::ImportedHandoffRuntime {
                        master_fd: imported.master_fd,
                        state: imported.state.with_pane_id(*id),
                    },
                    runtime_context.scrollback_limit_bytes,
                    crate::terminal_theme::TerminalTheme::default(),
                    None,
                    runtime_context.events.clone(),
                    runtime_context.render_notify.clone(),
                    runtime_context.render_dirty.clone(),
                )
            } else {
                TerminalRuntime::spawn_with_initial_history(
                    *id,
                    rows,
                    cols,
                    cwd.clone(),
                    runtime_context.scrollback_limit_bytes,
                    crate::terminal_theme::TerminalTheme::default(),
                    None,
                    runtime_context.shell_config,
                    &launch_env,
                    startup.initial_history_ansi,
                    runtime_context.events.clone(),
                    runtime_context.render_notify.clone(),
                    runtime_context.render_dirty.clone(),
                )
            }

            #[cfg(not(unix))]
            {
                TerminalRuntime::spawn_with_initial_history(
                    *id,
                    rows,
                    cols,
                    cwd.clone(),
                    runtime_context.scrollback_limit_bytes,
                    crate::terminal_theme::TerminalTheme::default(),
                    None,
                    runtime_context.shell_config,
                    &launch_env,
                    startup.initial_history_ansi,
                    runtime_context.events.clone(),
                    runtime_context.render_notify.clone(),
                    runtime_context.render_dirty.clone(),
                )
            }
        };

        match runtime_result {
            Ok(runtime) => {
                if let Some(at) = saved_pane.and_then(|pane| pane.input_or_command_at) {
                    runtime.restore_input_or_command_at(at);
                }
                let terminal_id = TerminalId::alloc();
                let mut terminal = TerminalState::new(terminal_id.clone(), cwd.clone());
                if let Some(saved) = saved_pane.filter(|_| was_imported) {
                    terminal.restore_launch(saved.launch_argv.clone(), saved.launched_as_command);
                    terminal.respawn_shell_on_exit = saved.launch_argv.is_some();
                }
                terminal.restore_manual_label(saved_label, saved_label_source, saved_label_at);
                terminal.name_kept_through = saved_pane
                    .and_then(|pane| pane.name_kept_through.clone())
                    .filter(|_| terminal.manual_label.is_some());
                terminal.set_pinned(saved_pinned);
                terminal.restore_flag(saved_flag, saved_flag_set_through);
                terminal.ended_agent = saved_pane.and_then(|pane| pane.ended_agent.clone());
                terminal.ended_at = restored_ended_at(
                    terminal.ended_agent.as_ref(),
                    saved_pane.and_then(|pane| pane.ended_at),
                );
                terminal.input_or_command_at = saved_pane
                    .and_then(|pane| pane.input_or_command_at)
                    .unwrap_or(terminal.input_or_command_at);
                terminal.started_by = saved_pane.and_then(|pane| pane.started_by.clone());
                terminal.claimed_starter = saved_pane.and_then(|pane| pane.claimed_starter.clone());
                terminal.session_reported = saved_pane.is_some_and(|pane| pane.session_reported);
                terminal.starter_label = saved_pane.and_then(|pane| pane.starter_label.clone());
                if let Some(session) = restored_agent_session {
                    terminal.set_persisted_agent_session(session);
                }
                if let Some(resume) = restored_agent_resume {
                    terminal.restore_reported_resume(resume);
                }
                match (saved_agent_name, saved_managed_agent) {
                    (Some(agent_name), Some(agent)) if was_imported => {
                        terminal.restore_managed_agent(agent_name, agent)
                    }
                    (Some(_), Some(_)) => {}
                    (Some(agent_name), None) if was_imported => terminal.set_agent_name(agent_name),
                    (Some(_), None) => {}
                    (None, _) => {}
                }
                // A pane with a resume plan reaches this point only when it was
                // imported by a live handoff; otherwise it took the pending
                // resume path above. Its agent is still running and nothing
                // resumes it, so the Idle placeholder a resume pre-seeds would
                // claim a status the agent never reported and restart the
                // date the session carried. Keep the agent, but leave its
                // status Unknown until detection or a hook says what it is.
                if let Some(agent) = initial_restore_agent {
                    let _ = terminal.set_detected_state_with_screen_signals_at(
                        Some(agent),
                        AgentState::Unknown,
                        false,
                        false,
                        false,
                        false,
                        std::time::Instant::now(),
                    );
                }
                #[cfg(unix)]
                if let Some(agent_state) = handoff_agent_state {
                    terminal.restore_handoff_agent_state(agent_state);
                    runtime.set_full_lifecycle_authority_active(
                        terminal.full_lifecycle_hook_authority_active(),
                    );
                    runtime.set_self_reported_agent_active(
                        terminal.watch_self_reported_agent_shell_return(),
                    );
                }
                #[cfg(unix)]
                if let Some((state_change_seq, completion_seq, baseline)) = handoff_sequences {
                    terminal.restore_handoff_sequences(state_change_seq, completion_seq, baseline);
                }
                let pane = restored_pane_state(&terminal, was_imported, saved_agent_status_claim);
                let now = crate::pane::unix_now_secs();
                if pane.is_resume_settling_at(now) {
                    if let Some(due) = pane.agent_status_resolution_due_at() {
                        runtime.watch_resume_input(
                            *id,
                            runtime_context.events.clone(),
                            due.saturating_sub(now),
                        );
                    }
                }
                panes.insert(*id, pane);
                terminal_runtimes.insert(terminal_id, runtime);
                terminals.push(terminal);
            }
            Err(e) => {
                if let Some(key) = startup.reserved_agent_session.as_deref() {
                    resumed_agent_sessions.remove(key);
                }
                if was_imported {
                    failed_imports += 1;
                    error!(
                        tab = number,
                        pane_id = id.raw(),
                        err = %e,
                        "failed to restore imported pane"
                    );
                }
                error!(
                    tab = number,
                    pane_id = id.raw(),
                    err = %e,
                    "failed to restore pane"
                );
                if !was_imported {
                    let terminal = unavailable_restored_terminal(
                        saved_pane, cwd,
                        format!("Could not start the saved shell: {e}. Fix the shell configuration and restart this session."),
                    );
                    panes.insert(*id, PaneState::new(terminal.id.clone()));
                    terminals.push(terminal);
                }
            }
        }
    }

    if panes.is_empty() {
        warn!(
            tab = number,
            "no panes could be restored for tab, dropping it"
        );
        return (None, failed_imports);
    }

    let surviving: HashSet<PaneId> = panes.keys().copied().collect();
    let Some(node) = prune_restored_node(node, &surviving) else {
        warn!(
            tab = number,
            "restored tab lost all panes after pruning missing layout nodes"
        );
        return (None, failed_imports);
    };
    let pane_ids = collect_pane_ids(&node);
    let Some(focus) = resolve_restored_pane(snap.focused, &id_map, &surviving, &pane_ids) else {
        return (None, failed_imports);
    };
    let Some(root_pane) = resolve_restored_pane(snap.root_pane, &id_map, &surviving, &pane_ids)
    else {
        return (None, failed_imports);
    };
    let layout = TileLayout::from_saved(node, focus);

    (
        Some((
            crate::workspace::Tab {
                private: runtime_context.private.is_some(),
                custom_name: snap.custom_name.clone(),
                number,
                root_pane,
                layout,
                panes,
                #[cfg(test)]
                runtimes: HashMap::new(),
                zoomed: snap.zoomed,
                events: runtime_context.events.clone(),
                render_notify: runtime_context.render_notify.clone(),
                render_dirty: runtime_context.render_dirty.clone(),
            },
            terminals,
            terminal_runtimes,
            reverse_id_map,
        )),
        failed_imports,
    )
}

fn pane_restore_startup<'a>(
    session: Option<&PaneAgentSessionSnapshot>,
    reported_resume: Option<&PaneAgentResumeSnapshot>,
    cwd: &std::path::Path,
    history: Option<&'a PaneHistorySnapshot>,
    agent_restore: &mut AgentRestoreState<'_>,
) -> PaneRestoreStartup<'a> {
    // Native agent resume owns the conversation history. If a pane has a
    // resumable agent session and resume is enabled, do not replay saved pane
    // presentation history into that terminal, even when this pane is a
    // duplicate suppressed by session de-duplication.
    let restore_plan = if !agent_restore.enabled {
        None
    } else if let Some(resume) = reported_resume {
        Some(reported_resume_from_snapshot(resume).plan(cwd))
    } else {
        session.and_then(|session| restore_plan_for_snapshot(session, true))
    };
    let has_native_agent_restore = restore_plan.is_some();
    // Reserve before spawning so later panes in the same restore pass cannot
    // launch the same native agent session. The caller rolls this reservation
    // back if runtime spawn fails before any agent process is started.
    let mut reserved_agent_session = None;
    let duplicate_agent_session = restore_plan.as_ref().is_some_and(|plan| {
        if agent_restore
            .resumed_sessions
            .insert(plan.dedupe_key.clone())
        {
            reserved_agent_session = Some(plan.dedupe_key.clone());
            false
        } else {
            true
        }
    });
    let restore_plan = if duplicate_agent_session {
        None
    } else {
        restore_plan
    };

    PaneRestoreStartup {
        restore_plan,
        initial_history_ansi: if has_native_agent_restore {
            None
        } else {
            history.map(|history| history.ansi.as_str())
        },
        duplicate_agent_session,
        reserved_agent_session,
    }
}

fn saved_reported_resume(pane: &super::snapshot::PaneSnapshot) -> Option<&PaneAgentResumeSnapshot> {
    pane.agent_resume
        .as_ref()
        .filter(|resume| crate::agent_resume::validate_resume_argv(&resume.argv).is_ok())
}

fn reported_resume_from_snapshot(
    resume: &PaneAgentResumeSnapshot,
) -> crate::agent_resume::ReportedAgentResume {
    crate::agent_resume::ReportedAgentResume {
        source: resume.source.clone(),
        agent: resume.agent.clone(),
        argv: resume.argv.clone(),
    }
}

fn restore_plan_for_snapshot(
    session: &PaneAgentSessionSnapshot,
    resume_agents_on_restore: bool,
) -> Option<crate::agent_resume::AgentResumePlan> {
    if !resume_agents_on_restore {
        return None;
    }
    let persisted = persisted_agent_session_from_snapshot(session)?;
    crate::agent_resume::plan(&session.source, &session.agent, &persisted.session_ref)
}

fn persisted_agent_session_from_snapshot(
    session: &PaneAgentSessionSnapshot,
) -> Option<crate::agent_resume::PersistedAgentSession> {
    crate::agent_resume::session_ref_from_snapshot(
        &session.source,
        &session.agent,
        session.kind,
        &session.value,
        session.record_path.clone(),
    )
}

fn restored_terminal_agent_session(
    session: Option<&PaneAgentSessionSnapshot>,
    duplicate_agent_session: bool,
) -> Option<crate::agent_resume::PersistedAgentSession> {
    if duplicate_agent_session {
        return None;
    }
    session.and_then(persisted_agent_session_from_snapshot)
}

#[cfg(test)]
fn take_restore_plan_for_snapshot(
    session: &PaneAgentSessionSnapshot,
    resume_agents_on_restore: bool,
    resumed_agent_sessions: &mut HashSet<String>,
) -> Option<crate::agent_resume::AgentResumePlan> {
    restore_plan_for_snapshot(session, resume_agents_on_restore)
        .filter(|plan| resumed_agent_sessions.insert(plan.dedupe_key.clone()))
}

pub(super) fn prune_restored_node(node: Node, surviving: &HashSet<PaneId>) -> Option<Node> {
    match node {
        Node::Pane(id) => surviving.contains(&id).then_some(Node::Pane(id)),
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first = prune_restored_node(*first, surviving);
            let second = prune_restored_node(*second, surviving);
            match (first, second) {
                (Some(first), Some(second)) => Some(Node::Split {
                    direction,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(remaining), None) | (None, Some(remaining)) => Some(remaining),
                (None, None) => None,
            }
        }
    }
}

pub(super) fn resolve_restored_pane(
    saved_old_id: Option<u32>,
    id_map: &HashMap<u32, PaneId>,
    surviving: &HashSet<PaneId>,
    pane_ids: &[PaneId],
) -> Option<PaneId> {
    saved_old_id
        .and_then(|old_id| id_map.get(&old_id).copied())
        .filter(|pane_id| surviving.contains(pane_id))
        .or_else(|| pane_ids.first().copied())
}

/// Restore a layout tree, remapping every pane ID to a fresh globally unique one.
/// Returns the new tree and a map of old_raw_id → new PaneId.
pub(super) fn restore_node_remapped(snap: &LayoutSnapshot) -> (Node, HashMap<u32, PaneId>) {
    let mut id_map = HashMap::new();
    let node = remap_inner(snap, &mut id_map);
    (node, id_map)
}

fn remap_inner(snap: &LayoutSnapshot, id_map: &mut HashMap<u32, PaneId>) -> Node {
    match snap {
        LayoutSnapshot::Pane(old_id) => {
            let new_id = PaneId::alloc();
            id_map.insert(*old_id, new_id);
            Node::Pane(new_id)
        }
        LayoutSnapshot::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first_node = remap_inner(first, id_map);
            let second_node = remap_inner(second, id_map);
            let dir = match direction {
                DirectionSnapshot::Horizontal => Direction::Horizontal,
                DirectionSnapshot::Vertical => Direction::Vertical,
            };
            Node::Split {
                direction: dir,
                ratio: *ratio,
                first: Box::new(first_node),
                second: Box::new(second_node),
            }
        }
    }
}

pub(super) fn collect_pane_ids(node: &Node) -> Vec<PaneId> {
    let mut ids = Vec::new();
    collect_ids_inner(node, &mut ids);
    ids
}

fn collect_ids_inner(node: &Node, ids: &mut Vec<PaneId>) {
    match node {
        Node::Pane(id) => ids.push(*id),
        Node::Split { first, second, .. } => {
            collect_ids_inner(first, ids);
            collect_ids_inner(second, ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session_path(name: &str) -> String {
        std::env::current_dir()
            .unwrap()
            .join(name)
            .display()
            .to_string()
    }

    #[cfg(windows)]
    fn test_restore_shell() -> &'static str {
        "C:\\Windows\\System32\\whoami.exe"
    }

    #[cfg(not(windows))]
    fn test_restore_shell() -> &'static str {
        "/bin/sh"
    }

    #[test]
    fn capture_and_restore_node_round_trip() {
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(PaneId::from_raw(0))),
            second: Box::new(Node::Split {
                direction: Direction::Vertical,
                ratio: 0.3,
                first: Box::new(Node::Pane(PaneId::from_raw(1))),
                second: Box::new(Node::Pane(PaneId::from_raw(2))),
            }),
        };

        let snap = super::super::snapshot::capture_node(&node);
        let (restored, id_map) = restore_node_remapped(&snap);

        assert_eq!(id_map.len(), 3);
        let ids = collect_pane_ids(&restored);
        assert_eq!(ids.len(), 3);
        let unique: std::collections::HashSet<u32> = ids.iter().map(|id| id.raw()).collect();
        assert_eq!(unique.len(), 3);
    }

    #[test]
    fn prune_restored_node_collapses_missing_branch() {
        let keep = PaneId::from_raw(11);
        let missing = PaneId::from_raw(12);
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(keep)),
            second: Box::new(Node::Pane(missing)),
        };
        let surviving = std::collections::HashSet::from([keep]);

        let pruned = prune_restored_node(node, &surviving).expect("remaining pane should survive");

        assert!(matches!(pruned, Node::Pane(id) if id == keep));
    }

    #[test]
    fn resolve_restored_pane_prefers_surviving_saved_id_and_falls_back_to_first_remaining() {
        let first = PaneId::from_raw(21);
        let second = PaneId::from_raw(22);
        let id_map = HashMap::from([(0_u32, first), (1_u32, second)]);
        let surviving = std::collections::HashSet::from([first]);
        let pane_ids = vec![first];

        assert_eq!(
            resolve_restored_pane(Some(0), &id_map, &surviving, &pane_ids),
            Some(first)
        );
        assert_eq!(
            resolve_restored_pane(Some(1), &id_map, &surviving, &pane_ids),
            Some(first)
        );
    }

    #[test]
    fn restored_worktree_space_membership_preserves_unavailable_checkout_and_rejects_replacement() {
        let root = std::env::temp_dir().join(format!(
            "herdr-restored-worktree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let checkout = root.join("checkout");
        let surrounding_repo = crate::workspace::git_space_metadata(&checkout);
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let ancestor = crate::workspace::git_space_metadata(&root).unwrap();
        let membership = crate::workspace::WorktreeSpaceMembership {
            key: "original-repo-key".into(),
            label: "herdr".into(),
            repo_root: root.join("original-repo"),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        };

        // Missing and leftover directories may discover an unrelated ancestor repo.
        assert_eq!(
            restored_worktree_space_membership(Some(membership.clone())),
            Some(membership.clone())
        );
        std::fs::create_dir_all(&checkout).unwrap();
        assert_eq!(
            restored_worktree_space_membership(Some(membership.clone())),
            Some(membership.clone())
        );

        // A real repository at the saved checkout path can prove replacement.
        std::fs::create_dir_all(checkout.join(".git/objects")).unwrap();
        std::fs::write(checkout.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(
            restored_worktree_space_membership(Some(membership.clone())),
            None
        );
        let current = crate::workspace::git_space_metadata(&checkout).unwrap();
        assert_ne!(current.key, ancestor.key);
        let matching = crate::workspace::WorktreeSpaceMembership {
            key: current.key,
            ..membership.clone()
        };
        assert_eq!(
            restored_worktree_space_membership(Some(matching.clone())),
            Some(matching)
        );

        // Partial linked-worktree metadata is not evidence of replacement.
        std::fs::remove_dir_all(checkout.join(".git")).unwrap();
        let git_dir = root.join(".git/worktrees/restored");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        let linked = crate::workspace::WorktreeSpaceMembership {
            key: ancestor.key,
            ..membership.clone()
        };
        assert_eq!(
            restored_worktree_space_membership(Some(linked.clone())),
            Some(linked)
        );
        std::fs::remove_dir_all(root).unwrap();
        // Temporary files may live inside a checkout. Removing the fixture
        // restores discovery of its surroundings, not necessarily no repository.
        assert_eq!(
            crate::workspace::git_space_metadata(&checkout),
            surrounding_repo
        );
        assert_eq!(
            restored_worktree_space_membership(Some(membership.clone())),
            Some(membership)
        );
    }

    #[test]
    fn restore_plan_respects_opt_in_and_allowlist() {
        let pi_session_path = test_session_path("pi-session.jsonl");
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: pi_session_path.clone(),
            record_path: None,
        };

        assert!(restore_plan_for_snapshot(&session, false).is_none());
        assert_eq!(
            restore_plan_for_snapshot(&session, true).unwrap().argv,
            vec!["pi", "--session", pi_session_path.as_str()]
        );

        let unsupported_path = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("claude-session"),
            record_path: None,
        };
        assert!(restore_plan_for_snapshot(&unsupported_path, true).is_none());
    }

    /// The record path a harness reported comes back with the session, so a
    /// restart or a handoff keeps reading the conversation where the
    /// harness said it was. The resume itself still spells the id.
    #[test]
    fn a_restored_session_keeps_the_record_path_it_was_captured_with() {
        let record_path = test_session_path("records/beacon-relay.jsonl");
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22".into(),
            record_path: Some(record_path.clone()),
        };

        let restored =
            persisted_agent_session_from_snapshot(&session).expect("a restorable session");
        assert_eq!(
            restored.session_ref.value,
            "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22"
        );
        assert_eq!(
            restored.session_ref.record_path.as_deref(),
            Some(record_path.as_str())
        );
        assert_eq!(
            restore_plan_for_snapshot(&session, true).unwrap().argv,
            vec!["claude", "--resume", "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22"],
            "a resume is still spelled with the id, whatever else came back"
        );

        // A session written before the path was kept has the key stripped
        // from its stored form, and comes back as the id alone.
        let mut stored = serde_json::to_value(&session).expect("serialize session");
        assert!(stored.get("record_path").is_some());
        strip_key(&mut stored, "record_path");
        let older: super::super::snapshot::PaneAgentSessionSnapshot =
            serde_json::from_value(stored).expect("an older session still loads");
        assert_eq!(older.record_path, None);

        let restored = persisted_agent_session_from_snapshot(&older).expect("a restorable session");
        assert_eq!(
            restored.session_ref.value,
            "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22"
        );
        assert_eq!(restored.session_ref.record_path, None);
        assert_eq!(
            restore_plan_for_snapshot(&older, true).unwrap().argv,
            vec!["claude", "--resume", "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22"]
        );
    }

    #[test]
    fn restore_plan_selection_suppresses_duplicates() {
        let pi_session_path = test_session_path("pi-session.jsonl");
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: pi_session_path.clone(),
            record_path: None,
        };
        let mut resumed = HashSet::new();

        assert!(take_restore_plan_for_snapshot(&session, false, &mut resumed).is_none());
        assert!(resumed.is_empty());

        let first = take_restore_plan_for_snapshot(&session, true, &mut resumed)
            .expect("first restore should get a plan");
        assert_eq!(
            first.argv,
            vec!["pi", "--session", pi_session_path.as_str()]
        );
        assert!(take_restore_plan_for_snapshot(&session, true, &mut resumed).is_none());
    }

    #[test]
    fn pane_restore_startup_suppresses_history_for_native_agent_resume() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
            record_path: None,
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: true,
            resumed_sessions: &mut resumed,
        };

        let startup = pane_restore_startup(
            Some(&session),
            None,
            std::path::Path::new("/a"),
            Some(&history),
            &mut agent_restore,
        );

        assert!(startup.restore_plan.is_some());
        assert!(startup.initial_history_ansi.is_none());
        assert!(!startup.duplicate_agent_session);
    }

    #[test]
    fn pane_restore_startup_suppresses_history_for_duplicate_native_agent_session() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
            record_path: None,
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: true,
            resumed_sessions: &mut resumed,
        };

        let first = pane_restore_startup(
            Some(&session),
            None,
            std::path::Path::new("/a"),
            Some(&history),
            &mut agent_restore,
        );
        let duplicate = pane_restore_startup(
            Some(&session),
            None,
            std::path::Path::new("/a"),
            Some(&history),
            &mut agent_restore,
        );

        assert!(first.restore_plan.is_some());
        assert!(first.initial_history_ansi.is_none());
        assert!(duplicate.restore_plan.is_none());
        assert!(duplicate.initial_history_ansi.is_none());
        assert!(duplicate.duplicate_agent_session);
    }

    #[test]
    fn pane_restore_startup_prefers_reported_resume_argv() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
            record_path: None,
        };
        let resume = super::super::snapshot::PaneAgentResumeSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            argv: vec![
                "pi".into(),
                "--continue".into(),
                "--model".into(),
                "m".into(),
            ],
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: true,
            resumed_sessions: &mut resumed,
        };

        let project_a = std::path::Path::new("/project-a");
        let project_b = std::path::Path::new("/project-b");
        let startup = pane_restore_startup(
            Some(&session),
            Some(&resume),
            project_a,
            Some(&history),
            &mut agent_restore,
        );
        let plan = startup.restore_plan.expect("reported resume plan");
        assert_eq!(plan.agent, "pi");
        assert_eq!(plan.argv, resume.argv);
        assert!(startup.initial_history_ansi.is_none());

        let custom = super::super::snapshot::PaneAgentResumeSnapshot {
            source: "prime-agent".into(),
            agent: "prime-agent".into(),
            argv: vec!["prime-agent".into(), "--continue".into()],
        };
        let first = pane_restore_startup(None, Some(&custom), project_a, None, &mut agent_restore);
        assert_eq!(first.restore_plan.unwrap().argv, custom.argv);
        let other_project =
            pane_restore_startup(None, Some(&custom), project_b, None, &mut agent_restore);
        assert!(other_project.restore_plan.is_some());
        let duplicate =
            pane_restore_startup(None, Some(&custom), project_a, None, &mut agent_restore);
        assert!(duplicate.restore_plan.is_none());
        assert!(duplicate.duplicate_agent_session);

        let mut resumed = HashSet::new();
        let mut disabled = AgentRestoreState {
            enabled: false,
            resumed_sessions: &mut resumed,
        };
        let startup = pane_restore_startup(
            None,
            Some(&custom),
            project_a,
            Some(&history),
            &mut disabled,
        );
        assert!(startup.restore_plan.is_none());
        assert_eq!(startup.initial_history_ansi, Some("RESTORED_HISTORY\r\n"));
    }

    #[test]
    fn pane_restore_startup_keeps_history_without_native_agent_resume() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
            record_path: None,
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: false,
            resumed_sessions: &mut resumed,
        };

        let startup = pane_restore_startup(
            Some(&session),
            None,
            std::path::Path::new("/a"),
            Some(&history),
            &mut agent_restore,
        );

        assert!(startup.restore_plan.is_none());
        assert_eq!(startup.initial_history_ansi, Some("RESTORED_HISTORY\r\n"));
        assert!(!startup.duplicate_agent_session);
        assert!(resumed.is_empty());
    }

    #[test]
    fn restore_rehydrates_agent_session_metadata() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:hermes".into(),
            agent: "hermes".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "hermes-session".into(),
            record_path: None,
        };

        let preserved = restored_terminal_agent_session(Some(&session), false)
            .expect("restore should preserve metadata");
        assert_eq!(preserved.source, "herdr:hermes");
        assert_eq!(preserved.agent, "hermes");
        assert_eq!(preserved.session_ref.value, "hermes-session");
    }

    #[test]
    fn restore_does_not_rehydrate_duplicate_agent_session_metadata() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
            record_path: None,
        };
        let mut resumed = HashSet::new();
        assert!(take_restore_plan_for_snapshot(&session, true, &mut resumed).is_some());
        assert!(take_restore_plan_for_snapshot(&session, true, &mut resumed).is_none());

        assert!(restored_terminal_agent_session(Some(&session), true).is_none());
    }

    #[tokio::test]
    async fn failed_cold_restore_preserves_panes_and_saved_directories() {
        for missing_shell in [false, true] {
            let mut snapshot: SessionSnapshot = serde_json::from_str(include_str!(
                "../../tests/fixtures/session/current-herdr-session.json"
            ))
            .unwrap();
            let cwd = std::env::current_dir().unwrap();
            let missing = cwd.join("__herdr_missing_restore_directory__");
            assert!(!missing.exists());
            for workspace in &mut snapshot.workspaces {
                workspace.identity_cwd = cwd.clone();
                for tab in &mut workspace.tabs {
                    for pane in tab.panes.values_mut() {
                        pane.cwd = cwd.clone();
                    }
                }
            }
            let membership = crate::workspace::WorktreeSpaceMembership {
                key: "saved-repo-key".into(),
                label: "saved-repo".into(),
                repo_root: cwd.clone(),
                checkout_path: missing.clone(),
                is_linked_worktree: true,
            };
            snapshot.workspaces[0].worktree_space = Some(membership.clone());
            let failed = snapshot.workspaces[0].tabs[0].panes.get_mut(&1).unwrap();
            failed.cwd = missing.clone();
            failed.label = Some("keep my pane".into());
            failed.agent_session = Some(super::super::snapshot::PaneAgentSessionSnapshot {
                source: "herdr:opencode".into(),
                agent: "opencode".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: "keep-my-session".into(),
                record_path: None,
            });
            let (events, _rx) = mpsc::channel(32);
            let (workspaces, terminals, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                if missing_shell {
                    "__herdr_missing_restore_shell__"
                } else {
                    test_restore_shell()
                },
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let runtimes = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
            let captured = crate::persist::capture(&workspaces, &terminals, &runtimes, Some(0), 0);
            assert_eq!(
                captured.workspaces.len(),
                2,
                "a launch failure must not delete a workspace"
            );
            assert_eq!(captured.workspaces[0].tabs.len(), 2);
            assert_eq!(
                captured.workspaces[0].worktree_space,
                Some(membership),
                "an unavailable checkout must retain its saved repository group across restart"
            );
            let pane = captured.workspaces[0].tabs[0]
                .panes
                .values()
                .next()
                .unwrap();
            assert_eq!(
                pane.cwd, missing,
                "fallback cwd must not replace saved intent"
            );
            assert_eq!(pane.label.as_deref(), Some("keep my pane"));
            assert_eq!(
                pane.agent_session.as_ref().unwrap().value,
                "keep-my-session"
            );
            let root = workspaces[0].tabs[0].root_pane;
            let terminal_id = workspaces[0].tabs[0].terminal_id(root).unwrap();
            assert!(
                runtimes.get(terminal_id).is_none(),
                "do not open a replacement shell elsewhere"
            );
            let healthy = workspaces[1].tabs[0]
                .terminal_id(workspaces[1].tabs[0].root_pane)
                .unwrap();
            assert_eq!(runtimes.get(healthy).is_some(), !missing_shell);
            assert!(terminals[terminal_id].restore_error.is_some());
            let mut state = crate::app::AppState::test_new();
            state.workspaces = workspaces;
            state.terminals = terminals;
            state.active = Some(0);
            state.assert_invariants_for_test();
        }
    }

    #[tokio::test]
    async fn restore_carries_persisted_agent_session_metadata() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: Some("reviewer".into()),
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: Some("opencode".into()),
                            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                                source: "herdr:opencode".into(),
                                agent: "opencode".into(),
                                kind: crate::agent_resume::AgentSessionRefKind::Id,
                                value: "opencode-session".into(),
                                record_path: None,
                            }),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (_workspaces, terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let terminal = terminals
            .values()
            .next()
            .expect("restored terminal should exist");
        assert!(
            !terminal.respawn_shell_on_exit,
            "agent sessions should not use native restore lifecycle when resume_agents_on_restore is disabled"
        );
        assert_eq!(terminal.agent_name, None);
        assert_eq!(terminal.manual_label.as_deref(), Some("reviewer"));
        let session = terminal
            .persisted_agent_session
            .as_ref()
            .expect("persisted agent session should survive restore");
        assert_eq!(session.source, "herdr:opencode");
        assert_eq!(session.agent, "opencode");
        assert_eq!(session.session_ref.value, "opencode-session");
    }

    #[tokio::test]
    async fn flag_restore_keeps_announced_state_and_defaults_a_missing_key() {
        let cwd = std::env::current_dir().unwrap();
        let flag = serde_json::json!({
            "note": "review", "due_at": 123, "set_at": 4000000000_u64, "announced_at": 124,
        });
        let mut stored = serde_json::json!({
            "version": super::super::snapshot::SNAPSHOT_VERSION,
            "workspaces": [{
                "identity_cwd": cwd,
                "tabs": [{
                    "layout": LayoutSnapshot::Pane(0),
                    "panes": {"0": {"cwd": cwd, "flag": flag}},
                    "zoomed": false,
                }]
            }],
            "active": 0, "selected": 0,
        });
        let restore_once = |stored: serde_json::Value| {
            let snapshot: SessionSnapshot = serde_json::from_value(stored).unwrap();
            let (events, _event_rx) = mpsc::channel(4);
            let (_, terminals, _runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            terminals.into_values().next().expect("restored terminal")
        };
        let mut terminal = restore_once(stored.clone());
        assert_eq!(serde_json::to_value(&terminal.flag).unwrap(), flag);
        terminal
            .set_flag(Some("recheck".into()), Some(123))
            .unwrap();
        assert_eq!(terminal.flag.as_ref().unwrap().set_at, 4000000001);
        assert_eq!(terminal.flag.as_ref().unwrap().announced_at, Some(124));
        terminal
            .set_flag(Some("recheck".into()), Some(456))
            .unwrap();
        assert_eq!(terminal.flag.as_ref().unwrap().set_at, 4000000002);
        assert_eq!(terminal.flag.as_ref().unwrap().announced_at, None);
        terminal.clear_flag();
        terminal.set_flag(None, None).unwrap();
        assert_eq!(terminal.flag.as_ref().unwrap().set_at, 4000000003);

        strip_key(&mut stored, "flag");
        assert!(restore_once(stored.clone()).flag.is_none());
        stored["workspaces"][0]["tabs"][0]["panes"]["0"]["flag_set_through"] =
            serde_json::json!(4000000010_u64);
        let mut cleared = restore_once(stored.clone());
        cleared.set_flag(None, None).unwrap();
        assert_eq!(cleared.flag.as_ref().unwrap().set_at, 4000000011);

        // An unavailable directory still restores the pane's kept state.
        stored["workspaces"][0]["tabs"][0]["panes"]["0"]["flag"] = flag.clone();
        stored["workspaces"][0]["tabs"][0]["panes"]["0"]["cwd"] =
            serde_json::json!(cwd.join("missing-flag-directory"));
        let unavailable = restore_once(stored);
        assert!(unavailable.restore_error.is_some());
        assert_eq!(serde_json::to_value(&unavailable.flag).unwrap(), flag);
    }

    /// The pin survives a restart, and a session written before the pin
    /// existed restores every pane unpinned rather than failing to load.
    #[tokio::test]
    async fn restore_carries_the_pin_and_defaults_an_older_session_unpinned() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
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
                            pinned: true,
                            flag: None,
                            flag_set_through: None,
                            label_source: None,
                            label_at: None,
                            name_kept_through: None,
                        },
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };

        let restore_once = |snapshot: &SessionSnapshot| {
            let (events, event_rx) = mpsc::channel(4);
            let (_workspaces, terminals, _runtimes) = restore(
                snapshot,
                None,
                24,
                80,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let pinned = terminals
                .values()
                .next()
                .expect("restored terminal should exist")
                .pinned;
            drop(event_rx);
            pinned
        };

        assert!(
            restore_once(&snapshot),
            "a pinned pane comes back pinned after a restart"
        );

        // The same session as written by a build that had no pin: every
        // `pinned` key stripped from the stored JSON.
        let mut stored = serde_json::to_value(&snapshot).expect("serialize session");
        assert!(
            stored["workspaces"][0]["tabs"][0]["panes"]["0"]
                .get("pinned")
                .is_some(),
            "the captured session states the pin: {stored}"
        );
        strip_key(&mut stored, "pinned");
        assert!(
            stored["workspaces"][0]["tabs"][0]["panes"]["0"]
                .get("pinned")
                .is_none(),
            "the older session says nothing about a pin: {stored}"
        );
        let older: SessionSnapshot =
            serde_json::from_value(stored).expect("an older session still loads");

        assert!(
            !restore_once(&older),
            "a session written before the pin restores every pane unpinned"
        );
    }

    #[tokio::test]
    async fn restore_preserves_the_prompt_covered_by_a_keep_verdict() {
        let (mut snapshot, _) = snapshot_with_saved_pane_history();
        let pane = snapshot.workspaces[0].tabs[0]
            .panes
            .values_mut()
            .next()
            .unwrap();
        pane.label = Some("beacon relay".into());
        pane.label_at = Some(1_700_000_000);
        pane.name_kept_through = Some("2026-10-28T01:02:03.456Z".into());
        let (events, event_rx) = mpsc::channel(4);
        let (_, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let terminal = terminals.values().next().unwrap();
        assert_eq!(terminal.manual_label.as_deref(), Some("beacon relay"));
        assert_eq!(terminal.label_at, Some(1_700_000_000));
        assert_eq!(
            terminal.name_kept_through.as_deref(),
            Some("2026-10-28T01:02:03.456Z")
        );
        drop(event_rx);
        for (_, runtime) in runtimes {
            runtime.shutdown();
        }
    }

    fn assert_unavailable_restore_preserves_name_keep_provenance(missing_cwd: bool) {
        for label in [Some("build cache".to_string()), None] {
            let (mut snapshot, _) = snapshot_with_saved_pane_history();
            let pane = snapshot.workspaces[0].tabs[0]
                .panes
                .values_mut()
                .next()
                .unwrap();
            let missing = pane.cwd.join("__herdr_missing_keep_restore_path__");
            assert!(!missing.exists());
            if missing_cwd {
                pane.cwd = missing.clone();
            }
            pane.label = label.clone();
            pane.name_kept_through = Some("2026-10-28T01:02:03.456Z".into());
            let (events, _event_rx) = mpsc::channel(4);
            let (workspaces, terminals, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                if missing_cwd {
                    test_restore_shell()
                } else {
                    missing.to_str().unwrap()
                },
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            assert!(runtimes.is_empty());
            let terminal = terminals.values().next().unwrap();
            let reason = terminal.restore_error.as_deref().expect("unavailable pane");
            assert!(reason.contains(if missing_cwd {
                "Saved directory is unavailable"
            } else {
                "Could not start the saved shell"
            }));
            assert_eq!(terminal.manual_label, label);
            let expected = label.as_ref().map(|_| "2026-10-28T01:02:03.456Z");
            assert_eq!(terminal.name_kept_through.as_deref(), expected);

            let runtimes = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
            let captured = crate::persist::capture(&workspaces, &terminals, &runtimes, Some(0), 0);
            let saved = captured.workspaces[0].tabs[0]
                .panes
                .values()
                .next()
                .unwrap();
            assert_eq!(saved.label, label);
            assert_eq!(saved.name_kept_through.as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn restore_diagnostics_use_tab_numbers_even_when_the_shell_is_missing() {
        let (mut snapshot, _) = snapshot_with_saved_pane_history();
        snapshot.workspaces[0].custom_name = Some("workspace-marker".into());
        snapshot.workspaces[0].tabs[0].custom_name = Some("tab-marker".into());
        let path = std::env::temp_dir().join(format!("restore-log-{}", std::process::id()));
        let sink = std::fs::File::create(&path).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(sink))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let (events, _rx) = mpsc::channel(4);
            let missing = path.join("missing-shell");
            let (_, _, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                missing.to_str().unwrap(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            assert!(runtimes.is_empty());
        });
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(
            log.contains("failed to restore pane") && log.contains("tab=1"),
            "{log}"
        );
        assert!(!log.contains("tab-marker") && !log.contains("workspace-marker"));
    }

    #[tokio::test]
    async fn missing_directory_restore_preserves_name_keep_provenance() {
        assert_unavailable_restore_preserves_name_keep_provenance(true);
    }

    #[tokio::test]
    async fn missing_shell_restore_preserves_name_keep_provenance() {
        assert_unavailable_restore_preserves_name_keep_provenance(false);
    }

    #[tokio::test]
    async fn restore_carries_whose_a_label_is_and_defaults_an_older_session_to_nobodys() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: Some("beacon relay".into()),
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
                            label_source: Some(crate::api::schema::LabelSource::Editor),
                            label_at: Some(1_700_000_000),
                            name_kept_through: None,
                        },
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };

        let restore_once = |snapshot: &SessionSnapshot| {
            let (events, event_rx) = mpsc::channel(4);
            let (_workspaces, terminals, _runtimes) = restore(
                snapshot,
                None,
                24,
                80,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let terminal = terminals
                .values()
                .next()
                .expect("restored terminal should exist");
            let kept = (
                terminal.manual_label.clone(),
                terminal.label_source,
                terminal.label_at,
            );
            drop(event_rx);
            kept
        };

        assert_eq!(
            restore_once(&snapshot),
            (
                Some("beacon relay".into()),
                Some(crate::api::schema::LabelSource::Editor),
                Some(1_700_000_000)
            ),
            "a label comes back with whose it is and when it was written, not restamped"
        );

        // The same session as written by a build that kept no provenance:
        // both keys stripped from the stored JSON.
        let mut stored = serde_json::to_value(&snapshot).expect("serialize session");
        strip_key(&mut stored, "label_source");
        strip_key(&mut stored, "label_at");
        let older: SessionSnapshot =
            serde_json::from_value(stored).expect("an older session still loads");

        assert_eq!(
            restore_once(&older),
            (Some("beacon relay".into()), None, None),
            "a session written before provenance restores a name that is nobody's and undated"
        );
    }

    fn strip_key(value: &mut serde_json::Value, key: &str) {
        match value {
            serde_json::Value::Object(object) => {
                object.remove(key);
                for child in object.values_mut() {
                    strip_key(child, key);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    strip_key(item, key);
                }
            }
            _ => {}
        }
    }

    #[tokio::test]
    async fn restore_carries_the_status_clock_a_handoff_captured() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: None,
                            agent_session: None,
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("working".into()),
                            agent_status_changed_at: Some(1_000),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let pane = workspace.pane_state(pane_id).expect("restored pane");

        // Restoration publishes the captured pair even before detection.
        assert_eq!(
            pane.agent_status(),
            crate::api::schema::AgentStatus::Working
        );
        assert_eq!(pane.agent_status_changed_at(), 1_000);
        assert_eq!(
            pane.agent_status_changed_at_for(crate::api::schema::AgentStatus::Idle),
            1_000
        );
        // An agent to find means something will classify this pane.
        assert!(pane.awaits_agent_status_resolution());
        // The captured pair is held for that classification, and would be
        // handed on unchanged if this process were handed off again first.
        assert_eq!(
            pane.durable_agent_status().status,
            crate::api::schema::AgentStatus::Working
        );
    }

    fn restore_pane_saved_as(saved: &str, resume: bool, custom: bool) -> RestoredSession {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: (!custom).then(|| {
                                super::super::snapshot::PaneAgentSessionSnapshot {
                                    source: "herdr:pi".into(),
                                    agent: "pi".into(),
                                    kind: crate::agent_resume::AgentSessionRefKind::Path,
                                    value: test_session_path("pi-session.jsonl"),
                                    record_path: None,
                                }
                            }),
                            agent_resume: custom.then(|| {
                                super::super::snapshot::PaneAgentResumeSnapshot {
                                    source: "custom:worker".into(),
                                    agent: "custom-worker".into(),
                                    argv: vec!["custom-worker".into(), "resume".into()],
                                }
                            }),
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some(saved.into()),
                            agent_status_changed_at: Some(1_000),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);
        restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            resume,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
    }

    #[tokio::test]
    async fn restore_custom_worker_preserves_unread_completion_without_preseed() {
        use crate::api::schema::AgentStatus;
        let (mut workspaces, terminals, _) = restore_pane_saved_as("done", true, true);
        let terminal = terminals.values().next().unwrap();
        assert!(terminal.pending_agent_resume_plan.is_some());
        assert_eq!(terminal.state, AgentState::Unknown);
        let id = workspaces[0].tabs[0].root_pane;
        let pane = workspaces[0].pane_state_mut(id).unwrap();
        assert!(!pane.seen);
        pane.resolve_agent_status_at(
            crate::app::api_helpers::pane_agent_status(AgentState::Idle, pane.seen),
            crate::pane::unix_now_secs(),
        );
        assert_eq!(pane.agent_status_pair(), (AgentStatus::Done, 1000));
    }

    /// A restart resumes the agent and pre-seeds it idle. Whether that idle
    /// reads as done is what the session knew: a completion nobody had seen
    /// stays unread, and anything else restores as seen.
    #[tokio::test]
    async fn restore_keeps_an_unseen_completion_unread() {
        use crate::api::schema::AgentStatus;

        for (saved, expected_seen, expected_status) in [
            ("done", false, AgentStatus::Done),
            ("idle", true, AgentStatus::Idle),
            ("working", true, AgentStatus::Idle),
        ] {
            let (mut workspaces, terminals, _runtimes) = restore_pane_saved_as(saved, true, false);

            let terminal = terminals.values().next().expect("restored terminal");
            assert_eq!(terminal.state, AgentState::Idle, "{saved}: resumed idle");
            let workspace = workspaces.first_mut().expect("restored workspace");
            let pane_id = workspace.tabs[0].root_pane;
            let pane = workspace.pane_state_mut(pane_id).expect("restored pane");
            assert_eq!(pane.seen, expected_seen, "{saved}: seen");
            let status = crate::app::api_helpers::pane_agent_status(terminal.state, pane.seen);
            assert_eq!(status, expected_status, "{saved}: reported status");

            if saved == "done" {
                // The resume confirming it is the completion the session
                // recorded, so the pane keeps that completion's age.
                pane.resolve_agent_status_at(status, crate::pane::unix_now_secs());
                assert_eq!(pane.agent_status_changed_at(), 1_000);
            }
        }
    }

    /// A pane that comes back as a plain shell has no completion left to
    /// read. Restoring it unseen would make whatever agent is started there
    /// later read as done the moment it is first seen idle.
    #[tokio::test]
    async fn restore_marks_a_done_pane_seen_when_it_comes_back_as_a_shell() {
        let (workspaces, terminals, _runtimes) = restore_pane_saved_as("done", false, false);

        let terminal = terminals.values().next().expect("restored terminal");
        assert_eq!(terminal.state, AgentState::Unknown, "not resumed");
        let workspace = workspaces.first().expect("restored workspace");
        let pane = workspace
            .pane_state(workspace.tabs[0].root_pane)
            .expect("restored pane");
        assert!(pane.seen, "a plain shell restores as seen");
        assert_ne!(
            crate::app::api_helpers::pane_agent_status(AgentState::Idle, pane.seen),
            crate::api::schema::AgentStatus::Done,
            "an agent later found idle here is not an unread completion"
        );
    }

    #[test]
    fn ended_at_unavailable_restore_keeps_a_known_date_and_stamps_a_missing_one() {
        for ended_at in [None, Some(123)] {
            let mut value = serde_json::json!({"cwd":"/missing-checkout","ended_agent":"pi"});
            if let Some(at) = ended_at {
                value["ended_at"] = at.into();
            }
            let pane: super::super::snapshot::PaneSnapshot = serde_json::from_value(value).unwrap();
            let before = crate::pane::unix_now_secs();
            let terminal =
                unavailable_restored_terminal(Some(&pane), pane.cwd.clone(), "unavailable".into());
            assert_eq!(terminal.ended_agent.as_deref(), Some("pi"));
            match ended_at {
                Some(at) => assert_eq!(terminal.ended_at, Some(at)),
                // A legacy pane ended before the date was persisted: the restore
                // time is the latest the agent can have left, so the ended clock
                // starts no earlier than the truth.
                None => assert!(terminal.ended_at.is_some_and(|at| at >= before)),
            }
        }
        let pane: super::super::snapshot::PaneSnapshot =
            serde_json::from_value(serde_json::json!({"cwd":"/missing-checkout"})).unwrap();
        let terminal =
            unavailable_restored_terminal(Some(&pane), pane.cwd.clone(), "unavailable".into());
        assert_eq!(
            terminal.ended_at, None,
            "a pane that never ran an agent gets no date"
        );
        // An agent that ran in a pane whose directory is gone can no longer run:
        // it never reported an exit, so the failed restore dates its end.
        let pane: super::super::snapshot::PaneSnapshot = serde_json::from_value(
            serde_json::json!({"cwd":"/missing-checkout","session_reported":true}),
        )
        .unwrap();
        let before = crate::pane::unix_now_secs();
        let terminal =
            unavailable_restored_terminal(Some(&pane), pane.cwd.clone(), "unavailable".into());
        assert_eq!(terminal.ended_agent, None);
        assert!(terminal.ended_at.is_some_and(|at| at >= before));
        assert!(terminal.restore_error.is_some());
        // The date persists: a later restart keeps it, so the clock never restarts.
        let pane: super::super::snapshot::PaneSnapshot = serde_json::from_value(
            serde_json::json!({"cwd":"/missing-checkout","session_reported":true,"ended_at":123}),
        )
        .unwrap();
        let terminal =
            unavailable_restored_terminal(Some(&pane), pane.cwd.clone(), "unavailable".into());
        assert_eq!(terminal.ended_at, Some(123));
    }

    #[tokio::test]
    async fn ended_at_live_restore_keeps_a_known_date_and_stamps_a_missing_one() {
        for ended_at in [None, Some(123)] {
            let mut value = serde_json::json!({
                "cwd": std::env::current_dir().unwrap(),
                "ended_agent": "codex",
            });
            if let Some(at) = ended_at {
                value["ended_at"] = at.into();
            }
            let pane: super::super::snapshot::PaneSnapshot = serde_json::from_value(value).unwrap();
            let cwd = pane.cwd.clone();
            let snapshot = SessionSnapshot {
                version: super::super::snapshot::SNAPSHOT_VERSION,
                workspaces: vec![WorkspaceSnapshot {
                    id: Some("workspace".into()),
                    custom_name: None,
                    identity_cwd: cwd,
                    worktree_space: None,
                    public_pane_numbers: HashMap::new(),
                    next_public_pane_number: 0,
                    public_tab_numbers: Vec::new(),
                    next_public_tab_number: 0,
                    tabs: vec![TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(0),
                        panes: HashMap::from([(0, pane)]),
                        zoomed: false,
                        focused: Some(0),
                        root_pane: Some(0),
                    }],
                    active_tab: 0,
                }],
                active: Some(0),
                selected: 0,
                sidebar_width: None,
                sidebar_section_split: None,
                collapsed_space_keys: Default::default(),
            };
            let (events, _event_rx) = mpsc::channel(4);
            let before = crate::pane::unix_now_secs();
            let (_workspaces, terminals, _runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let terminal = terminals.values().next().expect("restored terminal");
            assert!(terminal.restore_error.is_none());
            assert_eq!(terminal.ended_agent.as_deref(), Some("codex"));
            match ended_at {
                Some(at) => assert_eq!(terminal.ended_at, Some(at)),
                None => assert!(terminal.ended_at.is_some_and(|at| at >= before)),
            }
        }
    }

    #[tokio::test]
    async fn restore_opens_a_window_for_an_agent_the_session_never_named() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            // A detected agent nothing ever minted a name or a
                            // session for. The captured status is the only
                            // record that something was running here.
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: None,
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("working".into()),
                            agent_status_changed_at: Some(1_000),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let mut pane_state = workspace
            .pane_state(pane_id)
            .expect("restored pane")
            .durable_agent_status();
        assert_eq!(
            (pane_state.status, pane_state.changed_at),
            (crate::api::schema::AgentStatus::Working, 1_000),
            "a markerless agent's age must not be thrown away at the restore"
        );
        assert!(workspace
            .pane_state(pane_id)
            .expect("restored pane")
            .awaits_agent_status_resolution());

        // And the age comes back when the detector confirms the pane.
        let mut workspaces = workspaces;
        let pane = workspaces[0].tabs[0]
            .panes
            .get_mut(&pane_id)
            .expect("restored pane");
        pane.resolve_agent_status_at(
            crate::api::schema::AgentStatus::Working,
            crate::pane::unix_now_secs(),
        );
        pane_state = pane.durable_agent_status();
        assert_eq!(
            (pane_state.status, pane_state.changed_at),
            (crate::api::schema::AgentStatus::Working, 1_000)
        );
    }

    #[tokio::test]
    async fn an_expired_window_stops_a_snapshot_carrying_the_captured_pair_further() {
        let terminal_id = TerminalId::alloc();
        let mut pane = PaneState::restored(
            terminal_id,
            crate::api::schema::AgentStatus::Working,
            1_000,
            5_000,
        );
        let due_at = pane
            .agent_status_resolution_due_at()
            .expect("an unresolved pane has a deadline");

        // Nothing ever classified it, so the deadline does.
        pane.resolve_agent_status_at(crate::api::schema::AgentStatus::Unknown, due_at);

        assert!(!pane.awaits_agent_status_resolution());
        assert_eq!(
            (
                pane.durable_agent_status().status,
                pane.durable_agent_status().changed_at
            ),
            (crate::api::schema::AgentStatus::Unknown, due_at),
            "an expired window must not hand the captured pair to the next restore"
        );
    }

    #[tokio::test]
    async fn a_manifest_read_after_its_claim_expired_is_dead_on_restore() {
        let cwd = std::env::current_dir().unwrap();
        let now = crate::pane::unix_now_secs();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: None,
                            agent_session: None,
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("working".into()),
                            agent_status_changed_at: Some(1_000),
                            // Captured while alive, serialized slowly enough
                            // that the deadline passed on the way here.
                            agent_status_resolve_by: Some(now - 5),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let pane = workspace.pane_state(pane_id).expect("restored pane");

        // The reader checked the deadline against its own clock, so the claim
        // never took effect: no window, no inherited date, and nothing handed
        // on that could be given a fresh lease by the next restore.
        assert!(
            !pane.awaits_agent_status_resolution(),
            "a claim that expired in transit must not open a window here"
        );
        assert_eq!(
            pane.agent_status(),
            crate::api::schema::AgentStatus::Unknown
        );
        assert!(
            pane.agent_status_changed_at() >= now,
            "the pane dates from this restore, not from the dead claim"
        );
        let durable = pane.durable_agent_status();
        let (durable_status, durable_resolve_by) = (durable.status, durable.resolve_by);
        assert_eq!(durable_status, crate::api::schema::AgentStatus::Unknown);
        assert_eq!(
            durable_resolve_by, None,
            "an expired claim must not be handed on with a new deadline"
        );
    }

    #[tokio::test]
    async fn a_claim_that_saw_an_interlude_keeps_its_captured_date_after_a_handoff() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: None,
                            agent_session: None,
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("working".into()),
                            agent_status_changed_at: Some(1_000),
                            agent_status_resolve_by: Some(crate::pane::unix_now_secs() + 60),
                            agent_status_saw_other: true,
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let mut workspaces = workspaces;
        let pane = workspaces[0].tabs[0]
            .panes
            .get_mut(&pane_id)
            .expect("restored pane");
        assert!(pane.awaits_agent_status_resolution());

        // The bit still travels for rollback, but no interlude was published.
        assert!(pane.durable_agent_status().saw_other_status);
        pane.resolve_agent_status_at(
            crate::api::schema::AgentStatus::Working,
            crate::pane::unix_now_secs(),
        );
        assert_eq!(pane.agent_status_changed_at(), 1_000);
    }

    #[tokio::test]
    async fn restore_deferred_resume_reuses_only_reported_pairs_after_a_settle_deadline() {
        let cwd = std::env::current_dir().unwrap();
        let mut snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: None,
                            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                                source: "herdr:opencode".into(),
                                agent: "opencode".into(),
                                kind: crate::agent_resume::AgentSessionRefKind::Id,
                                value: "opencode-session".into(),
                                record_path: None,
                            }),
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("idle".into()),
                            agent_status_changed_at: Some(1_000),
                            agent_status_resolve_by: Some(crate::pane::unix_now_secs() - 5),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        for (reported, settling) in [(true, true), (true, false), (false, false)] {
            let saved = snapshot.workspaces[0].tabs[0].panes.get_mut(&0).unwrap();
            saved.agent_status_captured_pair_reported = reported;
            saved.agent_status_resume_settling = settling;
            let before = crate::pane::unix_now_secs();
            let (events, _event_rx) = mpsc::channel(4);

            let (workspaces, _terminals, _runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                true,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );

            let workspace = workspaces.first().expect("restored workspace");
            let pane_id = workspace.tabs[0].root_pane;
            let pane = workspace.pane_state(pane_id).expect("restored pane");
            if settling {
                assert!(pane.awaits_agent_status_resolution());
                assert_eq!(pane.agent_status_resolution_due_at(), None);
                assert_eq!(
                    pane.agent_status_pair(),
                    (crate::api::schema::AgentStatus::Idle, 1_000)
                );
            } else {
                // An expired ordinary claim may already have published a newer pair.
                assert!(!pane.awaits_agent_status_resolution());
                assert!(pane.agent_status_changed_at() >= before);
            }
        }
    }

    #[tokio::test]
    async fn restore_classifies_a_bare_shell_immediately() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: None,
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("unknown".into()),
                            agent_status_changed_at: Some(1_000),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let pane = workspace.pane_state(pane_id).expect("restored pane");

        // No agent to find and no resume to run, so nothing would ever
        // classify this pane. It is classified at the restore instead, which
        // confirms the snapshot and keeps its age rather than pinning it.
        assert!(!pane.awaits_agent_status_resolution());
        assert_eq!(pane.agent_status_changed_at(), 1_000);
    }

    #[tokio::test]
    async fn restore_keeps_the_captured_pair_while_awaiting_agent_resume() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: None,
                            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                                source: "herdr:opencode".into(),
                                agent: "opencode".into(),
                                kind: crate::agent_resume::AgentSessionRefKind::Id,
                                value: "opencode-session".into(),
                                record_path: None,
                            }),
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("working".into()),
                            agent_status_changed_at: Some(1_000),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        // Resume enabled, so this pane is pre-seeded Idle for an agent that is
        // about to be relaunched.
        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let pane = workspace.pane_state(pane_id).expect("restored pane");

        // The pre-seed is observed without publishing another pair.
        assert!(pane.awaits_agent_status_resolution());
        assert_eq!(
            pane.agent_status(),
            crate::api::schema::AgentStatus::Working
        );
        assert_eq!(pane.agent_status_changed_at(), 1_000);
        assert_eq!(
            pane.agent_status_changed_at_for(crate::api::schema::AgentStatus::Idle),
            pane.agent_status_changed_at()
        );
    }

    #[tokio::test]
    async fn a_snapshot_taken_mid_window_hands_the_captured_pair_to_the_next_restore() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: Some("reviewer".into()),
                            managed_agent_kind: None,
                            agent_session: None,
                            agent_resume: None,
                            launch_argv: None,
                            launched_as_command: None,
                            agent_status: Some("working".into()),
                            agent_status_changed_at: Some(1_000),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (mut workspaces, terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let now = crate::pane::unix_now_secs();
        let id = workspaces[0].tabs[0].root_pane;
        workspaces[0]
            .pane_state_mut(id)
            .unwrap()
            .arm_agent_resume_settle(now, 90);
        // Hand off again before anything classified the pane.
        let recaptured = super::super::snapshot::capture(
            &workspaces,
            &terminals,
            &Default::default(),
            Some(0),
            0,
        );
        let pane_snapshot = recaptured.workspaces[0].tabs[0]
            .panes
            .values()
            .next()
            .expect("recaptured pane");

        assert!(pane_snapshot.agent_status_resume_settling);
        assert_eq!(pane_snapshot.agent_status_resolve_by, Some(now + 90));
        let (events, _rx) = mpsc::channel(4);
        let (second, _, _) = restore(
            &recaptured,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let pane = second[0].pane_state(second[0].tabs[0].root_pane).unwrap();
        assert!(pane.is_resume_settling_at(now + 60));
        assert_eq!(pane.agent_status_resolution_due_at(), Some(now + 90));
        assert_eq!(pane_snapshot.agent_status.as_deref(), Some("working"));
        assert_eq!(
            pane_snapshot.agent_status_changed_at,
            Some(1_000),
            "a second handoff must not reset an age the first one was still holding"
        );
    }

    #[tokio::test]
    async fn restore_without_a_captured_status_clock_dates_the_pane_to_the_restore() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let before = crate::pane::unix_now_secs();
        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("restored workspace");
        let pane_id = workspace.tabs[0].root_pane;
        let pane = workspace.pane_state(pane_id).expect("restored pane");

        assert_eq!(
            pane.agent_status(),
            crate::api::schema::AgentStatus::Unknown
        );
        assert!(pane.agent_status_changed_at() >= before);
        assert_eq!(
            pane.durable_agent_status().status,
            crate::api::schema::AgentStatus::Unknown
        );
    }

    #[tokio::test]
    async fn restore_preserves_public_id_mapping_after_pane_id_remap() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (20, 3)]),
                next_public_pane_number: 4,
                public_tab_numbers: vec![5],
                next_public_tab_number: 6,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(10)),
                        second: Box::new(LayoutSnapshot::Pane(20)),
                    },
                    panes: HashMap::from([
                        (
                            10,
                            super::super::snapshot::PaneSnapshot {
                                ended_agent: None,
                                ended_at: None,
                                input_or_command_at: None,
                                started_by: None,
                                claimed_starter: None,
                                session_reported: false,
                                starter_label: None,
                                cwd: cwd.clone(),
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
                        ),
                        (
                            20,
                            super::super::snapshot::PaneSnapshot {
                                ended_agent: None,
                                ended_at: None,
                                input_or_command_at: None,
                                started_by: None,
                                claimed_starter: None,
                                session_reported: false,
                                starter_label: None,
                                cwd: cwd.clone(),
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
                        ),
                    ]),
                    zoomed: false,
                    focused: Some(10),
                    root_pane: Some(10),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("workspace should restore");
        let mut public_numbers: Vec<_> = workspace.public_pane_numbers.values().copied().collect();
        public_numbers.sort_unstable();
        assert_eq!(public_numbers, vec![1, 3]);
        assert_eq!(workspace.next_public_pane_number, 4);
        assert_eq!(workspace.tabs[0].number, 5);
        assert_eq!(workspace.next_public_tab_number, 6);
    }

    #[tokio::test]
    async fn cold_restore_with_gapped_public_tab_numbers_drops_unmanaged_agent_name() {
        let cwd = std::env::current_dir().unwrap();
        let pane_snap = |id: &str| {
            (
                id.parse::<u32>().unwrap(),
                super::super::snapshot::PaneSnapshot {
                    ended_agent: None,
                    ended_at: None,
                    input_or_command_at: None,
                    started_by: None,
                    claimed_starter: None,
                    session_reported: false,
                    starter_label: None,
                    cwd: cwd.clone(),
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
            )
        };
        let final_pane = super::super::snapshot::PaneSnapshot {
            ended_agent: None,
            ended_at: None,
            input_or_command_at: None,
            started_by: None,
            claimed_starter: None,
            session_reported: false,
            starter_label: None,
            cwd: cwd.clone(),
            label: Some("planner".into()),
            agent_name: Some("planner".into()),
            managed_agent_kind: None,
            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                source: "herdr:codex".into(),
                agent: "codex".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: "codex-session".into(),
                record_path: None,
            }),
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
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (11, 2), (12, 3), (13, 4)]),
                next_public_pane_number: 5,
                public_tab_numbers: vec![1, 3, 4, 5],
                next_public_tab_number: 6,
                tabs: vec![
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(10),
                        panes: HashMap::from([pane_snap("10")]),
                        zoomed: false,
                        focused: Some(10),
                        root_pane: Some(10),
                    },
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(11),
                        panes: HashMap::from([pane_snap("11")]),
                        zoomed: false,
                        focused: Some(11),
                        root_pane: Some(11),
                    },
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(12),
                        panes: HashMap::from([pane_snap("12")]),
                        zoomed: false,
                        focused: Some(12),
                        root_pane: Some(12),
                    },
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(13),
                        panes: HashMap::from([(13, final_pane)]),
                        zoomed: false,
                        focused: Some(13),
                        root_pane: Some(13),
                    },
                ],
                active_tab: 3,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("workspace should restore");
        assert_eq!(workspace.active_tab, 3);
        assert_eq!(workspace.tabs[3].number, 5);
        let agent_pane = workspace.tabs[3].root_pane;
        let terminal_id = &workspace.tabs[3].panes[&agent_pane].attached_terminal_id;
        assert!(terminals[terminal_id].agent_name.is_none());
        assert_eq!(terminals[terminal_id].managed_agent_kind(), None);
        assert!(workspace
            .pane_details(&terminals)
            .into_iter()
            .all(|detail| detail.pane_id != agent_pane));
    }

    #[test]
    fn legacy_restore_precomputes_missing_public_pane_numbers() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = WorkspaceSnapshot {
            id: Some("w1".into()),
            custom_name: None,
            identity_cwd: cwd,
            worktree_space: None,
            public_pane_numbers: HashMap::new(),
            next_public_pane_number: 0,
            public_tab_numbers: Vec::new(),
            next_public_tab_number: 0,
            tabs: vec![TabSnapshot {
                custom_name: None,
                layout: LayoutSnapshot::Split {
                    direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                    ratio: 0.5,
                    first: Box::new(LayoutSnapshot::Pane(10)),
                    second: Box::new(LayoutSnapshot::Pane(20)),
                },
                panes: HashMap::new(),
                zoomed: false,
                focused: Some(10),
                root_pane: Some(10),
            }],
            active_tab: 0,
        };
        let mut next_public_pane_number = 1;

        let public_numbers =
            migrated_public_pane_numbers_by_old_raw(&snapshot, &mut next_public_pane_number);

        assert_eq!(public_numbers, HashMap::from([(10, 1), (20, 2)]));
        assert_eq!(next_public_pane_number, 3);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn native_agent_restore_defers_runtime_launch() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            ended_agent: None,
                            ended_at: None,
                            input_or_command_at: None,
                            started_by: None,
                            claimed_starter: None,
                            session_reported: false,
                            starter_label: None,
                            cwd,
                            label: None,
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                                source: "herdr:codex".into(),
                                agent: "codex".into(),
                                kind: crate::agent_resume::AgentSessionRefKind::Id,
                                value: "codex-session".into(),
                                record_path: None,
                            }),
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
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (_workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let terminal = terminals
            .values()
            .next()
            .expect("native agent restore should create terminal state");
        assert!(
            terminal.pending_agent_resume_plan.is_some(),
            "restored native agent panes should defer resume until client terminal context is known"
        );
        assert!(
            !terminal.respawn_shell_on_exit,
            "deferred agent resume should not use native restore lifecycle before launch"
        );
        assert!(
            runtimes.is_empty(),
            "native agent restore should not spawn a fallback-size runtime during snapshot restore"
        );
        let mut imports = HashMap::new();
        let (_handoff_workspaces, handoff_terminals, handoff_runtimes) = restore_handoff(
            &snapshot,
            &Default::default(),
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
        .expect("handoff restore should preserve pending native agent resume");
        let handoff_terminal = handoff_terminals
            .values()
            .next()
            .expect("handoff restore should create terminal state");
        assert!(
            handoff_terminal.pending_agent_resume_plan.is_some(),
            "handoff restore should preserve pending native agent resume intent"
        );
        assert!(
            handoff_runtimes.is_empty(),
            "handoff restore should not replace pending native agent resume with a shell runtime"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_restores_completion_sequences_but_cold_restore_does_not() {
        for completion in [None, Some(23_u64)] {
            let (snapshot, _) = snapshot_with_saved_pane_history();
            let (events, _events_rx) = mpsc::channel(32);
            let (workspaces, mut terminals, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                4096,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events.clone(),
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let terminal = terminals.values_mut().next().unwrap();
            terminal.last_agent_state_change_seq = Some(23);
            terminal.last_agent_completion_seq = completion;
            let runtimes = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
            let snapshot = crate::persist::capture(&workspaces, &terminals, &runtimes, Some(0), 0);
            let pane_id = workspaces[0].tabs[0].root_pane;
            let runtime = runtimes.values().next().unwrap();
            runtime
                .pause_handoff_reader(std::time::Duration::from_secs(2))
                .unwrap();
            let mut encoded =
                serde_json::to_value(runtime.handoff_runtime_state(pane_id.raw(), None)).unwrap();
            encoded["last_agent_state_change_seq"] = serde_json::json!(23);
            encoded["last_agent_completion_seq"] = serde_json::json!(completion);
            let state = serde_json::from_value(encoded).unwrap();
            let mut imports = HashMap::from([(
                pane_id.raw(),
                crate::handoff_runtime::ImportedHandoffRuntime {
                    master_fd: runtime.duplicate_handoff_fd().unwrap(),
                    state,
                },
            )]);
            let (_, imported, imported_runtimes) = restore_handoff(
                &snapshot,
                &Default::default(),
                4096,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                &mut imports,
                events.clone(),
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            )
            .unwrap();
            let restored = imported.values().next().unwrap();
            let carried = (
                restored.last_agent_state_change_seq,
                restored.last_agent_completion_seq,
            );
            drop(imported_runtimes);
            drop(runtimes);
            let (_, cold, cold_runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                4096,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let restarted = cold.values().next().unwrap();
            let reset = (
                restarted.last_agent_state_change_seq,
                restarted.last_agent_completion_seq,
            );
            drop(cold_runtimes);
            assert_eq!(carried, (Some(23), completion));
            assert_eq!(reset, (None, None));
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_preserves_hook_status_until_next_report() {
        for state_before_handoff in [AgentState::Working, AgentState::Blocked] {
            let (snapshot, _) = snapshot_with_saved_pane_history();
            let (events, _events_rx) = mpsc::channel(32);
            let (workspaces, mut terminals, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                4096,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events.clone(),
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let terminal = terminals.values_mut().next().unwrap();
            terminal
                .set_detected_agent_process_at(crate::detect::Agent::Pi, std::time::Instant::now());
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr:pi".into(),
                agent: "pi".into(),
                session_ref: crate::agent_resume::AgentSessionRef::path(
                    "/var/tmp/handoff-test.jsonl",
                )
                .unwrap(),
            });
            terminal.set_hook_authority_with_session_ref(
                "herdr:pi".into(),
                "pi".into(),
                state_before_handoff,
                None,
                Some(
                    crate::agent_resume::AgentSessionRef::path("/var/tmp/handoff-test.jsonl")
                        .unwrap(),
                ),
                Some(1),
            );
            assert_eq!(terminal.state, state_before_handoff);
            let runtimes = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
            let snapshot = crate::persist::capture(&workspaces, &terminals, &runtimes, Some(0), 0);
            let pane_id = workspaces[0].tabs[0].panes.keys().next().copied().unwrap();
            let runtime = runtimes.values().next().unwrap();
            runtime
                .pause_handoff_reader(std::time::Duration::from_secs(2))
                .unwrap();
            let mut state = runtime.handoff_runtime_state(pane_id.raw(), None);
            state.agent_state = terminals.values().next().unwrap().handoff_agent_state();
            let state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
            let mut imports = HashMap::from([(
                pane_id.raw(),
                crate::handoff_runtime::ImportedHandoffRuntime {
                    master_fd: runtime.duplicate_handoff_fd().unwrap(),
                    state,
                },
            )]);
            let (_, mut restored_terminals, restored_runtimes) = restore_handoff(
                &snapshot,
                &Default::default(),
                4096,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                &mut imports,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            )
            .unwrap();
            drop(restored_runtimes);
            drop(runtimes);
            let terminal = restored_terminals.values_mut().next().unwrap();
            assert_eq!(terminal.state, state_before_handoff);
            terminal.set_detected_state(Some(crate::detect::Agent::Pi), AgentState::Idle);
            assert_eq!(
                terminal.state, state_before_handoff,
                "screen fallback must not erase the transferred hook status"
            );
            terminal.set_hook_authority_with_session_ref(
                "herdr:pi".into(),
                "pi".into(),
                AgentState::Idle,
                None,
                Some(
                    crate::agent_resume::AgentSessionRef::path("/var/tmp/handoff-test.jsonl")
                        .unwrap(),
                ),
                Some(2),
            );
            assert_eq!(
                terminal.state,
                AgentState::Idle,
                "the next hook report must take effect immediately"
            );
            assert_eq!(
                terminal.finish_agent_process_acquisition(),
                state_before_handoff == AgentState::Blocked
            );
        }
    }

    /// Hand a live pane over to a new restore the way a live handoff does: the
    /// shell keeps running and the new process imports its terminal, with the
    /// pane's saved record shaped by `shape` and, when `hook_state` is set, a
    /// pi hook report carried across alongside it.
    #[cfg(unix)]
    fn import_live_pane(
        shape: impl FnOnce(&mut super::super::snapshot::PaneSnapshot),
        hook_state: Option<AgentState>,
    ) -> (RestoredSession, crate::terminal::TerminalRuntimeRegistry) {
        let (snapshot, _) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(32);
        let (workspaces, mut terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events.clone(),
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        if let Some(state) = hook_state {
            let terminal = terminals.values_mut().next().unwrap();
            terminal
                .set_detected_agent_process_at(crate::detect::Agent::Pi, std::time::Instant::now());
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr:pi".into(),
                agent: "pi".into(),
                session_ref: crate::agent_resume::AgentSessionRef::path(
                    "/var/tmp/handoff-test.jsonl",
                )
                .unwrap(),
            });
            terminal.set_hook_authority_with_session_ref(
                "herdr:pi".into(),
                "pi".into(),
                state,
                None,
                Some(
                    crate::agent_resume::AgentSessionRef::path("/var/tmp/handoff-test.jsonl")
                        .unwrap(),
                ),
                Some(1),
            );
        }
        let runtimes = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
        let mut snapshot = crate::persist::capture(&workspaces, &terminals, &runtimes, Some(0), 0);
        let saved = snapshot.workspaces[0].tabs[0]
            .panes
            .values_mut()
            .next()
            .unwrap();
        shape(saved);
        let pane_id = workspaces[0].tabs[0].panes.keys().next().copied().unwrap();
        let runtime = runtimes.values().next().unwrap();
        runtime
            .pause_handoff_reader(std::time::Duration::from_secs(2))
            .unwrap();
        let mut state = runtime.handoff_runtime_state(pane_id.raw(), None);
        state.agent_state = terminals.values().next().unwrap().handoff_agent_state();
        assert_eq!(state.agent_state.is_some(), hook_state.is_some());
        let state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        let mut imports = HashMap::from([(
            pane_id.raw(),
            crate::handoff_runtime::ImportedHandoffRuntime {
                master_fd: runtime.duplicate_handoff_fd().unwrap(),
                state,
            },
        )]);
        let restored = restore_handoff(
            &snapshot,
            &Default::default(),
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
        .unwrap();
        assert!(
            imports.is_empty(),
            "the pane must be imported, not respawned"
        );
        assert_eq!(
            restored.2.len(),
            1,
            "the imported pane keeps a live runtime"
        );
        (restored, runtimes)
    }

    #[cfg(unix)]
    fn saved_claim(
        saved: &mut super::super::snapshot::PaneSnapshot,
        status: &str,
        session: Option<(&str, &str, crate::agent_resume::AgentSessionRefKind, &str)>,
    ) {
        saved.agent_status = Some(status.into());
        saved.agent_status_changed_at = Some(1_000);
        saved.agent_status_resolve_by = None;
        saved.agent_status_saw_other = false;
        saved.agent_session = session.map(|(source, agent, kind, value)| {
            super::super::snapshot::PaneAgentSessionSnapshot {
                source: source.into(),
                agent: agent.into(),
                kind,
                value: value.into(),
                record_path: None,
            }
        });
    }

    #[cfg(unix)]
    fn only_pane(workspaces: &[Workspace]) -> &PaneState {
        let workspace = workspaces.first().expect("restored workspace");
        workspace
            .pane_state(workspace.tabs[0].root_pane)
            .expect("restored pane")
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_keeps_a_working_agents_date_whether_or_not_it_has_a_session() {
        use crate::agent_resume::AgentSessionRefKind;
        use crate::api::schema::AgentStatus;
        for session in [
            None,
            Some((
                "herdr:claude",
                "claude",
                AgentSessionRefKind::Id,
                "claude-session",
            )),
        ] {
            let ((mut workspaces, terminals, _), _live) =
                import_live_pane(|saved| saved_claim(saved, "working", session), None);
            let terminal = terminals.values().next().unwrap();
            assert!(
                terminal.pending_agent_resume_plan.is_none(),
                "a live pane is never resumed"
            );
            let workspace = workspaces.first_mut().unwrap();
            let pane_id = workspace.tabs[0].root_pane;
            let pane = workspace.tabs[0].panes.get_mut(&pane_id).unwrap();
            assert!(pane.awaits_agent_status_resolution());
            // The agent in a live pane goes on doing what it was doing; nothing
            // about the handoff makes it idle.
            assert_ne!(
                pane.agent_status(),
                AgentStatus::Idle,
                "session {session:?}: an imported pane is not a resume placeholder"
            );

            pane.resolve_agent_status_at(AgentStatus::Working, crate::pane::unix_now_secs());

            assert_eq!(
                pane.agent_status_changed_at(),
                1_000,
                "session {session:?}: working across a handoff keeps its date"
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_keeps_an_unknown_resume_settling_until_its_original_deadline() {
        let now = crate::pane::unix_now_secs();
        for due in [now + 60, now - 1] {
            let ((workspaces, _, _), _live) = import_live_pane(
                |saved| {
                    saved_claim(saved, "unknown", None);
                    saved.agent_status_resume_settling = true;
                    saved.agent_status_resolve_by = Some(due);
                },
                None,
            );
            let pane = only_pane(&workspaces);
            assert_eq!(pane.is_resume_settling_at(now), due > now);
            assert_eq!(
                pane.agent_status_resolution_due_at(),
                (due > now).then_some(due)
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_keeps_an_unknown_agents_date_when_it_has_a_session() {
        use crate::agent_resume::AgentSessionRefKind;
        let before = crate::pane::unix_now_secs();
        let ((workspaces, _, _), _live) = import_live_pane(
            |saved| {
                saved_claim(
                    saved,
                    "unknown",
                    Some((
                        "herdr:codex",
                        "codex",
                        AgentSessionRefKind::Id,
                        "codex-session",
                    )),
                )
            },
            None,
        );
        let pane = only_pane(&workspaces);

        // An Unknown claim has nothing to wait for, so the restore settles it
        // on the spot; the pane reads Unknown and has since the snapshot said.
        assert_eq!(
            pane.agent_status_changed_at(),
            1_000,
            "an unknown agent must not be dated to the handoff (restored at {before})"
        );
        assert!(!pane.awaits_agent_status_resolution());
        assert_eq!(
            pane.agent_status(),
            crate::api::schema::AgentStatus::Unknown
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_keeps_a_working_date_with_or_without_carried_hook_state() {
        use crate::agent_resume::AgentSessionRefKind;
        use crate::api::schema::AgentStatus;
        for hook_state in [Some(AgentState::Working), None] {
            let ((workspaces, _, _), _live) = import_live_pane(
                |saved| {
                    saved_claim(
                        saved,
                        "working",
                        Some((
                            "herdr:pi",
                            "pi",
                            AgentSessionRefKind::Path,
                            "/var/tmp/handoff-test.jsonl",
                        )),
                    )
                },
                hook_state,
            );
            let pane = only_pane(&workspaces);
            let deadline = pane
                .agent_status_resolution_due_at()
                .expect("a working claim waits to be confirmed");

            // Nothing reports before the deadline: the pane was working when
            // the session said so and nothing since has said otherwise.
            assert_eq!(
                pane.agent_status_changed_at_for_at(AgentStatus::Working, deadline + 1),
                1_000,
                "hook state {hook_state:?}: the claim survives to its deadline"
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn live_handoff_preserves_custom_reported_agent_on_plain_shell() {
        let (snapshot, _) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(32);
        let (workspaces, mut terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events.clone(),
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let terminal = terminals.values_mut().next().unwrap();
        terminal.set_hook_authority(
            "custom:test".into(),
            "pi".into(),
            AgentState::Working,
            None,
            Some(3),
        );
        assert!(terminal.detected_agent.is_none());
        assert_eq!(terminal.effective_agent_label(), Some("pi"));
        assert_eq!(terminal.state, AgentState::Working);

        let runtimes = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
        let snapshot = crate::persist::capture(&workspaces, &terminals, &runtimes, Some(0), 0);
        let pane_id = workspaces[0].tabs[0].panes.keys().next().copied().unwrap();
        let runtime = runtimes.values().next().unwrap();
        runtime
            .pause_handoff_reader(std::time::Duration::from_secs(2))
            .unwrap();
        let mut state = runtime.handoff_runtime_state(pane_id.raw(), None);
        state.agent_state = terminals.values().next().unwrap().handoff_agent_state();
        let state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        let mut imports = HashMap::from([(
            pane_id.raw(),
            crate::handoff_runtime::ImportedHandoffRuntime {
                master_fd: runtime.duplicate_handoff_fd().unwrap(),
                state,
            },
        )]);
        let (restored_workspaces, mut restored_terminals, restored_runtimes) = restore_handoff(
            &snapshot,
            &Default::default(),
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
        .unwrap();
        drop(restored_runtimes);
        drop(runtimes);

        let pane = only_pane(&restored_workspaces);
        assert_eq!(
            pane.agent_status(),
            crate::api::schema::AgentStatus::Working
        );
        let terminal = restored_terminals.values_mut().next().unwrap();
        assert!(terminal.detected_agent.is_none());
        assert!(terminal.ended_agent.is_none());
        assert_eq!(terminal.effective_agent_label(), Some("pi"));
        assert_eq!(
            terminal.effective_known_agent(),
            Some(crate::detect::Agent::Pi)
        );
        assert_eq!(terminal.state, AgentState::Working);
    }

    #[tokio::test]
    async fn restore_seeds_saved_pane_history_into_runtime() {
        let (snapshot, history) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());

        let (_workspaces, _terminals, runtimes) = restore(
            &snapshot,
            Some(&history),
            5,
            40,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            render_notify,
            render_dirty,
        );
        let runtime = runtimes
            .values()
            .next()
            .expect("restored runtime should exist");

        let restored_text = runtime.recent_unwrapped_text(10);
        assert!(
            restored_text.contains("RESTORED_HISTORY 👨‍👩‍👧 LINK"),
            "styled Unicode and hyperlink text should survive history replay"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    #[tokio::test]
    async fn restore_restores_a_claimed_starter_from_serialized_snapshot() {
        let (snapshot, _) = snapshot_with_saved_pane_history();
        let mut saved = serde_json::to_value(snapshot).unwrap();
        saved["workspaces"][0]["tabs"][0]["panes"]["0"]["claimed_starter"] =
            serde_json::json!({"pane_ref": "alpha/w1:p1"});
        let snapshot = super::super::snapshot::parse_snapshot(&saved.to_string()).unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let (_, terminals, runtimes) = restore(
            &snapshot,
            None,
            5,
            40,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        for (_, runtime) in runtimes {
            runtime.shutdown();
        }
        let terminal = terminals.values().next().unwrap();
        assert_eq!(
            terminal.claimed_starter.as_ref().unwrap().pane_ref,
            "alpha/w1:p1"
        );
        assert!(terminal.started_by.is_none());
    }

    #[tokio::test]
    async fn restore_keeps_history_from_snapshot_without_started_by() {
        use sha2::{Digest, Sha256};

        let (snapshot, mut history) = snapshot_with_saved_pane_history();
        let mut legacy = serde_json::to_value(snapshot).unwrap();
        legacy["workspaces"][0]["tabs"][0]["panes"]["0"]
            .as_object_mut()
            .unwrap()
            .remove("started_by");
        // Hash the old document before the current Rust type can supply any
        // defaults: this is the fingerprint its saved history carries.
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        history.layout_fingerprint = Some(format!("{:x}", Sha256::digest(legacy_json.as_bytes())));
        let snapshot = super::super::snapshot::parse_snapshot(&legacy_json).unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let (_, _, runtimes) = restore(
            &snapshot,
            Some(&history),
            5,
            40,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let restored_text = runtimes.values().next().unwrap().recent_unwrapped_text(10);
        for (_, runtime) in runtimes {
            runtime.shutdown();
        }
        assert!(
            restored_text.contains("RESTORED_HISTORY 👨‍👩‍👧 LINK"),
            "a snapshot without started_by must retain its saved history: {restored_text:?}"
        );
    }

    #[tokio::test]
    async fn restore_without_history_snapshot_keeps_pane_contents_empty() {
        let (snapshot, _history) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());

        let (_workspaces, _terminals, runtimes) = restore(
            &snapshot,
            None,
            5,
            40,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            render_notify,
            render_dirty,
        );
        let runtime = runtimes
            .values()
            .next()
            .expect("restored runtime should exist");

        assert!(
            !runtime
                .recent_unwrapped_text(10)
                .contains("RESTORED_HISTORY"),
            "pane history should not restore unless a history snapshot is supplied"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    #[tokio::test]
    async fn restore_rejects_history_from_another_layout_or_without_provenance() {
        for legacy in [false, true] {
            let (mut snapshot, history) = snapshot_with_saved_pane_history();
            let mut value = serde_json::to_value(history).unwrap();
            if legacy {
                value.as_object_mut().unwrap().remove("layout_fingerprint");
            } else {
                snapshot.workspaces[0].tabs[0]
                    .panes
                    .get_mut(&0)
                    .unwrap()
                    .cwd = std::env::temp_dir();
            }
            let history = serde_json::from_value(value).unwrap();
            let (events, _rx) = mpsc::channel(8);
            let (_, _, runtimes) = restore(
                &snapshot,
                Some(&history),
                5,
                80,
                4096,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let runtime = runtimes.values().next().unwrap();
            assert!(
                !runtime
                    .recent_unwrapped_text(10)
                    .contains("RESTORED_HISTORY"),
                "screen history must belong to the exact saved layout"
            );
            for (_, runtime) in runtimes {
                runtime.shutdown();
            }
        }
    }

    fn snapshot_with_saved_pane_history() -> (SessionSnapshot, SessionHistorySnapshot) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let mut panes = HashMap::new();
        panes.insert(
            0,
            super::super::snapshot::PaneSnapshot {
                ended_agent: None,
                ended_at: None,
                input_or_command_at: None,
                started_by: None,
                claimed_starter: None,
                session_reported: false,
                starter_label: None,
                cwd: cwd.clone(),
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
        let mut history = SessionHistorySnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            layout_fingerprint: None,
            workspaces: vec![WorkspaceHistorySnapshot {
                tabs: vec![super::super::snapshot::TabHistorySnapshot {
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneHistorySnapshot {
                            ansi: concat!(
                                "\x1b[31mRESTORED_HISTORY 👨‍👩‍👧\x1b[0m ",
                                "\x1b]8;;https://example.com\x1b\\LINK\x1b]8;;\x1b\\\r\n"
                            )
                            .to_string(),
                            lines: 1,
                        },
                    )]),
                }],
            }],
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd,
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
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
            collapsed_space_keys: Default::default(),
        };
        history.layout_fingerprint = super::super::snapshot::layout_fingerprint(&snapshot);
        (snapshot, history)
    }
}
