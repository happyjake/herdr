use super::responses::{encode_error, encode_success};
use crate::api::private_panes::unavailable;
use crate::api::private_panes::{PrivatePane, PrivateRig};
use crate::api::schema::{PrivateSpawnParams, ResponseResult};
use crate::app::{App, Mode};

pub(super) fn refused(id: String) -> String {
    encode_error(
        id,
        "private_pane",
        crate::api::private_panes::PrivatePaneOperation.to_string(),
    )
}

impl App {
    pub(super) fn project_event_subjects(&self, data: &mut crate::api::schema::EventData) {
        use crate::api::schema::{EventData::*, PaneInfo, TabInfo, WorkspaceInfo};
        let active = self.request_active_workspace();
        let ws = active.and_then(|idx| self.state.workspaces.get(idx));
        let tab =
            active.and_then(|idx| self.public_tab_id(idx, self.state.workspaces[idx].active_tab));
        let pane = active.and_then(|idx| {
            self.public_pane_id(idx, self.state.workspaces[idx].focused_pane_id()?)
        });
        let workspace = |subject: &mut WorkspaceInfo| {
            if let Some((n, _)) = self
                .visible_workspaces()
                .enumerate()
                .find(|(_, (_, ws))| ws.id == subject.workspace_id)
            {
                subject.number = n + 1;
                subject.focused = ws.is_some_and(|w| w.id == subject.workspace_id);
            }
        };
        let tab_info = |subject: &mut TabInfo| {
            subject.focused = tab.as_deref() == Some(subject.tab_id.as_str())
        };
        let pane_info = |subject: &mut PaneInfo| {
            subject.focused = pane.as_deref() == Some(subject.pane_id.as_str())
        };
        match data {
            WorkspaceCreated { workspace: w }
            | WorkspaceMetadataUpdated { workspace: w }
            | WorkspaceUpdated { workspace: w }
            | WorktreeCreated { workspace: w, .. }
            | WorktreeOpened { workspace: w, .. } => workspace(w),
            WorkspaceMoved { workspaces, .. } | WorkspaceReordered { workspaces, .. } => {
                for (index, subject) in workspaces.iter_mut().enumerate() {
                    subject.number = index + 1;
                    subject.focused = ws.is_some_and(|w| w.id == subject.workspace_id);
                }
            }
            PaneCreated { pane } | PaneUpdated { pane } => pane_info(pane),
            PaneMoved {
                pane,
                created_workspace,
                created_tab,
                ..
            } => {
                pane_info(pane);
                if let Some(w) = created_workspace {
                    workspace(w)
                }
                if let Some(t) = created_tab {
                    tab_info(t)
                }
            }
            TabCreated { tab } => tab_info(tab),
            TabMoved { tabs, .. } => tabs.iter_mut().for_each(tab_info),
            _ => {}
        }
    }

    pub(super) fn pane_event_privacy(&self, ws: usize) -> crate::api::schema::EventPrivacy {
        let instance = self.state.workspaces[ws]
            .private_pane()
            .map(|p| p.public_instance.clone());
        crate::api::schema::EventPrivacy {
            private: instance.is_some(),
            private_instance: instance,
        }
    }
    pub(crate) fn requires_public_view(&self, msg: &crate::api::ApiRequestMessage) -> bool {
        if msg.caller.sees_private() {
            return false;
        }
        use crate::api::schema::operations::Privacy;
        match msg.request.method.operation().privacy {
            Privacy::Independent | Privacy::Bearer => return false,
            Privacy::OwnReport => {}
            _ => return true,
        }
        if self.private_folders.is_empty() {
            return true;
        }
        use crate::api::schema::Method;
        let target = match &msg.request.method {
            Method::PaneReportAgent(p) => &p.pane_id,
            Method::PaneReportAgentSession(p) => &p.pane_id,
            Method::PaneReportMetadata(p) => &p.pane_id,
            Method::PaneClearAgentAuthority(p) => &p.pane_id,
            Method::PaneReleaseAgent(p) => &p.pane_id,
            _ => return true,
        };
        let crate::api::Caller::Local(Some(peer)) = &msg.caller else {
            return true;
        };
        let shell = self.parse_pane_id(target).and_then(|(ws, pane)| {
            if !self.state.is_private(ws) {
                return None;
            }
            self.lookup_runtime(ws, pane)?.0.child_pid()
        });
        !shell.is_some_and(|pid| {
            peer.in_pane(pid, crate::platform::process_tty(pid).flatten())
                == crate::api::PeerInPane::Inside
        })
    }

    pub(super) fn spawn_private(&mut self, id: String, params: PrivateSpawnParams) -> String {
        let Some(prepared) = params.prepared else {
            return unavailable(id);
        };
        #[cfg(unix)]
        if params
            .local_caller
            .as_ref()
            .is_some_and(|peer| !peer.connected())
        {
            return unavailable(id);
        }
        if !self.private_launcher.accepts(&prepared) {
            return unavailable(id);
        }
        let cwd = prepared.cwd;
        let plan = prepared.plan;
        let Ok(mut env) = super::env::normalize_launch_env(plan.env) else {
            return unavailable(id);
        };
        let Ok(mut folder) = crate::platform::private_folder::Folder::create() else {
            return unavailable(id);
        };
        let private = PrivatePane::new(
            PrivateRig {
                key: params.key,
                stays: plan.stays,
            },
            &folder.name,
        );
        let private_instance = private.public_instance.clone();
        let Some(tmp) = folder.path.to_str() else {
            return unavailable(id);
        };
        crate::api::private_panes::mark_environment(&mut env, tmp);
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let created = crate::workspace::Workspace::new_with_tab(
            cwd,
            rows,
            cols,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.state.host_terminal_appearance,
            crate::pane::PaneShellConfig::new("", crate::config::ShellModeConfig::NonLogin),
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
            Some(&plan.argv),
            env,
            Some((private, &folder.path)),
        );
        let Ok((ws, terminal, runtime)) = created else {
            #[cfg(unix)]
            self.private_cleanups.push(folder.receipt());
            return unavailable(id);
        };
        #[cfg(unix)]
        {
            folder.child = runtime.private_group().cloned();
        }
        self.private_folders.insert(ws.tabs[0].root_pane, folder);
        self.named_file_panes.insert(
            ws.tabs[0].root_pane,
            std::sync::Arc::new(crate::api::named_files::PaneFiles::private()),
        );
        let workspace_id = ws.id.clone();
        let tab_id = crate::workspace::public_tab_id_for_number(&ws.id, 1);
        let pane_id = crate::workspace::public_pane_id_for_number(&ws.id, 1);
        self.terminal_runtimes.insert(terminal.id.clone(), runtime);
        self.state.terminals.insert(terminal.id.clone(), terminal);
        self.state
            .remove_alias_shadowed_by_new_pane(ws.tabs[0].root_pane);
        self.state.workspaces.push(ws);
        let index = self.state.workspaces.len() - 1;
        self.event_hub
            .register_private(&workspace_id, &private_instance, index + 1);
        if params.focus {
            self.state.switch_workspace(index);
            self.state.mode = Mode::Terminal;
        }
        self.emit_workspace_open_events(index);
        encode_success(
            id,
            ResponseResult::PrivatePaneSpawned {
                private_instance,
                workspace_id,
                tab_id,
                pane_id,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        api::private_panes::{PrivatePane, PrivateRig},
        app::AppState,
        workspace::{Workspace, WorktreeSpaceMembership},
    };

    #[test]
    fn worktree_group_close_preserves_other_panes_at_a_private_place() {
        for private_index in [0, 1] {
            let mut state = AppState::test_new();
            for idx in 0..2 {
                let mut ws = Workspace::test_new("checkout");
                ws.worktree_space = Some(WorktreeSpaceMembership {
                    key: "repo".into(),
                    label: "repo".into(),
                    repo_root: "repo".into(),
                    checkout_path: "checkout".into(),
                    is_linked_worktree: idx == 1,
                });
                if idx == private_index {
                    let tab = &mut ws.tabs[0];
                    tab.panes.get_mut(&tab.root_pane).unwrap().private_pane =
                        Some(PrivatePane::new(
                            PrivateRig {
                                key: "test".into(),
                                stays: vec![],
                            },
                            "test",
                        ));
                }
                state.workspaces.push(ws);
            }
            assert_eq!(state.workspace_group_close_indices(0), [0]);
        }
    }
}
