use std::path::PathBuf;

use super::{api_helpers::pane_agent_status, App, Mode};
use crate::api::schema::{EventData, EventEnvelope, EventKind};
use crate::pane::AgentStatusProjection;
use crate::{config::NewTerminalCwdConfig, workspace::Workspace};

pub(crate) fn resolve_new_terminal_cwd(
    policy: &NewTerminalCwdConfig,
    follow_cwd: Option<PathBuf>,
) -> PathBuf {
    match policy {
        NewTerminalCwdConfig::Follow => follow_cwd
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/")),
        NewTerminalCwdConfig::Home => std::env::var_os("HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/")),
        NewTerminalCwdConfig::Current => {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
        }
        NewTerminalCwdConfig::Path(path) => crate::worktree::expand_tilde_path(path),
    }
}

pub(super) fn launch_cwd_for_terminal(
    terminal_id: &crate::terminal::TerminalId,
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &crate::terminal::TerminalRuntimeRegistry,
) -> Option<PathBuf> {
    terminal_runtimes
        .get(terminal_id)
        .and_then(|runtime| runtime.follow_cwd())
        .or_else(|| {
            terminals
                .get(terminal_id)
                .map(|terminal| terminal.cwd.clone())
        })
}

impl App {
    pub(super) fn seed_cwd_from_workspace(&self, ws_idx: usize) -> Option<PathBuf> {
        self.state
            .workspaces
            .get(ws_idx)
            .filter(|ws| !ws.is_private())?
            .resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)
    }

    pub(super) fn launch_cwd_for_pane_in_workspace(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<PathBuf> {
        let workspace = self.state.workspaces.get(ws_idx)?;
        if workspace.is_private() {
            return None;
        }
        let tab = workspace
            .tabs
            .get(workspace.find_tab_index_for_pane(pane_id)?)?;
        launch_cwd_for_terminal(
            tab.terminal_id(pane_id)?,
            &self.state.terminals,
            &self.terminal_runtimes,
        )
    }

    pub(super) fn focused_pane_cwd_in_workspace(&self, ws_idx: usize) -> Option<PathBuf> {
        let pane_id = self.state.workspaces.get(ws_idx)?.focused_pane_id()?;
        self.launch_cwd_for_pane_in_workspace(ws_idx, pane_id)
    }

    pub(super) fn resolve_new_terminal_cwd(&self, follow_cwd: Option<PathBuf>) -> PathBuf {
        resolve_new_terminal_cwd(&self.state.new_terminal_cwd, follow_cwd)
    }

    pub(crate) fn resolved_new_workspace_cwd_from(&self, ws_idx: usize) -> PathBuf {
        let tab_idx = self
            .state
            .workspaces
            .get(ws_idx)
            .map(crate::workspace::Workspace::active_tab_index);
        self.resolved_new_workspace_cwd_from_tab(ws_idx, tab_idx)
    }

    pub(crate) fn resolved_new_workspace_cwd_from_tab(
        &self,
        ws_idx: usize,
        tab_idx: Option<usize>,
    ) -> PathBuf {
        let follow_cwd = tab_idx
            .and_then(|tab_idx| self.state.workspaces.get(ws_idx)?.tabs.get(tab_idx))
            .map(|tab| tab.layout.focused())
            .and_then(|pane_id| self.launch_cwd_for_pane_in_workspace(ws_idx, pane_id))
            .or_else(|| self.seed_cwd_from_workspace(ws_idx));
        self.resolve_new_terminal_cwd(follow_cwd)
    }

    pub(super) fn workspace_creation_source(&self) -> Option<usize> {
        if self.state.mode == Mode::Navigate
            && self.state.workspaces.get(self.state.selected).is_some()
            && self.workspace_visible(self.state.selected)
        {
            return Some(self.state.selected);
        }

        self.request_active_workspace().or_else(|| {
            self.state
                .workspaces
                .get(self.state.selected)
                .filter(|_| self.workspace_visible(self.state.selected))
                .map(|_| self.state.selected)
        })
    }

    pub(crate) fn create_workspace_with_options(
        &mut self,
        initial_cwd: PathBuf,
        focus: bool,
    ) -> std::io::Result<usize> {
        self.create_workspace_with_launch_env(initial_cwd, focus, Vec::new())
    }

    pub(crate) fn create_workspace_with_launch_env(
        &mut self,
        initial_cwd: PathBuf,
        focus: bool,
        extra_env: Vec<(String, String)>,
    ) -> std::io::Result<usize> {
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let (ws, terminal, runtime) = Workspace::new_with_extra_env(
            initial_cwd,
            rows,
            cols,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.state.host_terminal_appearance,
            crate::pane::PaneShellConfig::new(&self.state.default_shell, self.state.shell_mode),
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
            extra_env,
        )?;
        self.terminal_runtimes.insert(terminal.id.clone(), runtime);
        self.state.terminals.insert(terminal.id.clone(), terminal);
        self.state.workspaces.push(ws);
        let idx = self.state.workspaces.len() - 1;
        self.state
            .remove_alias_shadowed_by_new_pane(self.state.workspaces[idx].tabs[0].root_pane);
        let workspace_id = self.state.workspaces[idx].id.clone();
        let root_pane = self.state.workspaces[idx].tabs[0].root_pane.raw();
        crate::logging::workspace_created(&workspace_id, root_pane);
        if focus || self.state.active.is_none() {
            self.state.switch_workspace(idx);
            self.state.mode = Mode::Terminal;
        }
        self.schedule_session_save();
        Ok(idx)
    }

    pub(super) fn collect_panes_for_workspace(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<crate::api::schema::PaneInfo>, (String, String)> {
        self.collect_panes_for_workspace_with_status(workspace_id, AgentStatusProjection::Reported)
    }

    pub(super) fn collect_panes_for_workspace_with_status(
        &self,
        workspace_id: Option<&str>,
        projection: AgentStatusProjection,
    ) -> Result<Vec<crate::api::schema::PaneInfo>, (String, String)> {
        if let Some(workspace_id) = workspace_id {
            let Some(ws_idx) = self.parse_workspace_id(workspace_id) else {
                return Err((
                    "workspace_not_found".into(),
                    format!("workspace {workspace_id} not found"),
                ));
            };
            let Some(ws) = self.state.workspaces.get(ws_idx) else {
                return Err((
                    "workspace_not_found".into(),
                    format!("workspace {workspace_id} not found"),
                ));
            };
            Ok(ws
                .tabs
                .iter()
                .flat_map(|tab| tab.layout.pane_ids().into_iter())
                .filter_map(|pane_id| self.pane_info_with_status(ws_idx, pane_id, projection))
                .collect())
        } else {
            Ok(self
                .visible_workspaces()
                .flat_map(|(ws_idx, ws)| {
                    ws.tabs
                        .iter()
                        .flat_map(|tab| tab.layout.pane_ids().into_iter())
                        .filter_map(move |pane_id| {
                            self.pane_info_with_status(ws_idx, pane_id, projection)
                        })
                })
                .collect())
        }
    }

    pub(super) fn tab_info(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<crate::api::schema::TabInfo> {
        self.tab_info_with_status(ws_idx, tab_idx, AgentStatusProjection::Reported)
    }

    pub(super) fn tab_info_with_status(
        &self,
        ws_idx: usize,
        tab_idx: usize,
        projection: AgentStatusProjection,
    ) -> Option<crate::api::schema::TabInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab = ws.tabs.get(tab_idx)?;
        let agent_status = tab.agent_status_from(&self.state.terminals, projection);
        Some(crate::api::schema::TabInfo {
            private: ws.is_private(),
            tab_id: self.public_tab_id(ws_idx, tab_idx)?,
            workspace_id: self.public_workspace_id(ws_idx),
            number: tab.number,
            label: ws.tab_display_name(tab_idx)?,
            focused: self.request_active_workspace() == Some(ws_idx) && ws.active_tab == tab_idx,
            pane_count: tab.panes.len(),
            agent_status,
        })
    }

    pub(crate) fn emit_workspace_open_events(&mut self, ws_idx: usize) {
        let workspace_info = self.workspace_info(ws_idx);
        let Some(tab) = self.tab_info(ws_idx, 0) else {
            return;
        };
        let Some(root_pane) = self.root_pane_info(ws_idx, 0) else {
            return;
        };
        self.emit_event(EventEnvelope {
            event: EventKind::WorkspaceCreated,
            data: EventData::WorkspaceCreated {
                workspace: workspace_info,
            },
        });
        self.emit_tab_and_pane_created_events(tab, root_pane);
        self.emit_layout_updated_event(ws_idx, 0);
    }

    pub(crate) fn emit_tab_created_events(&mut self, ws_idx: usize, tab_idx: usize) {
        let Some(tab) = self.tab_info(ws_idx, tab_idx) else {
            return;
        };
        let Some(root_pane) = self.root_pane_info(ws_idx, tab_idx) else {
            return;
        };
        self.emit_tab_and_pane_created_events(tab, root_pane);
        self.emit_layout_updated_event(ws_idx, tab_idx);
    }

    fn emit_tab_and_pane_created_events(
        &mut self,
        tab: crate::api::schema::TabInfo,
        root_pane: crate::api::schema::PaneInfo,
    ) {
        self.emit_event(EventEnvelope {
            event: EventKind::TabCreated,
            data: EventData::TabCreated { tab },
        });
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: root_pane },
        });
    }

    pub(super) fn workspace_created_result(
        &self,
        ws_idx: usize,
    ) -> Option<crate::api::schema::ResponseResult> {
        Some(crate::api::schema::ResponseResult::WorkspaceCreated {
            workspace: self.workspace_info(ws_idx),
            tab: self.tab_info(ws_idx, 0)?,
            root_pane: self.root_pane_info(ws_idx, 0)?,
        })
    }

    pub(super) fn tab_created_result(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<crate::api::schema::ResponseResult> {
        Some(crate::api::schema::ResponseResult::TabCreated {
            tab: self.tab_info(ws_idx, tab_idx)?,
            root_pane: self.root_pane_info(ws_idx, tab_idx)?,
        })
    }

    pub(super) fn root_pane_info(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<crate::api::schema::PaneInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab = ws.tabs.get(tab_idx)?;
        self.pane_info(ws_idx, tab.root_pane)
    }

    pub(super) fn pane_info(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<crate::api::schema::PaneInfo> {
        self.pane_info_with_status(ws_idx, pane_id, AgentStatusProjection::Reported)
    }

    pub(super) fn pane_info_with_status(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        projection: AgentStatusProjection,
    ) -> Option<crate::api::schema::PaneInfo> {
        let mut pane = self.pane_metadata_with_status(ws_idx, pane_id, projection)?;
        pane.password_requests = self.password_requests.for_terminal(&pane.terminal_id);
        pane.password_graces = self
            .password_requests
            .graces_for_terminal(&pane.terminal_id);
        pane.far_shell = self
            .password_requests
            .prompts
            .far_shell(&pane.terminal_id)
            .cloned();
        let runtime =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id);
        pane.mouse_tracking = runtime.is_some_and(|runtime| runtime.mouse_reporting_enabled());
        pane.alternate_screen = runtime.is_some_and(|runtime| runtime.alternate_screen_active());
        pane.scroll = runtime
            .and_then(|runtime| runtime.scroll_metrics())
            .map(|metrics| crate::api::schema::PaneScrollInfo {
                offset_from_bottom: metrics.offset_from_bottom as u64,
                max_offset_from_bottom: metrics.max_offset_from_bottom as u64,
                viewport_rows: metrics.viewport_rows as u64,
            });
        Some(pane)
    }

    /// Internal projection only: runtime fields are placeholders here.
    /// This value must not be serialized as a public response; pane_info
    /// fills scroll, mouse tracking, active-screen state, requests and graces
    /// for API callers.
    pub(super) fn pane_metadata_with_status(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        projection: AgentStatusProjection,
    ) -> Option<crate::api::schema::PaneInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let pane = ws.pane_state(pane_id)?;
        let terminal = self.state.terminals.get(&pane.attached_terminal_id)?;
        let tab_idx = ws.find_tab_index_for_pane(pane_id)?;
        let focused = self.request_active_workspace() == Some(ws_idx)
            && ws.active_tab == tab_idx
            && ws
                .focused_pane_id()
                .is_some_and(|focused| focused == pane_id);
        let presentation = terminal.effective_presentation();
        // Read the status and its date together so the reported pair can never
        // date one status with another one's time.
        let (agent_status, agent_status_changed_at) = projection.pair(
            pane,
            pane_agent_status(terminal.state, pane.seen),
            crate::pane::unix_now_secs(),
        );
        let private = ws.private_pane();
        let public_id = self.public_pane_id(ws_idx, pane_id)?;
        // The live desktop projection never publishes API references.
        let pane_ref = match projection {
            AgentStatusProjection::Reported if private.is_none() => self
                .server_reach
                .as_ref()
                .and_then(|reach| reach.pane_ref(&public_id)),
            _ => None,
        };
        Some(crate::api::schema::PaneInfo {
            private: private.is_some(),
            private_rig: private.map(|p| p.rig.clone()),
            private_instance: private.map(|p| p.public_instance.clone()),
            pane_ref,
            pane_id: public_id,
            terminal_id: terminal.id.to_string(),
            workspace_id: self.public_workspace_id(ws_idx),
            tab_id: self.public_tab_id(ws_idx, tab_idx)?,
            focused,
            cwd: ws.tabs[tab_idx]
                .cwd_for_pane(pane_id, &self.state.terminals, &self.terminal_runtimes)
                .map(|cwd| cwd.display().to_string()),
            foreground_cwd: ws.tabs[tab_idx]
                .foreground_cwd_for_pane(pane_id, &self.terminal_runtimes)
                .map(|cwd| cwd.display().to_string()),
            restore_error: terminal.restore_error.clone(),
            label: terminal.manual_label.clone(),
            agent: terminal.effective_agent_label().map(str::to_string),
            ended_agent: terminal.ended_agent.clone(),
            input_or_command_at: Some(
                self.terminal_runtimes
                    .get(&terminal.id)
                    .map_or(terminal.input_or_command_at, |runtime| {
                        runtime.input_or_command_at()
                    }),
            ),
            title: presentation.title,
            terminal_title: terminal.terminal_title.clone(),
            terminal_title_stripped: terminal.terminal_title_stripped(),
            display_agent: presentation.display_agent,
            agent_status,
            completion_seq: terminal.last_agent_completion_seq.map(|seq| {
                if self.public_request {
                    seq.saturating_sub(terminal.public_sequence_offsets[1])
                } else {
                    seq
                }
            }),
            state_labels: presentation.state_labels,
            tokens: terminal.metadata_tokens.values(),
            agent_session: terminal_agent_session_info(terminal),
            scroll: None,
            mouse_tracking: false,
            alternate_screen: false,
            agent_status_changed_at,
            pinned: terminal.pinned,
            started_by: terminal.started_by.clone(),
            claimed_starter: terminal.claimed_starter.clone(),
            flag: terminal.flag.clone(),
            password_requests: Vec::new(),
            password_graces: Vec::new(),
            far_shell: None,
            label_source: terminal.label_source,
            label_at: terminal.label_at,
            name_kept_through: terminal.name_kept_through.clone(),
            revision: terminal.revision,
        })
    }

    pub(super) fn lookup_runtime(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<(&crate::terminal::TerminalRuntime, String)> {
        let runtime =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)?;
        Some((runtime, self.public_workspace_id(ws_idx)))
    }

    pub(super) fn lookup_runtime_sender(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<&crate::terminal::TerminalRuntime> {
        self.state
            .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
    }

    pub(super) fn workspace_info(&self, index: usize) -> crate::api::schema::WorkspaceInfo {
        self.workspace_info_with_status(index, AgentStatusProjection::Reported)
    }

    pub(super) fn dual_workspace_info(&mut self, index: usize) -> DualWorkspaceInfo {
        let label = self.state.workspaces[index]
            .display_name_from(&self.state.terminals, &self.terminal_runtimes);
        self.dual_workspace_info_with_label(index, AgentStatusProjection::Reported, label)
    }

    pub(super) fn dual_workspace_info_with_label(
        &mut self,
        index: usize,
        projection: AgentStatusProjection,
        label: String,
    ) -> DualWorkspaceInfo {
        if self.private_folders.is_empty() {
            let info = self.workspace_info_with_label(index, projection, label);
            return DualWorkspaceInfo {
                desk: info.clone(),
                public: info,
            };
        }
        let desk = self.with_public_view(false, |app| {
            app.workspace_info_with_label(index, projection, label.clone())
        });
        let public = self.with_public_view(true, |app| {
            app.workspace_info_with_label(index, projection, label)
        });
        DualWorkspaceInfo { desk, public }
    }

    pub(super) fn workspace_info_with_status(
        &self,
        index: usize,
        projection: AgentStatusProjection,
    ) -> crate::api::schema::WorkspaceInfo {
        let label = self.state.workspaces[index]
            .display_name_from(&self.state.terminals, &self.terminal_runtimes);
        self.workspace_info_with_label(index, projection, label)
    }

    pub(super) fn workspace_info_with_label(
        &self,
        index: usize,
        projection: AgentStatusProjection,
        label: String,
    ) -> crate::api::schema::WorkspaceInfo {
        let ws = &self.state.workspaces[index];
        let agent_status = ws.agent_status_from(&self.state.terminals, projection);
        crate::api::schema::WorkspaceInfo {
            private: ws.is_private(),
            workspace_id: self.public_workspace_id(index),
            number: if self.has_hidden_workspaces() {
                self.visible_workspaces()
                    .take_while(|(idx, _)| *idx < index)
                    .count()
                    + 1
            } else {
                index + 1
            },
            label,
            focused: self.request_active_workspace() == Some(index),
            pane_count: ws.public_pane_numbers.len(),
            tab_count: ws.tabs.len(),
            active_tab_id: self.public_tab_id(index, ws.active_tab).unwrap_or_else(|| {
                crate::workspace::public_tab_id_for_number(&ws.id, ws.active_tab + 1)
            }),
            agent_status,
            tokens: ws.metadata_tokens.values(),
            worktree: ws
                .worktree_space()
                .map(|space| crate::api::schema::WorkspaceWorktreeInfo {
                    repo_key: space.key.clone(),
                    repo_name: space.label.clone(),
                    repo_root: space.repo_root.display().to_string(),
                    checkout_path: space.checkout_path.display().to_string(),
                    is_linked_worktree: space.is_linked_worktree,
                }),
        }
    }
}

pub(super) struct DualWorkspaceInfo {
    pub(super) desk: crate::api::schema::WorkspaceInfo,
    pub(super) public: crate::api::schema::WorkspaceInfo,
}

pub(crate) fn terminal_agent_session_info(
    terminal: &crate::terminal::TerminalState,
) -> Option<crate::api::schema::AgentSessionInfo> {
    if let Some(authority) = terminal.hook_authority.as_ref() {
        if let Some(session_ref) = authority.session_ref.as_ref() {
            return Some(crate::api::schema::AgentSessionInfo {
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
        .map(|session| crate::api::schema::AgentSessionInfo {
            source: session.source.clone(),
            agent: session.agent.clone(),
            kind: session.session_ref.kind,
            value: session.session_ref.value.clone(),
            record_path: session.session_ref.record_path.clone(),
        })
}
