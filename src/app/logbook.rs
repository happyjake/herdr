use super::{App, AppState};
use crate::layout::PaneId;
use crate::persist::logbook::{self, Event, LabelSource, SessionKey};

fn terminal_session_key(terminal: &crate::terminal::TerminalState) -> Option<SessionKey> {
    // Match snapshot capture: accepting a hook moves the current session from
    // persisted_agent_session into hook_authority.
    terminal
        .hook_authority
        .as_ref()
        .and_then(|authority| {
            authority
                .session_ref
                .as_ref()
                .map(|session_ref| SessionKey {
                    agent: authority.agent_label.clone(),
                    kind: session_ref.kind,
                    value: session_ref.value.clone(),
                })
        })
        .or_else(|| {
            terminal
                .persisted_agent_session
                .as_ref()
                .map(SessionKey::from)
        })
}

impl AppState {
    pub(crate) fn logbook_key(&self, pane_id: PaneId) -> Option<SessionKey> {
        self.logbook_events.as_ref()?;
        let terminal_id = self
            .workspaces
            .iter()
            .filter(|ws| !ws.is_private())
            .find_map(|ws| ws.terminal_id(pane_id))?;
        terminal_session_key(self.terminals.get(terminal_id)?)
    }

    pub(crate) fn record_logbook_parent(&mut self, pane_id: PaneId, parent: SessionKey) {
        if let Some(child) = self.logbook_key(pane_id) {
            if child != parent && child.agent == parent.agent {
                self.push_logbook_event(Event::Parent { child, parent });
            }
        }
    }

    fn logbook_pane(
        &self,
        ws_idx: usize,
        pane_id: PaneId,
    ) -> Option<(String, &crate::terminal::TerminalState)> {
        let ws = self.workspaces.get(ws_idx).filter(|w| !w.is_private())?;
        let pane =
            crate::workspace::public_pane_id_for_number(&ws.id, ws.public_pane_number(pane_id)?);
        let terminal = self.terminals.get(ws.terminal_id(pane_id)?)?;
        Some((pane, terminal))
    }

    pub(crate) fn record_logbook_session(&mut self, ws_idx: usize, pane_id: PaneId) {
        if self.logbook_events.is_none() {
            return;
        }
        let events = self.logbook_session_events(ws_idx, pane_id);
        if let Some(pending) = &mut self.logbook_events {
            pending.extend(events);
        }
    }

    fn logbook_session_events(&self, ws_idx: usize, pane_id: PaneId) -> Vec<Event> {
        let Some((pane, terminal)) = self.logbook_pane(ws_idx, pane_id) else {
            return Vec::new();
        };
        let Some(key) = terminal_session_key(terminal) else {
            return Vec::new();
        };
        let event = Event::SessionReported {
            pane,
            terminal: terminal.id.clone(),
            key,
            cwd: terminal.cwd.clone(),
            project: crate::workspace::git_project_dir(&terminal.cwd),
            at: logbook::now_ms(),
        };
        let mut events = vec![event];
        if terminal.manual_label.is_some() {
            events.extend(self.logbook_label_event(ws_idx, pane_id));
        }
        events
    }

    pub(crate) fn record_logbook_label(&mut self, ws_idx: usize, pane_id: PaneId) {
        if self.logbook_events.is_none() {
            return;
        }
        if let Some(event) = self.logbook_label_event(ws_idx, pane_id) {
            self.push_logbook_event(event);
        }
    }

    fn logbook_label_event(&self, ws_idx: usize, pane_id: PaneId) -> Option<Event> {
        let (pane, terminal) = self.logbook_pane(ws_idx, pane_id)?;
        let key = terminal_session_key(terminal)?;
        Some(Event::LabelWorn {
            key,
            pane,
            label: terminal.manual_label.clone(),
            source: match terminal.label_source {
                Some(crate::api::schema::LabelSource::Editor) => LabelSource::Editor,
                None => LabelSource::Person,
            },
            at: logbook::now_ms(),
        })
    }

    pub(crate) fn record_logbook_close(&mut self, ws_idx: usize, pane_id: PaneId) {
        self.record_logbook_close_with(ws_idx, pane_id, None, None);
    }

    pub(crate) fn record_logbook_close_with(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
        by: Option<logbook::CloseBy>,
        reason: Option<String>,
    ) {
        self.record_logbook_close_with_age(ws_idx, pane_id, by, reason, None);
    }

    pub(crate) fn record_logbook_close_with_age(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
        by: Option<logbook::CloseBy>,
        reason: Option<String>,
        age_secs: Option<u64>,
    ) {
        if let Some(event) = self.logbook_close_event(ws_idx, pane_id, by, reason, age_secs) {
            self.push_logbook_event(event);
        }
    }

    fn logbook_close_event(
        &self,
        ws_idx: usize,
        pane_id: PaneId,
        by: Option<logbook::CloseBy>,
        reason: Option<String>,
        age_secs: Option<u64>,
    ) -> Option<Event> {
        self.logbook_events.as_ref()?;
        let ws = self.workspaces.get(ws_idx).filter(|w| !w.is_private())?;
        let number = ws.public_pane_number(pane_id)?;
        let session = ws
            .terminal_id(pane_id)
            .and_then(|terminal_id| self.terminals.get(terminal_id))
            .and_then(terminal_session_key)
            .map(|key| logbook::CloseSession {
                agent: key.agent,
                id: key.value,
            });
        Some(Event::PaneClosed {
            pane: crate::workspace::public_pane_id_for_number(&ws.id, number),
            by,
            reason,
            age_secs,
            debrief: None,
            session,
            at: logbook::now_ms(),
        })
    }

    pub(crate) fn logbook_tab_close_events(
        &self,
        ws_idx: usize,
        tab_idx: usize,
        by: Option<logbook::CloseBy>,
    ) -> Vec<Event> {
        if self.logbook_events.is_none() {
            return Vec::new();
        }
        self.pane_ids_for_tab(ws_idx, tab_idx)
            .into_iter()
            .filter_map(|pane_id| self.logbook_close_event(ws_idx, pane_id, by, None, None))
            .collect()
    }

    pub(crate) fn enqueue_logbook_events(&mut self, events: impl IntoIterator<Item = Event>) {
        if let Some(pending) = &mut self.logbook_events {
            pending.extend(events);
        }
    }

    fn push_logbook_event(&mut self, event: Event) {
        if let Some(events) = &mut self.logbook_events {
            events.push(event);
        }
    }
}

impl App {
    pub(super) fn initialize_logbook(&mut self) {
        if !self.policy.persist_session {
            return;
        }
        // Initialization also serves an explicit restart of this writer. Drain
        // its predecessor before starting another writer for the same file.
        drop(self.logbook_writer.take());
        self.state.logbook_events.get_or_insert_with(Vec::new);
        let mut seed = Vec::new();
        let mut live_panes = std::collections::HashSet::new();
        for ws_idx in 0..self.state.workspaces.len() {
            if self.state.is_private(ws_idx) {
                continue;
            }
            for pane_id in self.state.pane_ids_for_workspace(ws_idx) {
                if let Some(pane) = self.public_pane_id(ws_idx, pane_id) {
                    live_panes.insert(pane);
                }
                seed.extend(self.state.logbook_session_events(ws_idx, pane_id));
            }
        }
        match logbook::BackgroundWriter::start(logbook::path(), seed, live_panes) {
            Ok(writer) => self.logbook_writer = Some(writer),
            Err(err) => tracing::warn!(%err, "failed to start session logbook writer"),
        }
    }

    pub(crate) fn flush_logbook(&mut self) {
        let Some(events) = &mut self.state.logbook_events else {
            return;
        };
        if events.is_empty() {
            return;
        }
        let events = std::mem::take(events);
        if self.logbook_writer.is_none() {
            self.initialize_logbook();
        }
        if let Some(writer) = &self.logbook_writer {
            writer.append(events);
        }
    }

    pub(crate) fn wait_for_logbook_replay(&self) {
        if let Some(writer) = &self.logbook_writer {
            // Publish history before serving requests when storage responds in
            // time. The lookup reports incomplete history if replay runs longer.
            writer.drain_timeout(std::time::Duration::from_secs(1));
        }
    }

    #[cfg(any(unix, test))]
    pub(crate) fn drain_logbook(&mut self) {
        self.flush_logbook();
        if let Some(writer) = &self.logbook_writer {
            if !writer.drain_timeout(logbook::DRAIN_TIMEOUT) {
                tracing::warn!("session logbook drain timed out or writer stopped");
            }
        }
    }

    pub(crate) fn shutdown_logbook(&mut self) {
        self.flush_logbook();
        drop(self.logbook_writer.take());
    }
}

#[cfg(test)]
mod tests {
    use crate::api::schema::{LabelSource, Method, PaneCloseParams, PaneRenameParams, Request};
    use crate::app::{App, AppPolicy};
    use crate::events::AppEvent;
    use crate::workspace::Workspace;
    use serde_json::{json, Value};

    struct ConfigRoot {
        root: std::path::PathBuf,
        previous_config: Option<std::ffi::OsString>,
        previous_session: Option<std::ffi::OsString>,
    }

    impl ConfigRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "herdr-logbook-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let previous_config = std::env::var_os("XDG_CONFIG_HOME");
            let previous_session = std::env::var_os(crate::session::SESSION_ENV_VAR);
            std::env::set_var("XDG_CONFIG_HOME", &root);
            std::env::set_var(crate::session::SESSION_ENV_VAR, "logbook-test");
            Self {
                root,
                previous_config,
                previous_session,
            }
        }

        fn path(&self) -> std::path::PathBuf {
            self.root
                .join(crate::config::app_dir_name())
                .join("sessions/logbook-test/logbook.jsonl")
        }
    }

    impl Drop for ConfigRoot {
        fn drop(&mut self) {
            for (key, value) in [
                ("XDG_CONFIG_HOME", &self.previous_config),
                (crate::session::SESSION_ENV_VAR, &self.previous_session),
            ] {
                if let Some(value) = value {
                    std::env::set_var(key, value);
                } else {
                    std::env::remove_var(key);
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn settle(app: &mut App) {
        app.flush_logbook();
        if let Some(writer) = &app.logbook_writer {
            assert!(
                writer.drain_timeout(std::time::Duration::from_secs(5)),
                "logbook worker drained"
            );
        }
    }

    fn app_with_policy(policy: AppPolicy) -> App {
        let (_, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            policy,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("workspace")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        settle(&mut app);
        app
    }

    fn app() -> App {
        app_with_policy(AppPolicy {
            persist_session: true,
            ..AppPolicy::TEST
        })
    }

    fn set_test_reach(app: &mut App) {
        app.set_server_reach(Some(crate::api::SharedServerReach::from_config(
            &crate::config::WebSocketApiConfig {
                reach: Some("logbook-host".into()),
                ..Default::default()
            },
        )));
    }

    fn stale_terminal_message(app: &mut App, terminal: &str) -> String {
        let request = serde_json::from_value(json!({
            "id":"stale","method":"pane.read","params":{"pane_id":terminal,"source":"visible"}
        }))
        .unwrap();
        let response: Value = serde_json::from_str(&app.handle_api_request(request)).unwrap();
        assert_eq!(response["error"]["code"], "pane_not_found", "{response}");
        response["error"]["message"].as_str().unwrap().to_owned()
    }

    #[test]
    fn logbook_startup_failure_reports_history_unavailable() {
        let mut app = app_with_policy(AppPolicy::TEST);
        let missing = stale_terminal_message(&mut app, "term_unknown");
        assert!(!missing.contains("Pane history"), "{missing}");

        // A failed spawn leaves the event queue initialized and the writer absent.
        app.policy.persist_session = true;
        app.state.logbook_events = Some(Vec::new());
        let unavailable = stale_terminal_message(&mut app, "term_unknown");
        assert!(
            unavailable.contains("Pane history is unavailable"),
            "{unavailable}"
        );
    }

    #[test]
    fn logbook_restored_terminals_preserve_search_activity_and_since_filter() {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        use crate::api::schema::ServerSearchSessionsParams;
        use crate::session_search::{Catalog, Desk, SearchResult};

        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let mut app = app_with_policy(AppPolicy::TEST);
        let restored = app.state.workspaces[0].tabs[0].root_pane;
        let unreported = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        for (pane, session_id) in [(restored, "older"), (unreported, "unreported")] {
            let terminal = app.state.terminal_id_for_pane(0, pane).unwrap();
            app.state
                .terminals
                .get_mut(&terminal)
                .unwrap()
                .set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                    source: "herdr:claude".into(),
                    agent: "claude".into(),
                    session_ref: crate::agent_resume::AgentSessionRef::id(session_id).unwrap(),
                });
        }
        let restored_pane = app.public_pane_id(0, restored).unwrap();
        let history = root.path();
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        let prior = [(restored_pane.as_str(), "older", 1000), ("other:p1", "newer", 2000)]
            .map(|(pane, session, at)| json!({
                "type":"session_reported","pane":pane,"terminal":crate::terminal::TerminalId::alloc(),
                "key":{"agent":"claude","kind":"id","value":session},"cwd":"/","at":at
            }));
        std::fs::write(&history, format!("{}\n{}\n", prior[0], prior[1])).unwrap();

        app.policy.persist_session = true;
        app.initialize_logbook();
        settle(&mut app);

        let catalog = Catalog::new(Desk {
            home: None,
            processes: Box::new(|| Ok(Vec::new())),
            registry_retry_sleep: Box::new(std::thread::sleep),
            logbook: history.clone(),
        });
        let search = |since_ms| {
            catalog.refresh();
            let result = Mutex::new(SearchResult::default());
            catalog
                .search(
                    &ServerSearchSessionsParams {
                        since_ms,
                        ..Default::default()
                    },
                    &[],
                    Instant::now() + Duration::from_secs(2),
                    &Instant::now,
                    &result,
                )
                .unwrap();
            result
                .into_inner()
                .unwrap()
                .sessions
                .into_iter()
                .map(|hit| (hit.key.value, hit.last_active_at_ms))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            search(None),
            [("newer".to_owned(), 2000), ("older".to_owned(), 1000)]
        );
        assert_eq!(search(Some(1500)), [("newer".to_owned(), 2000)]);

        report(&mut app, unreported, "unreported", 1, "startup");
        report(&mut app, restored, "older", 1, "resume");
        assert!(crate::persist::logbook::read(&history).unwrap().iter().any(|event| {
            matches!(event, crate::persist::logbook::Event::TerminalSeen { pane, .. } if pane == &restored_pane)
        }));
        let filtered = search(Some(1500));
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].0, "unreported");
        assert_eq!(filtered[1], ("newer".to_owned(), 2000));
        assert_eq!(search(None).last(), Some(&("older".to_owned(), 1000)));
    }

    #[test]
    fn logbook_seeds_live_layout_once_even_after_restart_and_resume() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app_with_policy(AppPolicy::TEST);
        app.state.workspaces[0].id = "wseed".into();
        app.state.workspaces[0].test_add_tab(None);
        app.state.workspaces[0].test_add_tab(None);
        app.state.workspaces[0].test_add_tab(None);
        app.state.ensure_test_terminals();
        let pane_ids = app.state.pane_ids_for_workspace(0);
        let mut expected = Vec::new();
        for (index, source) in [Some(LabelSource::Editor), None].into_iter().enumerate() {
            let pane_id = pane_ids[index];
            let pane = app.public_pane_id(0, pane_id).unwrap();
            let terminal_id = app.state.terminal_id_for_pane(0, pane_id).unwrap();
            let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
            terminal.cwd = "project".into();
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr:claude".into(),
                agent: "claude".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id(format!("session-{index}"))
                    .unwrap(),
            });
            terminal.restore_manual_label(Some(format!("label-{index}")), source, Some(1700000000));
            let key = json!({"agent":"claude","kind":"id","value":format!("session-{index}")});
            expected.push(json!({"type":"session_reported","pane":pane,"terminal":terminal_id,"key":key,"cwd":"project"}));
            expected.push(json!({"type":"label_worn","key":key,"pane":pane,"label":format!("label-{index}"),"source":if index == 0 {"editor"} else {"person"}}));
        }
        let unlabelled = pane_ids[2];
        let pane = app.public_pane_id(0, unlabelled).unwrap();
        let terminal_id = app.state.terminal_id_for_pane(0, unlabelled).unwrap();
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.cwd = "project".into();
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("unlabelled").unwrap(),
        });
        expected.push(json!({"type":"session_reported","pane":pane,"terminal":terminal_id,"key":{"agent":"claude","kind":"id","value":"unlabelled"},"cwd":"project"}));
        app.policy.persist_session = true;
        app.initialize_logbook();
        settle(&mut app);
        assert_eq!(rows(&mut app, &root.path(), before), expected);
        let seeded = std::fs::read(root.path()).unwrap();
        drop(app);

        let mut restarted = app_with_policy(AppPolicy::TEST);
        restarted.state.workspaces[0].id = "wseed".into();
        let pane_id = restarted.state.workspaces[0].tabs[0].root_pane;
        let pane = restarted.public_pane_id(0, pane_id).unwrap();
        let stale_terminal = expected[0]["terminal"].as_str().unwrap();
        let live_terminal = restarted.state.terminal_id_for_pane(0, pane_id).unwrap();
        assert_ne!(stale_terminal, live_terminal.as_str());
        let terminal = restarted.state.terminals.get_mut(&live_terminal).unwrap();
        terminal.cwd = "project".into();
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("session-0").unwrap(),
        });
        set_test_reach(&mut restarted);
        restarted.policy.persist_session = true;
        restarted.initialize_logbook();
        restarted.wait_for_logbook_replay();
        let message = stale_terminal_message(&mut restarted, stale_terminal);
        let pane_ref = format!("logbook-host/{pane}");
        assert!(message.contains(&pane_ref), "{message}");
        let unknown = stale_terminal_message(&mut restarted, "term_unknown");
        assert!(!unknown.contains("Pane history"), "{unknown}");
        let after_restore = std::fs::read(root.path()).unwrap();
        assert!(after_restore.starts_with(&seeded));
        assert_ne!(after_restore, seeded);
        rename(
            &mut restarted,
            &pane,
            Some("label-0"),
            Some(LabelSource::Editor),
        );
        report(&mut restarted, pane_id, "session-0", 1, "resume");
        assert_eq!(std::fs::read(root.path()).unwrap(), after_restore);
        report(&mut restarted, pane_id, "new-session", 2, "clear");
        let appended = std::fs::read(root.path()).unwrap();
        assert!(appended.starts_with(&seeded));
        assert_eq!(
            rows(&mut restarted, &root.path(), before).len(),
            expected.len() + 3
        );
        drop(restarted);
        let mut next = self::app();
        set_test_reach(&mut next);
        let message = stale_terminal_message(&mut next, live_terminal.as_str());
        assert!(message.contains(&pane_ref), "{message}");
    }

    fn rename(app: &mut App, pane: &str, label: Option<&str>, source: Option<LabelSource>) {
        let response = app.handle_api_request(Request {
            id: "rename".into(),
            method: Method::PaneRename(PaneRenameParams {
                pane_id: pane.into(),
                label: label.map(str::to_owned),
                source,
                kept_through: None,
            }),
        });
        assert!(
            serde_json::from_str::<Value>(&response)
                .unwrap()
                .get("error")
                .is_none(),
            "{response}"
        );
        settle(app);
    }

    fn report(
        app: &mut App,
        pane_id: crate::layout::PaneId,
        session: &str,
        seq: u64,
        reason: &str,
    ) {
        app.handle_internal_event(AppEvent::AgentSessionReported {
            pane_id,
            source: "herdr:claude".into(),
            agent_label: "claude".into(),
            seq: Some(seq),
            session_ref: crate::agent_resume::AgentSessionRef::id(session),
            session_start_source: Some(reason.into()),
        });
        settle(app);
    }

    #[test]
    fn a_session_in_a_linked_worktree_records_the_checkout_it_came_from() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let (base, repo, checkout) =
            crate::workspace::git_test_support::create_repo_with_linked_worktree("logbook-project");
        let mut app = app_with_policy(AppPolicy::TEST);
        app.state.workspaces[0].id = "wproject".into();
        app.state.workspaces[0].test_add_tab(None);
        app.state.ensure_test_terminals();
        let pane_id = app.state.pane_ids_for_workspace(0)[0];
        let pane = app.public_pane_id(0, pane_id).unwrap();
        let terminal_id = app.state.terminal_id_for_pane(0, pane_id).unwrap();
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.cwd = checkout.clone();
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("in-worktree").unwrap(),
        });
        app.policy.persist_session = true;
        app.initialize_logbook();
        settle(&mut app);

        let project = std::fs::canonicalize(&repo).unwrap();
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![json!({
                "type": "session_reported",
                "pane": pane,
                "terminal": terminal_id,
                "key": {"agent": "pi", "kind": "id", "value": "in-worktree"},
                "cwd": checkout,
                "project": project,
            })]
        );
        let _ = std::fs::remove_dir_all(base);
    }

    fn rows(app: &mut App, path: &std::path::Path, before: u64) -> Vec<Value> {
        settle(app);
        let text = std::fs::read_to_string(path).expect("logbook must be written");
        assert!(text.ends_with('\n'));
        text.lines()
            .map(|line| {
                let mut row: Value = serde_json::from_str(line).unwrap();
                if row["type"] == "parent" {
                    return row;
                }
                let at = row
                    .as_object_mut()
                    .unwrap()
                    .remove("at")
                    .unwrap()
                    .as_u64()
                    .unwrap();
                assert!((before..=crate::pane::unix_now_secs() * 1000 + 999).contains(&at));
                row
            })
            .collect()
    }

    #[test]
    fn logbook_records_known_parent_and_round_trips_after_a_torn_tail() {
        use std::io::Write;
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        // On Windows a PowerShell pane whose agent just ended gets a new shell
        // instead of closing, and this test closes the pane.
        app.state.default_shell = "cmd.exe".into();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let pane = app.public_pane_id(0, pane_id).unwrap();
        let terminal = app.state.terminal_id_for_pane(0, pane_id).unwrap();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = "project".into();
        rename(&mut app, &pane, Some("original"), None);
        app.handle_internal_event(AppEvent::AgentProcessDetected {
            pane_id,
            agent: crate::detect::Agent::Pi,
            observed_at: std::time::Instant::now(),
            reading: crate::events::StatusReading::Provisional,
        });
        let parent_path = root.root.join("parent.jsonl").display().to_string();
        let child_path = root.root.join("child.jsonl").display().to_string();
        for (session, seq, reason) in [
            (&parent_path, 1, "startup"),
            (&child_path, 2, "fork"),
            (&parent_path, 1, "fork"),
            (&child_path, 3, "resume"),
        ] {
            app.handle_internal_event(AppEvent::AgentSessionReported {
                pane_id,
                source: "herdr:pi".into(),
                agent_label: "pi".into(),
                seq: Some(seq),
                session_ref: crate::agent_resume::AgentSessionRef::path(session),
                session_start_source: Some(reason.into()),
            });
        }
        rename(&mut app, &pane, None, None);
        let parent = json!({"agent":"pi","kind":"path","value":parent_path});
        let child = json!({"agent":"pi","kind":"path","value":child_path});
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":parent,"cwd":"project"}),
                json!({"type":"label_worn","key":parent,"pane":pane,"label":"original","source":"person"}),
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":child,"cwd":"project"}),
                json!({"type":"label_worn","key":child,"pane":pane,"label":"original","source":"person"}),
                json!({"type":"parent","child":child,"parent":parent}),
                json!({"type":"label_worn","key":child,"pane":pane,"label":null,"source":"person"}),
            ]
        );
        let typed = crate::persist::logbook::read(&root.path()).unwrap();
        let complete = std::fs::read_to_string(root.path()).unwrap();
        let raw: Vec<Value> = complete
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(serde_json::to_value(&typed).unwrap(), json!(raw));
        std::fs::File::options()
            .append(true)
            .open(root.path())
            .unwrap()
            .write_all(b"{\"type\":\"label_worn\",\"label\":\"\xf0\x9f")
            .unwrap();
        let torn = std::fs::read(root.path()).unwrap();
        assert_eq!(crate::persist::logbook::read(&root.path()).unwrap(), typed);
        // Reopening also rebuilds deduplication from the complete prefix.
        app.initialize_logbook();
        settle(&mut app);
        rename(
            &mut app,
            &pane,
            Some("recovered"),
            Some(LabelSource::Editor),
        );
        app.handle_internal_event(AppEvent::PaneDied {
            pane_id,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });
        settle(&mut app);
        let recovered = crate::persist::logbook::read(&root.path()).unwrap();
        assert_eq!(&recovered[..typed.len()], typed);
        assert_eq!(recovered.len(), typed.len() + 2);
        assert_eq!(
            serde_json::to_value(&recovered[typed.len()]).unwrap()["label"],
            "recovered"
        );
        assert_eq!(
            serde_json::to_value(recovered.last().unwrap()).unwrap()["type"],
            "pane_closed"
        );
        assert!(std::fs::read(root.path()).unwrap().starts_with(&torn));
        assert!(!std::path::Path::new(&parent_path).exists());
        assert!(!std::path::Path::new(&child_path).exists());
    }

    #[test]
    fn logbook_records_session_labels_resume_and_close_in_order() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let pane = app.public_pane_id(0, pane_id).unwrap();
        let terminal = app.state.workspaces[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = "project".into();
        rename(
            &mut app,
            &pane,
            Some("first label"),
            Some(LabelSource::Editor),
        );
        report(&mut app, pane_id, "first-session", 1, "startup");
        report(&mut app, pane_id, "first-session", 2, "resume");
        rename(&mut app, &pane, Some("first label"), None);
        rename(&mut app, &pane, Some("personal label"), None);
        rename(
            &mut app,
            &pane,
            Some("automatic label"),
            Some(LabelSource::Editor),
        );
        report(&mut app, pane_id, "next-session", 3, "clear");
        let response = app.handle_api_request(Request {
            id: "close".into(),
            method: Method::PaneClose(PaneCloseParams::new(pane.clone())),
        });
        assert!(serde_json::from_str::<Value>(&response)
            .unwrap()
            .get("error")
            .is_none());
        assert!(app.state.workspaces.is_empty());
        let first = json!({"agent":"claude","kind":"id","value":"first-session"});
        let next = json!({"agent":"claude","kind":"id","value":"next-session"});
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":first,"cwd":"project"}),
                json!({"type":"label_worn","key":first,"pane":pane,"label":"first label","source":"editor"}),
                json!({"type":"label_worn","key":first,"pane":pane,"label":"first label","source":"person"}),
                json!({"type":"label_worn","key":first,"pane":pane,"label":"personal label","source":"person"}),
                json!({"type":"label_worn","key":first,"pane":pane,"label":"automatic label","source":"editor"}),
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":next,"cwd":"project"}),
                json!({"type":"label_worn","key":next,"pane":pane,"label":"automatic label","source":"editor"}),
                json!({"type":"pane_closed","pane":pane,"by":"api","session":{"agent":"claude","id":"next-session"}}),
            ]
        );
        let history = std::fs::read(root.path()).unwrap();
        app.save_session_now();
        assert_eq!(std::fs::read(root.path()).unwrap(), history);
    }

    #[test]
    fn logbook_records_all_panes_closed_by_tab_and_workspace_actions() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        let first = app.state.workspaces[0].tabs[0].root_pane;
        let first_public = app.public_pane_id(0, first).unwrap();
        let tab_idx = app.state.workspaces[0].test_add_tab(None);
        app.state.workspaces[0].active_tab = tab_idx;
        app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let closing = app
            .state
            .pane_ids_for_tab(0, tab_idx)
            .into_iter()
            .map(|pane_id| app.public_pane_id(0, pane_id).unwrap())
            .collect::<Vec<_>>();
        let response = app.handle_api_request(Request {
            id: "close-tab".into(),
            method: Method::TabClose(crate::api::schema::TabTarget {
                tab_id: app.public_tab_id(0, tab_idx).unwrap(),
            }),
        });
        assert!(
            serde_json::from_str::<Value>(&response)
                .unwrap()
                .get("error")
                .is_none(),
            "{response}"
        );
        let mut expected: Vec<_> = closing
            .into_iter()
            .map(|pane| json!({"type":"pane_closed","pane":pane,"by":"api"}))
            .collect();
        assert_eq!(rows(&mut app, &root.path(), before), expected);
        let response = app.handle_api_request(Request {
            id: "close-workspace".into(),
            method: Method::WorkspaceClose(crate::api::schema::WorkspaceCloseParams {
                workspace_id: app.public_workspace_id(0),
                close_group: false,
            }),
        });
        assert!(
            serde_json::from_str::<Value>(&response)
                .unwrap()
                .get("error")
                .is_none(),
            "{response}"
        );
        expected.push(json!({"type":"pane_closed","pane":first_public,"by":"api"}));
        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: first,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });
        assert_eq!(rows(&mut app, &root.path(), before), expected);
        assert!(app.state.workspaces.is_empty());
    }

    #[test]
    fn logbook_storage_failures_do_not_interrupt_reports_renames_or_close() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        for fail_at_start in [true, false] {
            let root = ConfigRoot::new();
            if fail_at_start {
                std::fs::create_dir_all(root.path()).unwrap();
            }
            let mut app = app();
            let saved = root.path().with_extension("saved");
            if !fail_at_start {
                std::fs::rename(root.path(), &saved).unwrap();
                std::fs::create_dir(root.path()).unwrap();
            }
            let pane_id = app.state.workspaces[0].tabs[0].root_pane;
            let pane = app.public_pane_id(0, pane_id).unwrap();
            let terminal = app.state.terminal_id_for_pane(0, pane_id).unwrap();
            if fail_at_start {
                let message = stale_terminal_message(&mut app, "term_unknown");
                assert!(message.contains("Pane history is unavailable"), "{message}");
                assert!(!message.contains("last recorded"), "{message}");
            }
            report(&mut app, pane_id, "session", 1, "startup");
            rename(
                &mut app,
                &pane,
                Some("label survives"),
                Some(LabelSource::Editor),
            );
            let state = &app.state.terminals[&terminal];
            assert_eq!(
                state
                    .persisted_agent_session
                    .as_ref()
                    .unwrap()
                    .session_ref
                    .value,
                "session"
            );
            assert_eq!(state.manual_label.as_deref(), Some("label survives"));
            assert_eq!(state.label_source, Some(LabelSource::Editor));
            let response = app.handle_api_request(Request {
                id: "close".into(),
                method: Method::PaneClose(PaneCloseParams::new(pane.clone())),
            });
            assert!(
                serde_json::from_str::<Value>(&response)
                    .unwrap()
                    .get("error")
                    .is_none(),
                "{response}"
            );
            assert!(app.state.workspaces.is_empty());
            assert!(root.path().is_dir());
            let message = stale_terminal_message(&mut app, terminal.as_str());
            assert!(
                message.contains(&format!("last recorded it in {pane}")),
                "{message}"
            );
            drop(app);
            std::fs::remove_dir(root.path()).unwrap();
            if !fail_at_start {
                std::fs::rename(&saved, root.path()).unwrap();
            }

            let mut recovered = self::app();
            let pane_id = recovered.state.workspaces[0].tabs[0].root_pane;
            report(&mut recovered, pane_id, "recovered", 1, "startup");
            let events = crate::persist::logbook::read(&root.path()).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(
                serde_json::to_value(&events[0]).unwrap()["key"]["value"],
                "recovered"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn logbook_failed_seed_is_retried_without_publishing_a_partial_layout() {
        use std::os::unix::ffi::OsStringExt;
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let mut app = app_with_policy(AppPolicy::TEST);
        let first = app.state.workspaces[0].tabs[0].root_pane;
        let second = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        for (pane_id, value) in [(first, "first"), (second, "second")] {
            let pane = app.public_pane_id(0, pane_id).unwrap();
            rename(&mut app, &pane, Some(value), None);
            report(&mut app, pane_id, value, 1, "startup");
        }
        let terminal = app.state.terminal_id_for_pane(0, second).unwrap();
        app.state.terminals.get_mut(&terminal).unwrap().cwd =
            std::ffi::OsString::from_vec(vec![0xff]).into();
        app.policy.persist_session = true;
        app.initialize_logbook();
        settle(&mut app);
        assert!(
            !root.path().exists(),
            "a failed seed must not mark initialization complete"
        );
        app.state.terminals.get_mut(&terminal).unwrap().cwd = "project".into();
        app.initialize_logbook();
        settle(&mut app);
        let events = crate::persist::logbook::read(&root.path()).unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(
            serde_json::to_value(&events[0]).unwrap()["key"]["value"],
            "first"
        );
        assert_eq!(
            serde_json::to_value(&events[2]).unwrap()["key"]["value"],
            "second"
        );
        app.initialize_logbook();
        settle(&mut app);
        assert_eq!(crate::persist::logbook::read(&root.path()).unwrap(), events);
    }

    #[test]
    fn logbook_repeated_accepted_report_recovers_a_failed_append() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let mut app = app();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let saved = root.path().with_extension("saved");
        std::fs::rename(root.path(), &saved).unwrap();
        std::fs::create_dir(root.path()).unwrap();
        report(&mut app, pane_id, "session", 1, "startup");
        assert!(std::fs::read(&saved).unwrap().is_empty());
        std::fs::remove_dir(root.path()).unwrap();
        std::fs::rename(saved, root.path()).unwrap();
        report(&mut app, pane_id, "session", 2, "resume");
        let events = crate::persist::logbook::read(&root.path()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            serde_json::to_value(&events[0]).unwrap()["key"]["value"],
            "session"
        );
        report(&mut app, pane_id, "session", 3, "resume");
        assert_eq!(crate::persist::logbook::read(&root.path()).unwrap(), events);
    }

    #[test]
    fn logbook_keeps_labels_and_parent_after_hook_authority_accepts_session() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let pane = app.public_pane_id(0, pane_id).unwrap();
        let terminal = app.state.terminal_id_for_pane(0, pane_id).unwrap();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = "project".into();
        let parent_path = root.root.join("parent.jsonl").display().to_string();
        let child_path = root.root.join("child.jsonl").display().to_string();
        app.handle_internal_event(AppEvent::AgentProcessDetected {
            pane_id,
            agent: crate::detect::Agent::Pi,
            observed_at: std::time::Instant::now(),
            reading: crate::events::StatusReading::Provisional,
        });
        app.handle_internal_event(AppEvent::AgentSessionReported {
            pane_id,
            source: "herdr:pi".into(),
            agent_label: "pi".into(),
            seq: Some(1),
            session_ref: crate::agent_resume::AgentSessionRef::path(&parent_path),
            session_start_source: Some("startup".into()),
        });
        app.handle_internal_event(AppEvent::HookStateReported {
            pane_id,
            source: "herdr:pi".into(),
            agent_label: "pi".into(),
            seq: Some(2),
            state: crate::detect::AgentState::Idle,
            message: None,
            cancelled: false,
            session_ref: crate::agent_resume::AgentSessionRef::path(&parent_path),
        });
        rename(&mut app, &pane, Some("personal label"), None);
        rename(
            &mut app,
            &pane,
            Some("automatic label"),
            Some(LabelSource::Editor),
        );
        app.handle_internal_event(AppEvent::AgentSessionReported {
            pane_id,
            source: "herdr:pi".into(),
            agent_label: "pi".into(),
            seq: Some(3),
            session_ref: crate::agent_resume::AgentSessionRef::path(&child_path),
            session_start_source: Some("fork".into()),
        });
        let parent = json!({"agent":"pi","kind":"path","value":parent_path});
        let child = json!({"agent":"pi","kind":"path","value":child_path});
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":parent,"cwd":"project"}),
                json!({"type":"label_worn","key":parent,"pane":pane,"label":"personal label","source":"person"}),
                json!({"type":"label_worn","key":parent,"pane":pane,"label":"automatic label","source":"editor"}),
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":child,"cwd":"project"}),
                json!({"type":"label_worn","key":child,"pane":pane,"label":"automatic label","source":"editor"}),
                json!({"type":"parent","child":child,"parent":parent}),
            ]
        );
    }

    fn assert_logbook_pane_reuse(reopen: bool) {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        app.state.workspaces[0].id = "wreuse".into();
        let first_id = app.state.workspaces[0].tabs[0].root_pane;
        let pane = app.public_pane_id(0, first_id).unwrap();
        let first_terminal = app.state.terminal_id_for_pane(0, first_id).unwrap();
        app.state.terminals.get_mut(&first_terminal).unwrap().cwd = "project".into();
        rename(&mut app, &pane, Some("same label"), None);
        report(&mut app, first_id, "same-session", 1, "startup");
        let response = app.handle_api_request(Request {
            id: "close".into(),
            method: Method::PaneClose(PaneCloseParams::new(pane.clone())),
        });
        assert!(
            serde_json::from_str::<Value>(&response)
                .unwrap()
                .get("error")
                .is_none(),
            "{response}"
        );
        settle(&mut app);
        let closed = std::fs::read(root.path()).unwrap();
        if reopen {
            drop(app);
            app = app_with_policy(AppPolicy::TEST);
            app.policy.persist_session = true;
            app.initialize_logbook();
            settle(&mut app);
        }
        app.state.workspaces = vec![Workspace::test_new("recreated")];
        app.state.workspaces[0].id = "wreuse".into();
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        let next_id = app.state.workspaces[0].tabs[0].root_pane;
        let next_terminal = app.state.terminal_id_for_pane(0, next_id).unwrap();
        assert_eq!(
            app.public_pane_id(0, next_id).as_deref(),
            Some(pane.as_str())
        );
        assert_ne!(first_terminal, next_terminal);
        app.state.terminals.get_mut(&next_terminal).unwrap().cwd = "project".into();
        rename(&mut app, &pane, Some("same label"), None);
        report(&mut app, next_id, "same-session", 1, "resume");
        report(&mut app, next_id, "same-session", 2, "resume");
        let key = json!({"agent":"claude","kind":"id","value":"same-session"});
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![
                json!({"type":"session_reported","pane":pane,"terminal":first_terminal,"key":key,"cwd":"project"}),
                json!({"type":"label_worn","pane":pane,"key":key,"label":"same label","source":"person"}),
                json!({"type":"pane_closed","pane":pane,"by":"api","session":{"agent":"claude","id":"same-session"}}),
                json!({"type":"session_reported","pane":pane,"terminal":next_terminal,"key":key,"cwd":"project"}),
                json!({"type":"label_worn","pane":pane,"key":key,"label":"same label","source":"person"}),
            ]
        );
        assert!(std::fs::read(root.path()).unwrap().starts_with(&closed));
    }

    #[test]
    fn logbook_pane_reuse_records_session_and_label_after_close() {
        assert_logbook_pane_reuse(false);
    }

    #[test]
    fn logbook_pane_reuse_records_session_and_label_after_replay() {
        assert_logbook_pane_reuse(true);
    }

    #[test]
    fn logbook_paused_writer_does_not_block_app_actions_and_shutdown_drains_in_order() {
        use std::time::Duration;
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let pane = app.public_pane_id(0, pane_id).unwrap();
        let terminal = app.state.terminal_id_for_pane(0, pane_id).unwrap();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = "project".into();
        let paused = app.logbook_writer.as_ref().unwrap().pause_for_test();
        assert!(!app
            .logbook_writer
            .as_ref()
            .unwrap()
            .drain_timeout(Duration::from_millis(10)));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let action_pane = pane.clone();
        let action_terminal = terminal.clone();
        let actions = std::thread::spawn(move || {
            app.handle_internal_event(AppEvent::AgentSessionReported {
                pane_id,
                source: "herdr:claude".into(),
                agent_label: "claude".into(),
                seq: Some(1),
                session_ref: crate::agent_resume::AgentSessionRef::id("session"),
                session_start_source: Some("startup".into()),
            });
            let renamed = app.handle_api_request(Request {
                id: "rename".into(),
                method: Method::PaneRename(PaneRenameParams {
                    pane_id: action_pane.clone(),
                    label: Some("queued label".into()),
                    source: None,
                    kept_through: None,
                }),
            });
            let closed = app.handle_api_request(Request {
                id: "close".into(),
                method: Method::PaneClose(PaneCloseParams::new(action_pane)),
            });
            let stale = stale_terminal_message(&mut app, action_terminal.as_str());
            done_tx.send((app, renamed, closed, stale)).unwrap();
        });
        let result = done_rx.recv_timeout(Duration::from_secs(5));
        let while_paused = std::fs::read(root.path()).unwrap();
        drop(paused);
        actions.join().unwrap();
        let (mut app, renamed, closed, stale) =
            result.expect("app actions must finish while the writer is paused");
        assert!(
            stale.contains(&format!("last recorded it in {pane}")),
            "{stale}"
        );
        assert!(
            while_paused.is_empty(),
            "the worker must remain paused throughout the actions"
        );
        for response in [renamed, closed] {
            assert!(
                serde_json::from_str::<Value>(&response)
                    .unwrap()
                    .get("error")
                    .is_none(),
                "{response}"
            );
        }
        app.save_session_on_shutdown();
        let key = json!({"agent":"claude","kind":"id","value":"session"});
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![
                json!({"type":"session_reported","pane":pane,"terminal":terminal,"key":key,"cwd":"project"}),
                json!({"type":"label_worn","pane":pane,"key":key,"label":"queued label","source":"person"}),
                json!({"type":"pane_closed","pane":pane,"by":"api","session":{"agent":"claude","id":"session"}}),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn logbook_handoff_reconciles_absent_panes_before_late_close() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut old = app();
        old.state.workspaces[0].id = "wreuse".into();
        let old_id = old.state.workspaces[0].tabs[0].root_pane;
        let pane = old.public_pane_id(0, old_id).unwrap();
        let old_terminal = old.state.terminal_id_for_pane(0, old_id).unwrap();
        old.state.terminals.get_mut(&old_terminal).unwrap().cwd = "project".into();
        rename(&mut old, &pane, Some("same label"), None);
        report(&mut old, old_id, "same-session", 1, "startup");
        let persisted = std::fs::read(root.path()).unwrap();

        let paused = old.logbook_writer.as_ref().unwrap().pause_for_test();
        let response = old.handle_api_request(Request {
            id: "close".into(),
            method: Method::PaneClose(PaneCloseParams::new(pane.clone())),
        });
        assert!(
            serde_json::from_str::<Value>(&response)
                .unwrap()
                .get("error")
                .is_none(),
            "{response}"
        );
        assert!(old.state.workspaces.is_empty());
        old.drain_logbook();
        assert_eq!(
            std::fs::read(root.path()).unwrap(),
            persisted,
            "close is still stalled after the handoff drain deadline"
        );

        // Import the live layout, then replay while the predecessor's close is
        // still absent from the file. Reconciliation must not edit the history.
        let mut replacement = app_with_policy(AppPolicy::TEST);
        replacement.state.workspaces = std::mem::take(&mut old.state.workspaces);
        replacement.state.terminals.clear();
        replacement.state.active = None;
        replacement.policy.persist_session = true;
        replacement.initialize_logbook();
        settle(&mut replacement);
        assert_eq!(std::fs::read(root.path()).unwrap(), persisted);

        drop(paused);
        settle(&mut old);
        let key = json!({"agent":"claude","kind":"id","value":"same-session"});
        let mut expected = vec![
            json!({"type":"session_reported","pane":pane,"terminal":old_terminal,"key":key,"cwd":"project"}),
            json!({"type":"label_worn","pane":pane,"key":key,"label":"same label","source":"person"}),
            json!({"type":"pane_closed","pane":pane,"by":"api","session":{"agent":"claude","id":"same-session"}}),
        ];
        assert_eq!(rows(&mut old, &root.path(), before), expected);

        replacement.state.workspaces = vec![Workspace::test_new("recreated")];
        replacement.state.workspaces[0].id = "wreuse".into();
        replacement.state.ensure_test_terminals();
        replacement.state.active = Some(0);
        let next_id = replacement.state.workspaces[0].tabs[0].root_pane;
        let next_terminal = replacement.state.terminal_id_for_pane(0, next_id).unwrap();
        assert_eq!(
            replacement.public_pane_id(0, next_id).as_deref(),
            Some(pane.as_str())
        );
        assert_ne!(old_terminal, next_terminal);
        replacement
            .state
            .terminals
            .get_mut(&next_terminal)
            .unwrap()
            .cwd = "project".into();
        rename(&mut replacement, &pane, Some("same label"), None);
        report(&mut replacement, next_id, "same-session", 1, "resume");
        report(&mut replacement, next_id, "same-session", 2, "resume");
        expected.extend([
            json!({"type":"session_reported","pane":pane,"terminal":next_terminal,"key":key,"cwd":"project"}),
            json!({"type":"label_worn","pane":pane,"key":key,"label":"same label","source":"person"}),
        ]);
        assert_eq!(rows(&mut replacement, &root.path(), before), expected);
        assert!(std::fs::read(root.path()).unwrap().starts_with(&persisted));
    }

    #[test]
    fn logbook_pane_closed_parses_legacy_lines_and_round_trips_close_metadata() {
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        std::fs::create_dir_all(root.path().parent().unwrap()).unwrap();
        let lines = [
            json!({"type":"pane_closed","pane":"w1:p1","at":1700000000000_u64}),
            json!({"type":"pane_closed","pane":"w1:p2","by":"desk","at":1700000001000_u64}),
            json!({"type":"pane_closed","pane":"w1:p3","by":"phone","reason":"dormant","age_secs":7200,"debrief":{"outcome":"finished","memories":2,"skill_version":"1"},"session":{"agent":"claude","id":"session-3"},"at":1700000002000_u64}),
            json!({"type":"pane_closed","pane":"w1:p4","by":"cli","reason":"ended","age_secs":180,"debrief":{"outcome":"skipped","skill_version":"1"},"at":1700000003000_u64}),
            json!({"type":"pane_closed","pane":"w1:p5","by":"api","reason":"plain-shell","debrief":{"outcome":"abandoned"},"at":1700000004000_u64}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(root.path(), text).unwrap();

        let events = crate::persist::logbook::read(&root.path()).unwrap();
        assert_eq!(events.len(), lines.len());
        assert_eq!(
            events[0],
            crate::persist::logbook::Event::PaneClosed {
                pane: "w1:p1".into(),
                by: None,
                reason: None,
                age_secs: None,
                debrief: None,
                session: None,
                at: 1700000000000,
            }
        );
        assert_eq!(serde_json::to_value(&events).unwrap(), json!(lines));
    }

    #[test]
    fn logbook_records_close_by_and_reason_across_desk_cli_phone_api_and_cascades() {
        use crate::api::schema::PaneCloseBy;
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        app.state.workspaces[0].id = "wclose".into();
        for _ in 0..5 {
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        }
        let tab2 = app.state.workspaces[0].test_add_tab(None);
        app.state.workspaces[0].active_tab = tab2;
        app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].active_tab = 0;
        let mut ws2 = Workspace::test_new("cascade");
        ws2.id = "wcascade".into();
        ws2.test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces.push(ws2);
        let mut ws3 = Workspace::test_new("last-pane");
        ws3.id = "wlast".into();
        app.state.workspaces.push(ws3);
        app.state.ensure_test_terminals();

        let tab1_panes = app.state.pane_ids_for_tab(0, 0);
        let p_desk = app.public_pane_id(0, tab1_panes[0]).unwrap();
        let p_cli = app.public_pane_id(0, tab1_panes[1]).unwrap();
        let p_phone = app.public_pane_id(0, tab1_panes[2]).unwrap();
        let p_api_endpoint_id = app.public_pane_id(0, tab1_panes[3]).unwrap();
        let p_api_cli_id = app.public_pane_id(0, tab1_panes[4]).unwrap();
        let died_id = tab1_panes[5];
        let p_died = app.public_pane_id(0, died_id).unwrap();
        let tab2_id = app.public_tab_id(0, tab2).unwrap();
        let tab2_panes: Vec<_> = app
            .state
            .pane_ids_for_tab(0, tab2)
            .into_iter()
            .map(|id| app.public_pane_id(0, id).unwrap())
            .collect();
        let ws2_panes: Vec<_> = app
            .state
            .pane_ids_for_workspace(1)
            .into_iter()
            .map(|id| app.public_pane_id(1, id).unwrap())
            .collect();
        let p_last = app
            .public_pane_id(2, app.state.pane_ids_for_workspace(2)[0])
            .unwrap();

        for request in [
            Request {
                id: "desk-close".into(),
                method: Method::PaneClose(PaneCloseParams {
                    pane_id: p_desk.clone(),
                    by: Some(PaneCloseBy::Desk),
                    reason: None,
                }),
            },
            Request {
                id: "cli:pane:close".into(),
                method: Method::PaneClose(PaneCloseParams {
                    pane_id: p_cli.clone(),
                    by: Some(PaneCloseBy::Cli),
                    reason: None,
                }),
            },
            Request {
                id: "phone-close".into(),
                method: Method::PaneClose(PaneCloseParams {
                    pane_id: p_phone.clone(),
                    by: Some(PaneCloseBy::Phone),
                    reason: Some("dormant".into()),
                }),
            },
            Request {
                id: "endpoint:example".into(),
                method: Method::PaneClose(PaneCloseParams::new(p_api_endpoint_id.clone())),
            },
            Request {
                id: "cli:example".into(),
                method: Method::PaneClose(PaneCloseParams::new(p_api_cli_id.clone())),
            },
            Request {
                id: "client-shell:tab".into(),
                method: Method::TabClose(crate::api::schema::TabTarget { tab_id: tab2_id }),
            },
            Request {
                id: "cli:workspace:close".into(),
                method: Method::WorkspaceClose(crate::api::schema::WorkspaceCloseParams {
                    workspace_id: "wcascade".into(),
                    close_group: false,
                }),
            },
            Request {
                id: "phone-last-pane".into(),
                method: Method::PaneClose(PaneCloseParams {
                    pane_id: p_last.clone(),
                    by: Some(PaneCloseBy::Phone),
                    reason: Some("ended".into()),
                }),
            },
        ] {
            let response = app.handle_api_request(request);
            assert!(
                serde_json::from_str::<Value>(&response)
                    .unwrap()
                    .get("error")
                    .is_none(),
                "{response}"
            );
        }
        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: died_id,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });

        let mut expected = vec![
            json!({"type":"pane_closed","pane":p_desk,"by":"desk"}),
            json!({"type":"pane_closed","pane":p_cli,"by":"cli"}),
            json!({"type":"pane_closed","pane":p_phone,"by":"phone","reason":"dormant"}),
            json!({"type":"pane_closed","pane":p_api_endpoint_id,"by":"api"}),
            json!({"type":"pane_closed","pane":p_api_cli_id,"by":"api"}),
        ];
        expected.extend(
            tab2_panes
                .into_iter()
                .map(|pane| json!({"type":"pane_closed","pane":pane,"by":"api"})),
        );
        expected.extend(
            ws2_panes
                .into_iter()
                .map(|pane| json!({"type":"pane_closed","pane":pane,"by":"api"})),
        );
        expected.push(json!({"type":"pane_closed","pane":p_last,"by":"phone","reason":"ended"}));
        expected.push(json!({"type":"pane_closed","pane":p_died}));
        assert_eq!(rows(&mut app, &root.path(), before), expected);
    }

    #[test]
    fn logbook_close_records_hosting_session_after_deduplicated_return_and_after_pane_move() {
        use crate::api::schema::{PaneCloseBy, PaneMoveDestination, PaneMoveParams};
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let root = ConfigRoot::new();
        let before = crate::pane::unix_now_secs() * 1000;
        let mut app = app();
        app.state.workspaces[0].id = "w1".into();
        let moved_pane_id =
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        let mut ws2 = Workspace::test_new("second");
        ws2.id = "w2".into();
        app.state.workspaces.push(ws2);
        app.state.ensure_test_terminals();

        let aba_pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let aba_pane = app.public_pane_id(0, aba_pane_id).unwrap();
        let aba_terminal = app.state.terminal_id_for_pane(0, aba_pane_id).unwrap();
        app.state.terminals.get_mut(&aba_terminal).unwrap().cwd = "project".into();
        report(&mut app, aba_pane_id, "session-a", 1, "startup");
        report(&mut app, aba_pane_id, "session-b", 2, "clear");
        report(&mut app, aba_pane_id, "session-a", 3, "resume");

        let moved_before = app.public_pane_id(0, moved_pane_id).unwrap();
        let moved_terminal = app.state.terminal_id_for_pane(0, moved_pane_id).unwrap();
        app.state.terminals.get_mut(&moved_terminal).unwrap().cwd = "project".into();
        report(&mut app, moved_pane_id, "session-moved", 1, "startup");

        let move_response = app.handle_api_request(Request {
            id: "move".into(),
            method: Method::PaneMove(PaneMoveParams {
                pane_id: moved_before.clone(),
                destination: PaneMoveDestination::NewTab {
                    workspace_id: Some("w2".into()),
                    label: None,
                },
                focus: false,
            }),
        });
        let move_json: Value = serde_json::from_str(&move_response).unwrap();
        assert!(move_json.get("error").is_none(), "{move_response}");
        let moved_after = move_json["result"]["move_result"]["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(moved_before, moved_after);

        for (pane_id, reason) in [(&aba_pane, "ended"), (&moved_after, "dormant")] {
            let response = app.handle_api_request(Request {
                id: "close".into(),
                method: Method::PaneClose(PaneCloseParams {
                    pane_id: pane_id.clone(),
                    by: Some(PaneCloseBy::Phone),
                    reason: Some(reason.into()),
                }),
            });
            assert!(
                serde_json::from_str::<Value>(&response)
                    .unwrap()
                    .get("error")
                    .is_none(),
                "{response}"
            );
        }

        set_test_reach(&mut app);
        let message = stale_terminal_message(&mut app, moved_terminal.as_str());
        assert!(
            message.contains(&format!("logbook-host/{moved_after}")),
            "{message}"
        );
        assert!(
            !message.contains(&format!("logbook-host/{moved_before}")),
            "{message}"
        );

        let key_a = json!({"agent":"claude","kind":"id","value":"session-a"});
        let key_b = json!({"agent":"claude","kind":"id","value":"session-b"});
        let key_moved = json!({"agent":"claude","kind":"id","value":"session-moved"});
        assert_eq!(
            rows(&mut app, &root.path(), before),
            vec![
                json!({"type":"session_reported","pane":aba_pane,"terminal":aba_terminal,"key":key_a,"cwd":"project"}),
                json!({"type":"session_reported","pane":aba_pane,"terminal":aba_terminal,"key":key_b,"cwd":"project"}),
                json!({"type":"session_reported","pane":moved_before,"terminal":moved_terminal,"key":key_moved,"cwd":"project"}),
                json!({"type":"pane_moved","pane":moved_after,"terminal":moved_terminal}),
                json!({"type":"pane_closed","pane":aba_pane,"by":"phone","reason":"ended","session":{"agent":"claude","id":"session-a"}}),
                json!({"type":"pane_closed","pane":moved_after,"by":"phone","reason":"dormant","session":{"agent":"claude","id":"session-moved"}}),
            ]
        );
        drop(app);
        let mut reopened = self::app();
        set_test_reach(&mut reopened);
        let message = stale_terminal_message(&mut reopened, moved_terminal.as_str());
        assert!(
            message.contains(&format!("logbook-host/{moved_after}")),
            "{message}"
        );
    }
}
