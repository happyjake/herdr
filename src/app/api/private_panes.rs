use super::responses::{encode_error, encode_success};
use crate::api::private_panes::{PrivatePane, PrivateRig};
use crate::api::schema::{PrivateSpawnParams, ResponseResult};
use crate::app::{App, Mode};
use std::path::Path;

pub(super) fn unavailable(id: String) -> String {
    encode_error(id, "private_unavailable", "Private launch is unavailable.")
}

pub(super) fn refused(id: String) -> String {
    encode_error(
        id,
        "private_pane",
        "This operation is unavailable in a private pane.",
    )
}

impl App {
    pub(super) fn spawn_private(&mut self, id: String, params: PrivateSpawnParams) -> String {
        let launcher = self.private_launcher.config();
        if launcher.program().is_none() {
            return unavailable(id);
        }
        let Ok(cwd) = Path::new(&params.cwd).canonicalize() else {
            return encode_error(id, "cwd_not_found", "The working directory was not found.");
        };
        if !cwd.is_dir() || params.cwd.is_empty() {
            return encode_error(id, "cwd_not_found", "The working directory was not found.");
        }
        let plan = match launcher.plan(&params.key, params.permissions.as_deref(), &cwd) {
            Ok(plan) => plan,
            Err(Some(reason)) => return encode_error(id, "private_rig_not_ready", reason.word()),
            Err(None) => return unavailable(id),
        };
        let Ok(mut env) = super::env::normalize_launch_env(plan.env) else {
            return unavailable(id);
        };
        let Ok(mut folder) = crate::platform::private_folder::Folder::create() else {
            return unavailable(id);
        };
        let private = PrivatePane {
            rig: PrivateRig {
                key: params.key,
                stays: plan.stays,
            },
            instance: folder.name.clone(),
        };
        let Some(tmp) = folder.path.to_str() else {
            return unavailable(id);
        };
        for key in ["TMPDIR", "TMP", "TEMP"] {
            env.push((key.to_owned(), tmp.to_owned()));
        }
        env.push(("HERDR_PRIVATE".to_owned(), "1".to_owned()));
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
            Some(private),
        );
        let Ok((ws, terminal, runtime)) = created else {
            return unavailable(id);
        };
        if runtime
            .child_pid()
            .is_none_or(|pid| folder.record(pid).is_err())
        {
            return unavailable(id);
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
        if params.focus {
            self.state.switch_workspace(index);
            self.state.mode = Mode::Terminal;
        }
        self.emit_workspace_open_events(index);
        encode_success(
            id,
            ResponseResult::PrivatePaneSpawned {
                workspace_id,
                tab_id,
                pane_id,
            },
        )
    }
}
