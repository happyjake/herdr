use std::path::PathBuf;

use crate::api::schema::{
    EventData, EventEnvelope, EventKind, ResponseResult, WorkspaceCloseParams,
    WorkspaceCreateParams, WorkspaceMoveBlockParams, WorkspaceMoveParams, WorkspaceRenameParams,
    WorkspaceReportMetadataParams, WorkspaceTarget,
};
use crate::app::App;

use super::super::api_helpers::{normalize_metadata_source, normalize_metadata_ttl};
use super::responses::{encode_error, encode_success};

impl App {
    pub(super) fn handle_workspace_list(&mut self, id: String) -> String {
        encode_success(
            id,
            ResponseResult::WorkspaceList {
                workspaces: self.workspace_list_info(),
            },
        )
    }

    pub(super) fn handle_workspace_get(&mut self, id: String, target: WorkspaceTarget) -> String {
        let Some(index) = self.parse_workspace_id(&target.workspace_id) else {
            return workspace_not_found(id, &target.workspace_id);
        };
        let Some(_) = self.state.workspaces.get(index) else {
            return workspace_not_found(id, &target.workspace_id);
        };

        encode_success(
            id,
            ResponseResult::WorkspaceInfo {
                workspace: self.workspace_info(index),
            },
        )
    }

    pub(super) fn handle_workspace_create(
        &mut self,
        id: String,
        params: WorkspaceCreateParams,
    ) -> String {
        let starter = match self.starter_for_create(
            params.claimed_starter,
            params.caller_pane_id.as_deref(),
            params.peer.as_ref(),
        ) {
            Ok(link) => link,
            Err(err) => return encode_error(id, &err.code, err.message),
        };
        let source_workspace_index = if params.cwd.is_some() {
            None
        } else {
            match params.source_workspace_id.as_deref() {
                Some(workspace_id) => match self
                    .parse_workspace_id(workspace_id)
                    .filter(|index| self.state.workspaces.get(*index).is_some())
                {
                    Some(index) => Some(index),
                    None => return workspace_not_found(id, workspace_id),
                },
                None => self.workspace_creation_source(),
            }
        };
        let cwd = params.cwd.map(PathBuf::from).unwrap_or_else(|| {
            source_workspace_index.map_or_else(
                || self.resolve_new_terminal_cwd(None),
                |index| self.resolved_new_workspace_cwd_from(index),
            )
        });
        let extra_env = match super::env::normalize_launch_env(params.env) {
            Ok(env) => env,
            Err((code, message)) => return encode_error(id, &code, message),
        };
        match self.create_workspace_with_launch_env(cwd, params.focus, extra_env) {
            Ok(index) => {
                self.set_workspace_root_starter(index, starter);
                if let Some(label) = params.label {
                    if let Some(workspace) = self.state.workspaces.get_mut(index) {
                        workspace.set_custom_name(label);
                        crate::logging::workspace_renamed(&workspace.id);
                    }
                }
                self.emit_workspace_open_events(index);
                encode_success(
                    id,
                    self.workspace_created_result(index)
                        .expect("new workspace should produce a complete create response"),
                )
            }
            Err(err) => encode_error(id, "workspace_create_failed", err.to_string()),
        }
    }

    pub(super) fn handle_workspace_focus(&mut self, id: String, target: WorkspaceTarget) -> String {
        let Some(index) = self.parse_workspace_id(&target.workspace_id) else {
            return workspace_not_found(id, &target.workspace_id);
        };
        if self.state.workspaces.get(index).is_none() {
            return workspace_not_found(id, &target.workspace_id);
        }
        self.state.switch_workspace(index);

        encode_success(
            id,
            ResponseResult::WorkspaceInfo {
                workspace: self.workspace_info(index),
            },
        )
    }

    pub(super) fn handle_workspace_rename(
        &mut self,
        id: String,
        params: WorkspaceRenameParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        let Some(previous_label) = self
            .state
            .workspaces
            .get(index)
            .map(|ws| ws.display_name_from(&self.state.terminals, &self.terminal_runtimes))
        else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if let Some(ws) = self.state.workspaces.get_mut(index) {
            ws.set_custom_name(params.label.clone());
            crate::logging::workspace_renamed(&ws.id);
        }
        self.schedule_session_save();
        if previous_label != params.label {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceRenamed,
                data: EventData::WorkspaceRenamed {
                    privacy: Default::default(),
                    workspace_id: self.public_workspace_id(index),
                    label: params.label,
                },
            });
            self.emit_workspace_updated(index);
        }

        encode_success(
            id,
            ResponseResult::WorkspaceInfo {
                workspace: self.workspace_info(index),
            },
        )
    }

    pub(super) fn handle_workspace_move(
        &mut self,
        id: String,
        params: WorkspaceMoveParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if self.state.workspaces.get(index).is_none() {
            return workspace_not_found(id, &params.workspace_id);
        }
        let insert_index = if self.has_hidden_workspaces() {
            self.visible_workspaces()
                .map(|(idx, _)| idx)
                .chain(std::iter::once(self.state.workspaces.len()))
                .nth(params.insert_index)
        } else {
            (params.insert_index <= self.state.workspaces.len()).then_some(params.insert_index)
        };
        let Some(insert_index) = insert_index else {
            return encode_error(
                id,
                "workspace_move_failed",
                format!("insert_index {} is out of bounds", params.insert_index),
            );
        };

        let workspace_id = self.public_workspace_id(index);
        let already_in_place = self.has_hidden_workspaces() && {
            let position = self
                .visible_workspaces()
                .take_while(|(idx, _)| *idx != index)
                .count();
            params.insert_index == position || params.insert_index == position + 1
        };
        let public_order_before =
            (!self.private_folders.is_empty()).then(|| self.public_workspace_order());
        let moved = !already_in_place && self.state.move_workspace(index, insert_index);
        let workspaces = self.workspace_list_info();
        if moved {
            let public_order_changed = public_order_before
                .as_deref()
                .is_none_or(|before| self.public_workspace_order_changed(before));
            let event_workspaces = if self.has_hidden_workspaces() {
                self.with_public_view(false, |app| app.workspace_list_info())
            } else {
                workspaces.clone()
            };
            let event = EventEnvelope {
                event: EventKind::WorkspaceMoved,
                data: EventData::WorkspaceMoved {
                    privacy: Default::default(),
                    workspace_id,
                    insert_index,
                    workspaces: event_workspaces,
                },
            };
            if public_order_changed {
                self.emit_event(event);
            } else {
                self.emit_desk_only_event(event);
            }
        }

        encode_success(id, ResponseResult::WorkspaceList { workspaces })
    }

    pub(super) fn handle_workspace_move_block(
        &mut self,
        id: String,
        params: WorkspaceMoveBlockParams,
    ) -> String {
        if params.workspace_ids.is_empty() {
            return encode_error(
                id,
                "workspace_move_block_failed",
                "workspace_ids must not be empty",
            );
        }

        let mut workspace_ids = Vec::with_capacity(params.workspace_ids.len());
        let mut seen_ids = std::collections::HashSet::new();
        for requested_id in &params.workspace_ids {
            let Some(index) = self.parse_workspace_id(requested_id) else {
                return workspace_not_found(id, requested_id);
            };
            let Some(workspace) = self.state.workspaces.get(index) else {
                return workspace_not_found(id, requested_id);
            };
            if !seen_ids.insert(workspace.id.clone()) {
                return encode_error(
                    id,
                    "workspace_move_block_failed",
                    format!("workspace {requested_id} appears more than once"),
                );
            }
            workspace_ids.push(workspace.id.clone());
        }

        let before_workspace_id = match params.before_workspace_id {
            Some(requested_id) => {
                let Some(index) = self.parse_workspace_id(&requested_id) else {
                    return workspace_not_found(id, &requested_id);
                };
                let Some(workspace) = self.state.workspaces.get(index) else {
                    return workspace_not_found(id, &requested_id);
                };
                if seen_ids.contains(&workspace.id) {
                    return encode_error(
                        id,
                        "workspace_move_block_failed",
                        "before_workspace_id must not be part of workspace_ids",
                    );
                }
                Some(workspace.id.clone())
            }
            None => None,
        };

        let already_in_place = self.has_hidden_workspaces() && {
            let mut current = self
                .visible_workspaces()
                .map(|(_, ws)| &ws.id)
                .skip_while(|id| *id != &workspace_ids[0]);
            workspace_ids.iter().all(|id| current.next() == Some(id))
                && current.next() == before_workspace_id.as_ref()
        };
        let public_order_before =
            (!self.private_folders.is_empty()).then(|| self.public_workspace_order());
        let moved = !already_in_place
            && self
                .state
                .move_workspace_block(&workspace_ids, before_workspace_id.as_deref());
        let workspaces = self.workspace_list_info();
        if moved {
            let public_order_changed = public_order_before
                .as_deref()
                .is_none_or(|before| self.public_workspace_order_changed(before));
            let event_workspaces = if self.has_hidden_workspaces() {
                self.with_public_view(false, |app| app.workspace_list_info())
            } else {
                workspaces.clone()
            };
            let event = EventEnvelope {
                event: EventKind::WorkspaceReordered,
                data: EventData::WorkspaceReordered {
                    privacy: Default::default(),
                    workspace_ids,
                    before_workspace_id,
                    workspaces: event_workspaces,
                },
            };
            if public_order_changed {
                self.emit_event(event);
            } else {
                self.emit_desk_only_event(event);
            }
        }

        encode_success(id, ResponseResult::WorkspaceList { workspaces })
    }

    pub(super) fn handle_workspace_report_metadata(
        &mut self,
        id: String,
        params: WorkspaceReportMetadataParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        let source = match normalize_metadata_source(params.source) {
            Ok(source) => source,
            Err(message) => return encode_error(id, "invalid_metadata_source", message),
        };
        let ttl = match normalize_metadata_ttl(params.ttl_ms) {
            Ok(ttl) => ttl,
            Err(message) => return encode_error(id, "invalid_metadata_ttl", message),
        };
        let tokens = match super::super::api_helpers::normalize_metadata_tokens(params.tokens) {
            Ok(tokens) => tokens,
            Err(message) => return encode_error(id, "invalid_metadata_token", message),
        };
        let Some(workspace) = self.state.workspaces.get_mut(index) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if !crate::metadata_tokens::sequence_is_fresh(
            &workspace.metadata_token_sequences,
            &source,
            params.seq,
        ) {
            return encode_success(id, ResponseResult::Ok {});
        }
        if workspace.metadata_tokens.key_count_after_patch(&tokens)
            > super::super::api_helpers::MAX_METADATA_TOKEN_KEYS_PER_RESOURCE
        {
            return encode_error(
                id,
                "metadata_token_limit",
                format!(
                    "workspace metadata may contain at most {} tokens",
                    super::super::api_helpers::MAX_METADATA_TOKEN_KEYS_PER_RESOURCE
                ),
            );
        }
        match crate::metadata_tokens::accept_sequence(
            &mut workspace.metadata_token_sequences,
            &source,
            params.seq,
        ) {
            Ok(true) => {}
            Ok(false) => return encode_success(id, ResponseResult::Ok {}),
            Err(()) => {
                return encode_error(
                    id,
                    "metadata_sequence_source_limit",
                    format!(
                        "workspace metadata may track at most {} sequenced sources",
                        crate::metadata_tokens::MAX_SEQUENCE_SOURCES
                    ),
                );
            }
        }
        let changed = workspace
            .metadata_tokens
            .patch(tokens, ttl, std::time::Instant::now());
        if changed {
            self.sync_agent_metadata_deadline();
            self.emit_workspace_token_updated(index);
        }
        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_workspace_close(
        &mut self,
        id: String,
        params: WorkspaceCloseParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return workspace_not_found(id, &params.workspace_id);
        };
        if self.state.workspaces.get(index).is_none() {
            return workspace_not_found(id, &params.workspace_id);
        }
        let close_indices = if params.close_group {
            self.state.workspace_group_close_indices(index)
        } else {
            self.state.workspace_close_indices(index)
        };
        if let Err(response) = self.require_restored_group_close_ready(&id, &close_indices) {
            return response;
        }
        if close_indices.len() >= 2 && !params.close_group {
            return encode_error(
                id,
                "workspace_group_close_required",
                "workspace has linked worktree workspaces; use --group (close_group=true in the API) to close the group",
            );
        }
        let closed_workspaces = close_indices
            .iter()
            .map(|index| {
                (
                    self.public_workspace_id(*index),
                    self.dual_workspace_info(*index),
                )
            })
            .collect::<Vec<_>>();
        let by = crate::api::schema::PaneCloseBy::Api;
        self.state.selected = index;
        self.remember_password_request_panes();
        self.state
            .close_workspaces_with(close_indices, Some(by), None);
        self.shutdown_detached_terminal_runtimes();
        for (workspace_id, workspace) in closed_workspaces {
            self.emit_workspace_closed(workspace_id, workspace);
        }

        encode_success(id, ResponseResult::Ok {})
    }

    fn workspace_list_info(&self) -> Vec<crate::api::schema::WorkspaceInfo> {
        self.visible_workspaces()
            .map(|(idx, _)| self.workspace_info(idx))
            .collect()
    }

    fn public_workspace_order(&self) -> Vec<String> {
        self.state
            .workspaces
            .iter()
            .filter(|ws| !ws.is_private())
            .map(|ws| ws.id.clone())
            .collect()
    }

    fn public_workspace_order_changed(&self, before: &[String]) -> bool {
        self.state
            .workspaces
            .iter()
            .filter(|ws| !ws.is_private())
            .map(|ws| ws.id.as_str())
            .ne(before.iter().map(String::as_str))
    }
}

fn workspace_not_found(id: String, workspace_id: &str) -> String {
    encode_error(
        id,
        "workspace_not_found",
        format!("workspace {workspace_id} not found"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::schema::{ErrorResponse, SuccessResponse},
        config::Config,
        workspace::Workspace,
    };

    // `new_cwd = follow` must anchor on the focused pane for every creation
    // surface. Splits and tabs already do; a new workspace must follow the
    // focused pane too, not the source workspace's first-tab root pane.
    #[tokio::test]
    async fn workspace_create_follows_focused_pane_cwd_not_first_tab_root() {
        use super::super::test_support::{exiting_test_command, shutdown_test_runtimes};
        use crate::config::ShellModeConfig;

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.default_shell = exiting_test_command().into();
        app.state.shell_mode = ShellModeConfig::NonLogin;
        app.state.workspaces = vec![Workspace::test_new("spaces")];
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.ensure_test_terminals();

        // Second tab becomes the focused pane, away from tab 1's root pane.
        let response = app.handle_tab_create(
            "tab".into(),
            crate::api::schema::TabCreateParams {
                caller_pane_id: None,
                claimed_starter: None,
                peer: None,
                workspace_id: None,
                cwd: None,
                focus: true,
                label: None,
                env: Default::default(),
            },
        );
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        // Drop runtimes so cwd resolution deterministically uses cached state.
        shutdown_test_runtimes(&mut app);

        let focused_cwd = std::env::temp_dir().join(format!(
            "herdr-ws-follow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&focused_cwd).unwrap();
        let ws = &app.state.workspaces[0];
        let root_cwd = ws.identity_cwd.clone();
        let focused_pane = ws.focused_pane_id().unwrap();
        assert_ne!(focused_pane, ws.tabs[0].root_pane);
        let terminal_id = ws.terminal_id(focused_pane).cloned().unwrap();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = focused_cwd.clone();

        let response = app.handle_workspace_create(
            "req".into(),
            WorkspaceCreateParams {
                caller_pane_id: None,
                claimed_starter: None,
                peer: None,
                source_workspace_id: None,
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorkspaceCreated { .. }
        ));
        let created_cwd = &app.state.workspaces[1].identity_cwd;
        assert_eq!(
            crate::worktree::canonical_or_original(created_cwd),
            crate::worktree::canonical_or_original(&focused_cwd)
        );
        assert_ne!(
            crate::worktree::canonical_or_original(created_cwd),
            crate::worktree::canonical_or_original(&root_cwd)
        );
        shutdown_test_runtimes(&mut app);
        let _ = std::fs::remove_dir_all(&focused_cwd);
    }

    #[tokio::test]
    async fn workspace_create_uses_explicit_source_workspace() {
        use super::super::test_support::{exiting_test_command, shutdown_test_runtimes};
        use crate::config::ShellModeConfig;

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.default_shell = exiting_test_command().into();
        app.state.shell_mode = ShellModeConfig::NonLogin;
        app.state.workspaces = vec![Workspace::test_new("first"), Workspace::test_new("source")];
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.ensure_test_terminals();
        shutdown_test_runtimes(&mut app);

        let source_cwd =
            std::env::temp_dir().join(format!("herdr-ws-explicit-source-{}", std::process::id()));
        std::fs::create_dir_all(&source_cwd).unwrap();
        let pane_id = app.state.workspaces[1].focused_pane_id().unwrap();
        let terminal_id = app.state.workspaces[1]
            .terminal_id(pane_id)
            .cloned()
            .unwrap();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = source_cwd.clone();
        let source_workspace_id = app.public_workspace_id(1);

        let response = app.handle_workspace_create(
            "req".into(),
            WorkspaceCreateParams {
                caller_pane_id: None,
                claimed_starter: None,
                peer: None,
                source_workspace_id: Some(source_workspace_id),
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorkspaceCreated { .. }
        ));
        assert_eq!(
            crate::worktree::canonical_or_original(&app.state.workspaces[2].identity_cwd),
            crate::worktree::canonical_or_original(&source_cwd)
        );

        let invalid = app.handle_workspace_create(
            "invalid".into(),
            WorkspaceCreateParams {
                caller_pane_id: None,
                claimed_starter: None,
                peer: None,
                source_workspace_id: Some("w_999".into()),
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            },
        );
        let error: ErrorResponse = serde_json::from_str(&invalid).unwrap();
        assert_eq!(error.error.code, "workspace_not_found");

        let captured = app.handle_workspace_create(
            "captured".into(),
            WorkspaceCreateParams {
                caller_pane_id: None,
                claimed_starter: None,
                peer: None,
                source_workspace_id: Some("w_999".into()),
                cwd: Some(source_cwd.display().to_string()),
                focus: false,
                label: None,
                env: Default::default(),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&captured).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorkspaceCreated { .. }
        ));
        assert_eq!(
            crate::worktree::canonical_or_original(&app.state.workspaces[3].identity_cwd),
            crate::worktree::canonical_or_original(&source_cwd)
        );
        shutdown_test_runtimes(&mut app);
        let _ = std::fs::remove_dir_all(&source_cwd);
    }

    fn app_with_linked_worktree() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("issue")];
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "herdr".into(),
            repo_root: "/repo/herdr".into(),
            checkout_path: "/repo/herdr-issue".into(),
            is_linked_worktree: true,
        });
        app
    }

    fn app_with_worktree_group() -> App {
        let mut app = app_with_linked_worktree();
        let mut parent = Workspace::test_new("parent");
        parent.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "herdr".into(),
            repo_root: "/repo/herdr".into(),
            checkout_path: "/repo/herdr".into(),
            is_linked_worktree: false,
        });
        app.state.workspaces.insert(0, parent);
        app.state.active = Some(1);
        app.state.selected = 1;
        app.state.mode = crate::app::Mode::Terminal;
        app
    }

    #[test]
    fn restored_group_close_waits_for_every_membership_before_mutating_state() {
        for method in ["workspace.close", "pane.close", "tab.close", "group"] {
            for pending_index in [0, 2] {
                for valid in [false, true] {
                    let mut app = app_with_worktree_group();
                    let parent = app.state.workspaces.remove(0);
                    let linked = app.state.workspaces.remove(0);
                    app.state = crate::app::AppState::test_with_adversarial_identity_state();
                    app.state.workspaces.insert(0, parent);
                    app.state.workspaces.push(linked);
                    app.state.confirm_close = false;
                    app.state.ensure_test_terminals();
                    app.state.assert_invariants_for_test();
                    let expected = app.state.workspaces[pending_index]
                        .worktree_space
                        .clone()
                        .unwrap();
                    let pending_id = app.state.workspaces[pending_index].id.clone();
                    app.pending_restored_worktree_spaces
                        .push((pending_id.clone(), expected.clone()));
                    let parent_pane = app.state.workspaces[0].tabs[0].root_pane;
                    let request = serde_json::json!({
                        "id": "req",
                        "method": if method == "group" { "workspace.close" } else { method },
                        "params": match method {
                            "pane.close" => serde_json::json!({"pane_id": app.public_pane_id(0, parent_pane).unwrap()}),
                            "tab.close" => serde_json::json!({"tab_id": app.public_tab_id(0, 0).unwrap()}),
                            _ => serde_json::json!({"workspace_id": app.public_workspace_id(0), "close_group": method == "group"}),
                        }
                    });
                    let before = app.workspace_list_info();
                    let response =
                        app.handle_api_request(serde_json::from_value(request.clone()).unwrap());
                    let response: ErrorResponse = serde_json::from_str(&response).unwrap();
                    assert_eq!(response.error.code, "worktree_operation_in_progress");
                    assert_eq!(app.workspace_list_info(), before);
                    assert!(app.state.terminal_runtime_shutdowns.is_empty());
                    assert!(app.event_hub.events_after(0).is_empty());
                    app.state.assert_invariants_for_test();

                    app.handle_internal_event(
                        crate::events::AppEvent::RestoredWorktreeSpaceChecked {
                            workspace_id: pending_id,
                            expected,
                            valid,
                        },
                    );
                    let response = app.handle_api_request(serde_json::from_value(request).unwrap());
                    if valid && method == "workspace.close" {
                        let response: ErrorResponse = serde_json::from_str(&response).unwrap();
                        assert_eq!(response.error.code, "workspace_group_close_required");
                    } else {
                        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
                        assert_eq!(app.state.workspaces.len(), if valid { 1 } else { 2 });
                    }
                    app.state.assert_invariants_for_test();
                }
            }
        }
    }

    #[test]
    fn restored_linked_workspace_can_close_while_its_validation_is_pending() {
        let mut app = app_with_worktree_group();
        let linked = &app.state.workspaces[1];
        app.pending_restored_worktree_spaces
            .push((linked.id.clone(), linked.worktree_space.clone().unwrap()));
        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: app.public_workspace_id(1),
                close_group: true,
            },
        );
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].display_name(), "parent");
    }

    #[test]
    fn api_workspace_close_parent_group_requires_explicit_group_intent() {
        for confirm_close in [true, false] {
            let mut app = app_with_worktree_group();
            app.state.confirm_close = confirm_close;
            let parent_id = app.public_workspace_id(0);
            let workspace_ids = app
                .state
                .workspaces
                .iter()
                .map(|workspace| workspace.id.clone())
                .collect::<Vec<_>>();

            let request: crate::api::schema::Request = serde_json::from_value(serde_json::json!({
                "id": "req",
                "method": "workspace.close",
                "params": { "workspace_id": parent_id }
            }))
            .unwrap();
            let response = app.handle_api_request(request);

            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"]["code"], "workspace_group_close_required");
            assert!(app.event_hub.events_after(0).is_empty());
            assert_eq!(app.state.mode, crate::app::Mode::Terminal);
            assert_eq!(app.state.active, Some(1));
            assert_eq!(app.state.selected, 1);
            assert_eq!(
                app.state
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.id.clone())
                    .collect::<Vec<_>>(),
                workspace_ids
            );
        }
    }

    #[test]
    fn duplicate_repo_parents_close_independently_unless_group_is_explicit() {
        for method in ["workspace.close", "pane.close", "tab.close", "group"] {
            for target_index in [1, 3] {
                let mut app = app_with_worktree_group();
                let parent = app.state.workspaces.remove(0);
                let linked = app.state.workspaces.remove(0);
                let mut duplicate = Workspace::test_new("duplicate");
                duplicate.worktree_space = parent.worktree_space.clone();
                app.state = crate::app::state::AppState::test_with_adversarial_identity_state();
                let focused_id = app.state.workspaces[0].id.clone();
                app.state.workspaces.extend([parent, linked, duplicate]);
                app.state.ensure_test_terminals();
                app.state.assert_invariants_for_test();
                let target_id = app.public_workspace_id(target_index);
                let target_pane = app.state.workspaces[target_index].tabs[0].root_pane;
                let target_terminal = app
                    .state
                    .terminal_id_for_pane(target_index, target_pane)
                    .unwrap();
                let closed_indices = if method == "group" {
                    vec![1, 2, 3]
                } else {
                    vec![target_index]
                };
                let closed_ids = closed_indices
                    .iter()
                    .map(|index| app.public_workspace_id(*index))
                    .collect::<Vec<_>>();
                let surviving_ids = app
                    .state
                    .workspaces
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !closed_indices.contains(index))
                    .map(|(_, workspace)| workspace.id.clone())
                    .collect::<Vec<_>>();
                let request = serde_json::json!({
                    "id": "req",
                    "method": if method == "group" { "workspace.close" } else { method },
                    "params": match method {
                        "pane.close" => serde_json::json!({"pane_id": app.public_pane_id(target_index, target_pane).unwrap()}),
                        "tab.close" => serde_json::json!({"tab_id": app.public_tab_id(target_index, 0).unwrap()}),
                        _ => serde_json::json!({"workspace_id": target_id, "close_group": method == "group"}),
                    }
                });

                let response = app.handle_api_request(serde_json::from_value(request).unwrap());
                let _: SuccessResponse = serde_json::from_str(&response).unwrap();

                assert_eq!(
                    app.state
                        .workspaces
                        .iter()
                        .map(|workspace| workspace.id.clone())
                        .collect::<Vec<_>>(),
                    surviving_ids
                );
                assert_eq!(
                    app.state.workspaces[app.state.active.unwrap()].id,
                    focused_id
                );
                assert!(!app.state.terminals.contains_key(&target_terminal));
                app.state.assert_invariants_for_test();
                let closed_events = app
                    .event_hub
                    .events_after(0)
                    .into_iter()
                    .filter_map(|(_, event)| match event.data {
                        EventData::WorkspaceClosed { workspace_id, .. } => Some(workspace_id),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(closed_events, closed_ids);
            }
        }
    }

    #[test]
    fn api_workspace_close_noncontiguous_group_preserves_adversarial_identity_state() {
        let mut app = app_with_worktree_group();
        let parent = app.state.workspaces.remove(0);
        let linked = app.state.workspaces.remove(0);
        app.state = crate::app::state::AppState::test_with_adversarial_identity_state();
        let survivor_id = app.state.workspaces[0].id.clone();
        app.state.workspaces.insert(0, parent);
        app.state.workspaces.push(linked);
        app.state.active = Some(1);
        app.state.selected = 1;
        app.state.mode = crate::app::Mode::Terminal;
        app.state.ensure_test_terminals();
        let closed_pane_ids = [0, 2].map(|index| app.state.workspaces[index].tabs[0].root_pane);
        let closed_terminal_ids = [0, 2].map(|index| {
            app.state
                .terminal_id_for_pane(index, app.state.workspaces[index].tabs[0].root_pane)
                .expect("closed workspace pane has a terminal")
        });
        for pane_id in closed_pane_ids {
            app.state.plugin_panes.insert(
                pane_id,
                crate::app::state::PluginPaneRecord {
                    plugin_id: "example.pane".into(),
                    entrypoint: "board".into(),
                },
            );
        }
        app.state.assert_invariants_for_test();

        let parent_id = app.public_workspace_id(0);
        let closed = [0, 2]
            .into_iter()
            .map(|index| (app.public_workspace_id(index), app.workspace_info(index)))
            .collect::<Vec<_>>();

        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: parent_id,
                close_group: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].id, survivor_id);
        for terminal_id in closed_terminal_ids {
            assert!(!app.state.terminals.contains_key(&terminal_id));
        }
        for pane_id in closed_pane_ids {
            assert!(!app.state.plugin_panes.contains_key(&pane_id));
        }
        assert!(app.state.terminal_runtime_shutdowns.is_empty());
        app.state.assert_invariants_for_test();
        let events = app.event_hub.events_after(0);
        assert_eq!(events.len(), closed.len());
        for ((_, event), (workspace_id, workspace)) in events.iter().zip(closed) {
            assert!(matches!(event.event, EventKind::WorkspaceClosed));
            assert!(matches!(
                &event.data,
                EventData::WorkspaceClosed {
                    workspace_id: closed_id,
                    workspace: Some(closed_workspace), .. } if closed_id == &workspace_id && closed_workspace == &workspace
            ));
        }
    }

    #[test]
    fn api_workspace_close_closes_linked_worktree_workspace_only() {
        let mut app = app_with_worktree_group();
        let linked_id = app.public_workspace_id(1);

        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: linked_id,
                close_group: true,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.workspaces[0].display_name(), "parent");
    }

    #[test]
    fn api_workspace_close_event_includes_final_worktree_snapshot() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = app_with_linked_worktree().state.workspaces;
        let workspace_id = app.state.workspaces[0].id.clone();

        let response = app.handle_workspace_close(
            "req".into(),
            WorkspaceCloseParams {
                workspace_id: workspace_id.clone(),
                close_group: false,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        let events = event_hub.events_after(0);
        assert!(events.iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceClosed {
                    workspace_id: closed_id,
                    workspace: Some(workspace), .. } if closed_id == &workspace_id
                    && workspace
                        .worktree
                        .as_ref()
                        .is_some_and(|worktree| worktree.is_linked_worktree)
            )
        }));
    }

    #[test]
    fn workspace_metadata_tokens_patch_clear_and_emit_snapshot() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one")];
        let workspace_id = app.public_workspace_id(0);

        for (tokens, expected) in [
            (
                std::collections::HashMap::from([
                    ("summary".into(), Some("reviewing auth".into())),
                    ("jj_status".into(), Some("2 changes".into())),
                ]),
                std::collections::HashMap::from([
                    ("summary".into(), "reviewing auth".into()),
                    ("jj_status".into(), "2 changes".into()),
                ]),
            ),
            (
                std::collections::HashMap::from([
                    ("summary".into(), Some("done".into())),
                    ("jj_status".into(), None),
                ]),
                std::collections::HashMap::from([("summary".into(), "done".into())]),
            ),
        ] {
            let response = app.handle_api_request(crate::api::schema::Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorkspaceReportMetadata(
                    WorkspaceReportMetadataParams {
                        workspace_id: workspace_id.clone(),
                        source: "user:test".into(),
                        tokens,
                        seq: None,
                        ttl_ms: None,
                    },
                ),
            });
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(success.result, ResponseResult::Ok {});
            assert_eq!(app.workspace_info(0).tokens, expected);
        }

        assert!(event_hub.events_after(0).iter().any(|(_, event)| matches!(
            &event.data,
            EventData::WorkspaceMetadataUpdated { workspace }
                if workspace.tokens.get("summary").map(String::as_str) == Some("done")
                    && !workspace.tokens.contains_key("jj_status")
        )));
    }

    #[test]
    fn workspace_token_ttl_expires_through_runtime_and_emits_update() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one")];
        let workspace_id = app.public_workspace_id(0);
        let response = app.handle_workspace_report_metadata(
            "req".into(),
            WorkspaceReportMetadataParams {
                workspace_id,
                source: "user:test".into(),
                tokens: std::collections::HashMap::from([(
                    "summary".into(),
                    Some("temporary".into()),
                )]),
                seq: None,
                ttl_ms: Some(1),
            },
        );
        let _: SuccessResponse = serde_json::from_str(&response).unwrap();
        let deadline = app.agent_metadata_deadline.expect("token deadline");

        app.expire_metadata_at(deadline, deadline);

        assert!(app.workspace_info(0).tokens.is_empty());
        assert!(event_hub.events_after(0).iter().any(|(_, event)| matches!(
            &event.data,
            EventData::WorkspaceMetadataUpdated { workspace } if workspace.tokens.is_empty()
        )));
    }

    #[test]
    fn api_workspace_move_reorders_workspaces() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![
            Workspace::test_new("one"),
            Workspace::test_new("two"),
            Workspace::test_new("three"),
        ];
        app.state.active = Some(0);
        app.state.selected = 0;
        let moved_id = app.public_workspace_id(0);

        let response = app.handle_workspace_move(
            "req".into(),
            WorkspaceMoveParams {
                workspace_id: moved_id.clone(),
                insert_index: 3,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        assert_eq!(workspaces[2].workspace_id, moved_id);
        assert_eq!(app.state.workspaces[2].display_name(), "one");
        let events = event_hub.events_after(0);
        assert!(events.iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceMoved {
                    workspace_id,
                    insert_index: 3,
                    workspaces, .. } if workspace_id == &moved_id
                    && workspaces[2].workspace_id == moved_id
            )
        }));
    }

    #[test]
    fn api_workspace_move_block_reorders_atomically() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![
            Workspace::test_new("child"),
            Workspace::test_new("normal"),
            Workspace::test_new("parent"),
            Workspace::test_new("tail"),
        ];
        let parent_id = app.public_workspace_id(2);
        let child_id = app.public_workspace_id(0);
        let tail_id = app.public_workspace_id(3);

        let response = app.handle_workspace_move_block(
            "req".into(),
            WorkspaceMoveBlockParams {
                workspace_ids: vec![parent_id.clone(), child_id.clone()],
                before_workspace_id: Some(tail_id.clone()),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        assert_eq!(
            app.state
                .workspaces
                .iter()
                .map(|workspace| workspace.display_name())
                .collect::<Vec<_>>(),
            ["normal", "parent", "child", "tail"]
        );
        assert_eq!(workspaces[1].workspace_id, parent_id);
        assert_eq!(workspaces[2].workspace_id, child_id);
        let events = event_hub.events_after(0);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1.data,
            EventData::WorkspaceReordered {
                workspace_ids,
                before_workspace_id,
                workspaces,
                ..
            } if workspace_ids.first() == Some(&parent_id)
                && workspace_ids.get(1) == Some(&child_id)
                && workspace_ids.len() == 2
                && before_workspace_id.as_deref() == Some(tail_id.as_str())
                && workspaces[1].workspace_id == parent_id
        ));
    }

    #[test]
    fn api_workspace_move_noop_does_not_emit_event() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one"), Workspace::test_new("two")];
        let moved_id = app.public_workspace_id(0);

        let response = app.handle_workspace_move(
            "req".into(),
            WorkspaceMoveParams {
                workspace_id: moved_id.clone(),
                insert_index: 1,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceList { workspaces } = success.result else {
            panic!("expected workspace list");
        };
        assert_eq!(workspaces[0].workspace_id, moved_id);
        assert!(event_hub.events_after(0).is_empty());
    }

    #[test]
    fn api_workspace_rename_emits_workspace_updated_and_skips_noop() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        app.state.workspaces = vec![Workspace::test_new("one")];
        app.state.ensure_test_terminals();
        let workspace_id = app.public_workspace_id(0);

        let response = app.handle_workspace_rename(
            "req_rename".into(),
            WorkspaceRenameParams {
                workspace_id: workspace_id.clone(),
                label: "renamed".into(),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorkspaceInfo { workspace } = success.result else {
            panic!("expected workspace info");
        };
        assert_eq!(workspace.label, "renamed");

        let events = event_hub.events_after(0);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0].1.data,
            EventData::WorkspaceRenamed {
                workspace_id: id,
                label, .. } if id == &workspace_id && label == "renamed"
        ));
        assert!(matches!(
            &events[1].1.data,
            EventData::WorkspaceUpdated { workspace }
                if workspace.workspace_id == workspace_id && workspace.label == "renamed"
        ));

        let last_seq = events.last().unwrap().0;
        let noop_response = app.handle_workspace_rename(
            "req_noop".into(),
            WorkspaceRenameParams {
                workspace_id,
                label: "renamed".into(),
            },
        );
        let noop_success: SuccessResponse = serde_json::from_str(&noop_response).unwrap();
        assert!(matches!(
            noop_success.result,
            ResponseResult::WorkspaceInfo { .. }
        ));
        assert!(event_hub.events_after(last_seq).is_empty());
    }

    /// A folder that is absolute on every platform; a reported one must be.
    fn test_cwd(name: &str) -> String {
        let drive = if cfg!(windows) { "C:" } else { "" };
        format!("{drive}/tmp/{name}")
    }

    #[test]
    fn debounced_pane_cwd_updates_coalesce_burst_and_emit_workspace_updated_on_default_label_drift()
    {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        let mut ws = Workspace::test_new("alpha");
        ws.custom_name = None;
        ws.identity_cwd = PathBuf::from(test_cwd("alpha"));
        ws.cached_identity_cwd = PathBuf::from(test_cwd("alpha"));
        ws.cached_auto_label = "alpha".into();
        let root_pane = ws.tabs[0].root_pane;
        app.state.workspaces = vec![ws];
        app.state.ensure_test_terminals();
        let terminal_id = app.state.workspaces[0].tabs[0]
            .terminal_id(root_pane)
            .unwrap()
            .clone();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = PathBuf::from(test_cwd("alpha"));
        app.seed_emitted_pane_and_workspace_facts();

        let workspace_id = app.public_workspace_id(0);
        let public_pane_id = app.public_pane_id(0, root_pane).unwrap();

        // Same cwd reports nothing.
        app.handle_internal_event(crate::events::AppEvent::TerminalCwdReported {
            pane_id: root_pane,
            cwd: PathBuf::from(test_cwd("alpha")),
        });
        assert!(app.pending_pane_cwd_updates.is_empty());
        assert!(!app.flush_due_pane_cwd_updates(
            std::time::Instant::now() + crate::app::PANE_CWD_EVENT_DEBOUNCE
        ));
        assert!(event_hub.events_after(0).is_empty());

        // Burst of two cwd changes within the debounce window coalesces into one
        // pane.updated and one workspace.updated for the final directory.
        app.handle_internal_event(crate::events::AppEvent::TerminalCwdReported {
            pane_id: root_pane,
            cwd: PathBuf::from(test_cwd("beta")),
        });
        app.handle_internal_event(crate::events::AppEvent::TerminalCwdReported {
            pane_id: root_pane,
            cwd: PathBuf::from(test_cwd("gamma")),
        });
        assert!(event_hub.events_after(0).is_empty());

        let due = app
            .next_pane_cwd_update_deadline()
            .expect("pending pane cwd update deadline");
        assert!(app.flush_due_pane_cwd_updates(due));

        let events = event_hub.events_after(0);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            &events[0].1.data,
            EventData::PaneUpdated { pane }
                if pane.pane_id == public_pane_id && pane.cwd.as_deref() == Some(test_cwd("gamma").as_str())
        ));
        assert!(matches!(
            &events[1].1.data,
            EventData::WorkspaceUpdated { workspace }
                if workspace.workspace_id == workspace_id && workspace.label == "gamma"
        ));
    }

    fn cwd_event_app() -> (App, crate::layout::PaneId, crate::api::EventHub) {
        let hub = crate::api::EventHub::default();
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            rx,
            hub.clone(),
        );
        let mut ws = Workspace::test_new("alpha");
        ws.custom_name = None;
        ws.identity_cwd = PathBuf::from(test_cwd("alpha"));
        ws.cached_identity_cwd = ws.identity_cwd.clone();
        ws.cached_auto_label = "alpha".into();
        let pane = ws.tabs[0].root_pane;
        app.state.workspaces = vec![ws];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        let terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(pane)
            .unwrap()
            .clone();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = PathBuf::from(test_cwd("alpha"));
        app.seed_emitted_pane_and_workspace_facts();
        (app, pane, hub)
    }

    fn report_cwd(app: &mut App, pane_id: crate::layout::PaneId, cwd: &str) {
        app.handle_internal_event(crate::events::AppEvent::TerminalCwdReported {
            pane_id,
            cwd: cwd.into(),
        });
    }

    #[test]
    fn pane_cwd_corrects_an_intervening_presentation_publication() {
        let (mut app, pane, hub) = cwd_event_app();
        report_cwd(&mut app, pane, &test_cwd("beta"));
        app.emit_pane_updated(0, pane);
        report_cwd(&mut app, pane, &test_cwd("alpha"));
        app.flush_due_pane_cwd_updates(
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        let cwds: Vec<_> = hub
            .events_after(0)
            .into_iter()
            .filter_map(|(_, event)| match event.data {
                EventData::PaneUpdated { pane } => pane.cwd,
                _ => None,
            })
            .collect();
        assert_eq!(cwds, [test_cwd("beta"), test_cwd("alpha")]);
    }

    #[test]
    fn pane_cwd_compares_reports_to_publication_after_restore() {
        let (mut app, pane, hub) = cwd_event_app();
        // The snapshot has sampled the live shell while restored terminal state is older.
        app.last_emitted_pane_cwds
            .insert(pane, PathBuf::from(test_cwd("beta")));
        report_cwd(&mut app, pane, &test_cwd("alpha"));
        app.flush_due_pane_cwd_updates(
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert!(hub
            .events_after(0)
            .iter()
            .any(|(_, event)| matches!(&event.data,
            EventData::PaneUpdated { pane } if pane.cwd.as_deref() == Some(test_cwd("alpha").as_str()))));
    }

    #[test]
    fn pane_cwd_continuous_reports_have_a_publication_ceiling() {
        let (mut app, pane, _) = cwd_event_app();
        let start = std::time::Instant::now();
        for index in 0..12 {
            report_cwd(&mut app, pane, &test_cwd(&format!("dir-{index}")));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let deadline = app.next_pane_cwd_update_deadline().unwrap();
        assert!(
            deadline <= start + std::time::Duration::from_millis(1050),
            "{deadline:?}"
        );
        assert!(app.flush_due_pane_cwd_updates(deadline));
    }

    #[test]
    fn workspace_label_reconciles_only_dirty_workspaces() {
        let (mut app, pane, hub) = cwd_event_app();
        let mut unrelated = Workspace::test_new("unrelated");
        unrelated.custom_name = None;
        app.state.workspaces.push(unrelated);
        app.state.ensure_test_terminals();
        app.seed_emitted_pane_and_workspace_facts();
        let other_id = app.public_workspace_id(1);
        let other = &app.state.workspaces[1].tabs[0];
        let terminal = other.terminal_id(other.root_pane).unwrap().clone();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = test_cwd("unobserved").into();
        report_cwd(&mut app, pane, &test_cwd("beta"));
        app.flush_due_pane_cwd_updates(
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert!(!hub
            .events_after(0)
            .iter()
            .any(|(_, event)| matches!(&event.data,
            EventData::WorkspaceUpdated { workspace } if workspace.workspace_id == other_id)));
        assert!(hub
            .events_after(0)
            .iter()
            .any(|(_, event)| matches!(&event.data,
            EventData::WorkspaceUpdated { workspace } if workspace.label == "beta")));
    }

    #[test]
    fn workspace_label_first_tab_reorder_wakes_headless_reconciliation() {
        let (mut app, _, hub) = cwd_event_app();
        app.state.workspaces[0].test_add_tab(None);
        let second_pane = app.state.workspaces[0].tabs[1].root_pane;
        app.state.ensure_test_terminals();
        let terminal = app.state.workspaces[0].tabs[1]
            .terminal_id(second_pane)
            .unwrap()
            .clone();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = test_cwd("beta").into();
        app.seed_emitted_pane_and_workspace_facts();
        let tab_id = app.public_tab_id(0, 1).unwrap();
        app.handle_tab_move(
            "move".into(),
            crate::api::schema::TabMoveParams {
                tab_id,
                insert_index: 0,
            },
        );
        assert_eq!(app.state.workspaces[0].tabs[0].root_pane, second_pane);
        let deadline = app.next_headless_loop_deadline_with_git_refresh(
            std::time::Instant::now(),
            false,
            false,
        );
        assert!(
            deadline.is_some(),
            "headless loop must wake without git refresh"
        );
        app.flush_due_pane_cwd_updates(
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert!(hub
            .events_after(0)
            .iter()
            .any(|(_, event)| matches!(&event.data,
            EventData::WorkspaceUpdated { workspace } if workspace.label == "beta")));
    }

    #[test]
    fn workspace_label_root_close_and_exit_reconcile_without_cwd_reports() {
        for exit in [false, true] {
            let (mut app, root, hub) = cwd_event_app();
            let survivor =
                app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            app.state.ensure_test_terminals();
            let terminal = app.state.workspaces[0].tabs[0]
                .terminal_id(survivor)
                .unwrap()
                .clone();
            app.state.terminals.get_mut(&terminal).unwrap().cwd = test_cwd("beta").into();
            app.seed_emitted_pane_and_workspace_facts();
            if exit {
                app.handle_internal_event(crate::events::AppEvent::PaneDied {
                    pane_id: root,
                    exit_reason: crate::platform::ChildExitReason::Exited,
                });
            } else {
                let pane_id = app.public_pane_id(0, root).unwrap();
                app.close_pane(
                    "close".into(),
                    &crate::api::schema::PaneCloseParams::new(pane_id),
                )
                .unwrap();
            }
            assert_eq!(app.state.workspaces[0].tabs[0].root_pane, survivor);
            assert!(app.pending_pane_cwd_updates.is_empty());
            assert!(app
                .next_headless_loop_deadline_with_git_refresh(
                    std::time::Instant::now(),
                    false,
                    false
                )
                .is_some());
            app.flush_due_pane_cwd_updates(
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert!(hub
                .events_after(0)
                .iter()
                .any(|(_, event)| matches!(&event.data,
                EventData::WorkspaceUpdated { workspace } if workspace.label == "beta")));
            app.state.assert_invariants_for_test();
        }
    }

    #[test]
    fn workspace_label_first_tab_close_and_exit_reconcile_without_cwd_reports() {
        for exit in [false, true] {
            let (mut app, root, hub) = cwd_event_app();
            app.state.workspaces[0].test_add_tab(None);
            let second = app.state.workspaces[0].tabs[1].root_pane;
            app.state.ensure_test_terminals();
            let terminal = app.state.workspaces[0].tabs[1]
                .terminal_id(second)
                .unwrap()
                .clone();
            app.state.terminals.get_mut(&terminal).unwrap().cwd = test_cwd("beta").into();
            app.seed_emitted_pane_and_workspace_facts();
            if exit {
                app.handle_internal_event(crate::events::AppEvent::PaneDied {
                    pane_id: root,
                    exit_reason: crate::platform::ChildExitReason::Exited,
                });
            } else {
                let tab_id = app.public_tab_id(0, 0).unwrap();
                let response =
                    app.handle_tab_close("close".into(), crate::api::schema::TabTarget { tab_id });
                let _: SuccessResponse = serde_json::from_str(&response).unwrap();
            }
            assert_eq!(app.state.workspaces[0].tabs[0].root_pane, second);
            app.flush_due_pane_cwd_updates(
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert!(hub
                .events_after(0)
                .iter()
                .any(|(_, event)| matches!(&event.data,
                EventData::WorkspaceUpdated { workspace } if workspace.label == "beta")));
            app.state.assert_invariants_for_test();
        }
    }

    #[tokio::test]
    async fn workspace_label_reconciliation_performs_no_cwd_walks() {
        for workspaces in [1, 15] {
            let (mut app, _, hub) = cwd_event_app();
            for _ in 1..workspaces {
                let mut ws = Workspace::test_new("other");
                ws.custom_name = None;
                app.state.workspaces.push(ws);
            }
            app.state.ensure_test_terminals();
            for ws in &app.state.workspaces {
                let tab = &ws.tabs[0];
                let terminal_id = tab.terminal_id(tab.root_pane).unwrap().clone();
                let (runtime, _rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
                app.terminal_runtimes.insert(terminal_id, runtime);
            }
            app.seed_emitted_pane_and_workspace_facts();
            let root = &app.state.workspaces[0].tabs[0];
            let terminal = root.terminal_id(root.root_pane).unwrap().clone();
            app.state.terminals.get_mut(&terminal).unwrap().cwd = test_cwd("beta").into();
            let id = app.public_workspace_id(0);
            app.mark_workspace_label_dirty(&id, std::time::Instant::now());
            // The real projection must exercise the counter before trusting its zero.
            app.workspace_info(0);
            assert!(crate::pane::take_cwd_walk_count() > 0);
            app.emit_due_workspace_label_updates(std::time::Instant::now());
            assert_eq!(crate::pane::take_cwd_walk_count(), 0);
            let events = hub.events_after(0);
            assert_eq!(events.len(), 1);
            assert!(
                matches!(&events[0].1.data, EventData::WorkspaceUpdated { workspace } if workspace.label == "beta")
            );
        }
    }

    #[test]
    fn git_status_refresh_emits_workspace_updated_when_auto_label_changes() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            event_hub.clone(),
        );
        let mut ws = Workspace::test_new("subdir");
        ws.custom_name = None;
        ws.identity_cwd = PathBuf::from("/tmp/repo/subdir");
        ws.cached_identity_cwd = PathBuf::from("/tmp/repo/subdir");
        ws.cached_auto_label = "subdir".into();
        let root_pane = ws.tabs[0].root_pane;
        app.state.workspaces = vec![ws];
        app.state.ensure_test_terminals();
        let terminal_id = app.state.workspaces[0].tabs[0]
            .terminal_id(root_pane)
            .unwrap()
            .clone();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = PathBuf::from("/tmp/repo/subdir");
        app.seed_emitted_pane_and_workspace_facts();
        let workspace_id = app.public_workspace_id(0);

        app.handle_internal_event_with_render_impact(crate::events::AppEvent::GitStatusRefreshed {
            results: vec![crate::workspace::WorkspaceGitStatus {
                workspace_id: workspace_id.clone(),
                resolved_identity_cwd: PathBuf::from("/tmp/repo/subdir"),
                status_cache_key: PathBuf::from("/tmp/repo"),
                demand: crate::workspace::GitStatusRefreshDemand::ALL,
                auto_label: "repo".into(),
                branch: Some("main".into()),
                ahead_behind: None,
                space: None,
            }],
            cache_updates: Vec::new(),
        });

        let events = event_hub.events_after(0);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            &events[0].1.data,
            EventData::WorkspaceUpdated { workspace }
                if workspace.workspace_id == workspace_id && workspace.label == "repo"
        ));
    }
}
