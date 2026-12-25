use super::App;

impl App {
    pub(crate) fn find_pane(
        &self,
        pane_id: crate::layout::PaneId,
    ) -> Option<(usize, &crate::pane::PaneState)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(ws_idx, ws)| ws.pane_state(pane_id).map(|pane| (ws_idx, pane)))
    }

    pub(crate) fn public_workspace_id(&self, ws_idx: usize) -> String {
        self.state.workspaces[ws_idx].id.clone()
    }

    pub(crate) fn public_tab_id(&self, ws_idx: usize, tab_idx: usize) -> Option<String> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab_number = ws.public_tab_number(tab_idx)?;
        Some(crate::workspace::public_tab_id_for_number(
            &ws.id, tab_number,
        ))
    }

    pub(crate) fn public_pane_id(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<String> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let pane_number = ws.public_pane_number(pane_id)?;
        Some(crate::workspace::public_pane_id_for_number(
            &ws.id,
            pane_number,
        ))
    }

    pub(super) fn pane_launch_env(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        extra_env: Vec<(String, String)>,
    ) -> Option<crate::pane::PaneLaunchEnv> {
        let workspace_id = self.public_workspace_id(ws_idx);
        let ws = self.state.workspaces.get(ws_idx)?;
        // A resumed or replacement shell would outlive the private launch plan.
        if ws.is_private() {
            return None;
        }
        let tab_idx = ws.find_tab_index_for_pane(pane_id)?;
        let tab_id = self.public_tab_id(ws_idx, tab_idx)?;
        let pane_id = self.public_pane_id(ws_idx, pane_id)?;
        Some(
            crate::pane::PaneLaunchEnv::from_extra(extra_env).with_identity(
                workspace_id,
                tab_id,
                pane_id,
            ),
        )
    }

    pub(crate) fn parse_workspace_id(&self, id: &str) -> Option<usize> {
        if let Some(index) = self
            .state
            .workspaces
            .iter()
            .position(|workspace| workspace.id == id)
        {
            return self.workspace_visible(index).then_some(index);
        }
        let ordinal = id
            .strip_prefix("w_")
            .unwrap_or(id)
            .parse::<usize>()
            .ok()?
            .checked_sub(1)?;
        if self.has_hidden_workspaces() {
            return (0..self.state.workspaces.len())
                .filter(|&idx| self.workspace_visible(idx))
                .nth(ordinal);
        }
        (ordinal < self.state.workspaces.len()).then_some(ordinal)
    }

    pub(crate) fn workspace_visible(&self, index: usize) -> bool {
        !self.public_request || !self.state.is_private(index)
    }

    pub(crate) fn has_hidden_workspaces(&self) -> bool {
        self.public_request
            && crate::api::private_panes::live()
            && self
                .state
                .workspaces
                .iter()
                .any(crate::workspace::Workspace::is_private)
    }

    pub(crate) fn with_public_view<R>(
        &mut self,
        public: bool,
        run: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let previous = std::mem::replace(&mut self.public_request, public);
        let value = run(self);
        self.public_request = previous;
        value
    }

    pub(crate) fn visible_workspaces(
        &self,
    ) -> impl Iterator<Item = (usize, &crate::workspace::Workspace)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .filter(|(idx, _)| self.workspace_visible(*idx))
    }

    pub(crate) fn request_active_workspace(&self) -> Option<usize> {
        let active = self.state.active?;
        if self.workspace_visible(active) {
            return Some(active);
        }
        self.state
            .last_public_workspace
            .as_deref()
            .and_then(|id| self.parse_workspace_id(id))
            .or_else(|| self.visible_workspaces().next().map(|(idx, _)| idx))
    }

    /// A caller that cannot see the private pane on the desk's screen asked for
    /// something inside the workspace it takes for the focused one.
    pub(crate) fn keeps_private_desk_focus(&self, ws_idx: usize) -> bool {
        self.has_hidden_workspaces()
            && self
                .state
                .active
                .is_some_and(|idx| self.state.is_private(idx))
            && self.request_active_workspace() == Some(ws_idx)
    }

    pub(crate) fn parse_tab_id(&self, id: &str) -> Option<(usize, usize)> {
        if let Some(rest) = id.strip_prefix("t_") {
            let (ws_raw, tab_raw) = rest.rsplit_once('_')?;
            let ws_idx = self.parse_workspace_id(ws_raw)?;
            let tab_idx = tab_raw.parse::<usize>().ok()?.checked_sub(1)?;
            self.state.workspaces.get(ws_idx)?.tabs.get(tab_idx)?;
            return Some((ws_idx, tab_idx));
        }

        let (ws_raw, tab_raw) = id.rsplit_once(':')?;
        let ws_idx = self.parse_workspace_id(ws_raw)?;
        let tab_idx = if let Some(encoded) = tab_raw.strip_prefix('t') {
            let tab_number = crate::workspace::decode_public_number(encoded)?;
            self.state
                .workspaces
                .get(ws_idx)?
                .tabs
                .iter()
                .position(|tab| tab.number == tab_number)?
        } else {
            tab_raw.parse::<usize>().ok()?.checked_sub(1)?
        };
        self.state.workspaces.get(ws_idx)?.tabs.get(tab_idx)?;
        Some((ws_idx, tab_idx))
    }

    fn resolve_raw_pane_id(&self, raw: u32) -> Option<crate::layout::PaneId> {
        if let Some(alias) = self.state.pane_id_aliases.get(&raw).copied() {
            return self.find_pane(alias).map(|_| alias);
        }
        let pane_id = crate::layout::PaneId::from_raw(raw);
        if self.find_pane(pane_id).is_some() {
            return Some(pane_id);
        }
        None
    }

    pub(crate) fn parse_pane_id(&self, id: &str) -> Option<(usize, crate::layout::PaneId)> {
        self.resolve_pane_id(id)
            .filter(|(index, _)| self.workspace_visible(*index))
    }

    fn resolve_pane_id(&self, id: &str) -> Option<(usize, crate::layout::PaneId)> {
        if let Some(alias) = self.state.public_pane_id_aliases.get(id).copied() {
            return self.find_pane(alias).map(|(ws_idx, _)| (ws_idx, alias));
        }

        if let Some(rest) = id.strip_prefix("p_") {
            if let Some((ws_raw, pane_raw)) = rest.rsplit_once('_') {
                let ws_idx = self.parse_workspace_id(ws_raw)?;
                let pane_id = self.resolve_raw_pane_id(pane_raw.parse::<u32>().ok()?)?;
                self.state.workspaces.get(ws_idx)?.pane_state(pane_id)?;
                return Some((ws_idx, pane_id));
            }

            let pane_id = self.resolve_raw_pane_id(rest.parse::<u32>().ok()?)?;
            return self.find_pane(pane_id).map(|(ws_idx, _)| (ws_idx, pane_id));
        }

        if let Some((ws_raw, pane_number_raw)) = id.rsplit_once(":p") {
            let ws_idx = self.parse_workspace_id(ws_raw)?;
            let pane_number = crate::workspace::decode_public_number(pane_number_raw)?;
            let ws = self.state.workspaces.get(ws_idx)?;
            let pane_id = ws
                .public_pane_numbers
                .iter()
                .find_map(|(pane_id, number)| (*number == pane_number).then_some(*pane_id))?;
            return Some((ws_idx, pane_id));
        }

        let (ws_raw, pane_number_raw) = id.rsplit_once('-')?;
        let ws_idx = self.parse_workspace_id(ws_raw)?;
        let pane_number = pane_number_raw.parse::<usize>().ok()?;
        let ws = self.state.workspaces.get(ws_idx)?;
        let pane_id = ws
            .public_pane_numbers
            .iter()
            .find_map(|(pane_id, number)| (*number == pane_number).then_some(*pane_id))?;
        Some((ws_idx, pane_id))
    }

    pub(crate) fn parse_current_public_pane_id(
        &self,
        id: &str,
    ) -> Option<(usize, crate::layout::PaneId)> {
        let (ws_idx, pane_id) = self.parse_pane_id(id)?;
        (self.public_pane_id(ws_idx, pane_id).as_deref() == Some(id)).then_some((ws_idx, pane_id))
    }
}

#[cfg(test)]
mod tests {
    use super::App;
    use crate::{config::Config, workspace::Workspace};

    #[test]
    fn numeric_workspace_ids_beyond_the_last_workspace_are_not_found() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("only")];
        let id = app.state.workspaces[0].id.clone();

        assert_eq!(app.parse_workspace_id(&id), Some(0));
        assert_eq!(app.parse_workspace_id("1"), Some(0));
        assert_eq!(app.parse_workspace_id("w_1"), Some(0));
        for id in ["2", "999", "w_2", "w_999", "0", "w_0"] {
            assert_eq!(app.parse_workspace_id(id), None, "{id}");
        }
        assert_eq!(app.parse_tab_id("2:1"), None);
    }

    fn app_with(names: &[&str]) -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = names
            .iter()
            .map(|name| {
                let mut workspace = Workspace::test_new(name);
                workspace.id = (*name).into();
                if *name == "private" {
                    workspace.mark_private_for_test();
                }
                workspace
            })
            .collect();
        app.state.ensure_test_terminals();
        app
    }

    fn seen_focus(app: &mut App) -> Option<String> {
        app.with_public_view(true, |app| app.request_active_workspace())
            .map(|ws| app.state.workspaces[ws].id.clone())
    }

    #[test]
    fn closing_the_workspace_behind_a_private_one_moves_public_focus_like_an_ordinary_close() {
        for (closed, next) in [("a", "b"), ("b", "c"), ("c", "b")] {
            for names in [
                ["private", "a", "b", "c"].as_slice(),
                &["a", "private", "b", "c"],
                &["a", "b", "c", "private"],
                &["a", "b", "c"],
            ] {
                let mut app = app_with(names);
                let at = |id: &str| names.iter().position(|name| *name == id);
                app.state.switch_workspace(at(closed).unwrap());
                if let Some(private) = at("private") {
                    app.state.switch_workspace(private);
                }
                assert_eq!(seen_focus(&mut app).as_deref(), Some(closed));
                app.state
                    .close_workspaces_with(vec![at(closed).unwrap()], None, None);
                assert_eq!(
                    seen_focus(&mut app).as_deref(),
                    Some(next),
                    "{closed} closed in {names:?}"
                );
            }
        }
    }

    #[test]
    fn closing_a_group_behind_a_private_workspace_moves_public_focus_like_an_ordinary_close() {
        for seen in ["parent", "linked"] {
            let next = |names: &[&str]| {
                let mut app = app_with(names);
                let at = |id: &str| names.iter().position(|name| *name == id).unwrap();
                app.state.switch_workspace(at(seen));
                if names.contains(&"private") {
                    app.state.switch_workspace(at("private"));
                }
                app.state.selected = at("parent");
                app.state
                    .close_workspaces_with(vec![at("parent"), at("linked")], None, None);
                seen_focus(&mut app)
            };
            let ordinary = next(&["parent", "linked", "b", "c"]);
            assert_eq!(ordinary.as_deref(), Some("b"));
            for names in [
                ["private", "parent", "linked", "b", "c"],
                ["parent", "private", "linked", "b", "c"],
                ["parent", "linked", "b", "c", "private"],
            ] {
                assert_eq!(next(&names), ordinary, "{seen} in {names:?}");
            }
        }
    }

    #[test]
    fn nothing_is_hidden_once_the_last_private_workspace_closed() {
        let mut app = app_with(&["a", "private"]);
        assert!(app.with_public_view(true, |app| app.has_hidden_workspaces()));
        assert!(crate::api::private_panes::live());
        app.state.close_workspaces_with(vec![1], None, None);
        assert!(!app.with_public_view(true, |app| app.has_hidden_workspaces()));
        assert!(!crate::api::private_panes::live());
        assert!(crate::api::private_panes::held());
    }

    #[test]
    fn closing_a_private_workspace_returns_to_the_one_it_was_opened_from() {
        let mut app = app_with(&["a", "b", "c", "private"]);
        app.state.switch_workspace(0);
        app.state.switch_workspace(3);
        app.state.close_workspaces_with(vec![3], None, None);
        assert_eq!(app.state.active, Some(0));
        assert_eq!(app.state.selected, 0);
        assert_eq!(seen_focus(&mut app).as_deref(), Some("a"));
    }

    #[test]
    fn a_server_without_private_panes_keeps_one_event_history() {
        let mut app = app_with(&["a", "b"]);
        let snapshot = app.dual_workspace_info(0);
        app.emit_workspace_closed("a".into(), snapshot);
        assert_eq!(app.event_hub.current_sequence(), 1);
        assert!(!app.event_hub.has_public_history());
    }
}
