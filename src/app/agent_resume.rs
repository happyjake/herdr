use std::time::Instant;

use bytes::Bytes;
use ratatui::layout::Rect;

use super::App;

struct PendingAgentResumeCandidate {
    pane_id: crate::layout::PaneId,
    terminal_id: crate::terminal::TerminalId,
    cwd: std::path::PathBuf,
    plan: crate::agent_resume::AgentResumePlan,
    rows: u16,
    cols: u16,
}

impl App {
    pub(crate) fn has_pending_agent_resumes(&self) -> bool {
        self.state
            .terminals
            .values()
            .any(|terminal| terminal.pending_agent_resume_plan.is_some())
    }

    pub(crate) fn sync_pending_agent_resume_deadline(&mut self, now: Instant) {
        if !self.has_pending_agent_resumes() {
            self.pending_agent_resume_deadline = None;
            self.next_agent_resume_at = None;
            return;
        }
        if self.pending_agent_resume_candidates().is_empty() {
            self.pending_agent_resume_deadline = None;
            return;
        }
        if let Some(next) = self.next_agent_resume_at {
            self.pending_agent_resume_deadline = Some(next);
        } else {
            self.pending_agent_resume_deadline
                .get_or_insert(now + super::PENDING_AGENT_RESUME_THEME_WAIT);
        }
    }

    pub(crate) fn pending_agent_resume_due(&self, now: Instant) -> bool {
        self.pending_agent_resume_deadline
            .is_some_and(|deadline| now >= deadline)
    }

    pub(crate) fn start_pending_agent_resumes(
        &mut self,
        now: Instant,
        allow_empty_theme: bool,
    ) -> bool {
        // Geometry/theme events can also enter here; they must not bypass spacing.
        if self.next_agent_resume_at.is_some_and(|next| now < next) {
            return false;
        }
        let pending = self.pending_agent_resume_candidates();
        let mut changed = false;
        for PendingAgentResumeCandidate {
            pane_id,
            terminal_id,
            cwd,
            plan,
            rows,
            cols,
        } in pending
        {
            if self.terminal_runtimes.get(&terminal_id).is_some() {
                continue;
            }
            changed |= self.start_pending_agent_resume(
                pane_id,
                terminal_id,
                cwd,
                plan,
                rows,
                cols,
                allow_empty_theme,
            );
            if changed && !self.startup_per_agent_delay.is_zero() {
                self.next_agent_resume_at = Some(now + self.startup_per_agent_delay);
                self.pending_agent_resume_deadline = self.next_agent_resume_at;
                break;
            }
        }

        if changed {
            self.schedule_session_save();
        }
        if !self.has_pending_agent_resumes() || self.pending_agent_resume_candidates().is_empty() {
            self.pending_agent_resume_deadline = None;
        }
        if !self.has_pending_agent_resumes() {
            self.next_agent_resume_at = None;
        }
        changed
    }

    fn pending_agent_resume_candidates(&self) -> Vec<PendingAgentResumeCandidate> {
        let terminal_area = self.state.view.terminal_area;
        if terminal_area.width == 0 || terminal_area.height == 0 {
            return Vec::new();
        };

        let mut pending = Vec::new();
        for (ws_idx, ws) in self.state.workspaces.iter().enumerate() {
            for (tab_idx, tab) in ws.tabs.iter().enumerate() {
                for info in
                    self.pending_agent_resume_pane_infos(ws_idx, tab_idx, tab, terminal_area)
                {
                    let Some(pane) = tab.panes.get(&info.id) else {
                        continue;
                    };
                    if self
                        .terminal_runtimes
                        .get(&pane.attached_terminal_id)
                        .is_some()
                    {
                        continue;
                    }
                    let Some(terminal) = self.state.terminals.get(&pane.attached_terminal_id)
                    else {
                        continue;
                    };
                    let Some(plan) = terminal.pending_agent_resume_plan.clone() else {
                        continue;
                    };
                    pending.push(PendingAgentResumeCandidate {
                        pane_id: info.id,
                        terminal_id: pane.attached_terminal_id.clone(),
                        cwd: terminal.cwd.clone(),
                        plan,
                        rows: info.inner_rect.height,
                        cols: info.inner_rect.width,
                    });
                }
            }
        }
        pending
    }

    fn pending_agent_resume_pane_infos(
        &self,
        ws_idx: usize,
        tab_idx: usize,
        tab: &crate::workspace::Tab,
        terminal_area: Rect,
    ) -> Vec<crate::layout::PaneInfo> {
        let mut pane_infos = derived_pending_agent_resume_pane_infos(
            tab,
            terminal_area,
            self.state.pane_borders,
            self.state.pane_gaps,
            self.state.pane_outer_borders,
        );

        if self.state.active == Some(ws_idx)
            && self
                .state
                .workspaces
                .get(ws_idx)
                .is_some_and(|ws| tab_idx == ws.active_tab_index())
        {
            for visible_info in &self.state.view.pane_infos {
                if let Some(info) = pane_infos
                    .iter_mut()
                    .find(|info| info.id == visible_info.id)
                {
                    *info = visible_info.clone();
                } else {
                    pane_infos.push(visible_info.clone());
                }
            }
        }

        pane_infos
    }

    pub(crate) fn start_pending_agent_resume_for_terminal(
        &mut self,
        terminal_id: &crate::terminal::TerminalId,
        rows: u16,
        cols: u16,
        allow_empty_theme: bool,
    ) -> bool {
        if self.terminal_runtimes.get(terminal_id).is_some() {
            return false;
        }
        let Some((pane_id, cwd, plan)) = self.state.workspaces.iter().find_map(|ws| {
            ws.tabs.iter().find_map(|tab| {
                tab.layout.pane_ids().into_iter().find_map(|pane_id| {
                    let pane = tab.panes.get(&pane_id)?;
                    if &pane.attached_terminal_id != terminal_id {
                        return None;
                    }
                    let terminal = self.state.terminals.get(terminal_id)?;
                    Some((
                        pane_id,
                        terminal.cwd.clone(),
                        terminal.pending_agent_resume_plan.clone()?,
                    ))
                })
            })
        }) else {
            return false;
        };

        let changed = self.start_pending_agent_resume(
            pane_id,
            terminal_id.clone(),
            cwd,
            plan,
            rows,
            cols,
            allow_empty_theme,
        );
        if changed {
            self.schedule_session_save();
        }
        if !self.has_pending_agent_resumes() {
            self.pending_agent_resume_deadline = None;
        }
        changed
    }

    /// A detector or hook event can reach the queue before the delivery
    /// wakeup. In either order, publish any work already visible at input.
    pub(super) fn reconcile_resume_input(&mut self, pane_id: crate::layout::PaneId) {
        let Some((ws, pane)) = self.find_pane(pane_id) else {
            return;
        };
        let now = crate::pane::unix_now_secs();
        if !pane.is_resume_settling_at(now)
            || !self
                .state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws, pane_id)
                .is_some_and(crate::terminal::TerminalRuntime::received_input)
        {
            return;
        }
        let terminal_id = pane.attached_terminal_id.clone();
        for pane in self
            .state
            .workspaces
            .iter_mut()
            .flat_map(|ws| &mut ws.tabs)
            .flat_map(|tab| tab.panes.values_mut())
            .filter(|pane| pane.attached_terminal_id == terminal_id)
        {
            pane.clear_resume_settling();
            pane.seen = true;
        }
        let updates = self
            .state
            .resolve_agent_status_for_terminal_at(&terminal_id, now);
        self.emit_agent_status_resolutions(updates);
    }

    fn fail_pending_agent_resume(
        &mut self,
        terminal_id: &crate::terminal::TerminalId,
        reason: String,
    ) {
        if let Some(terminal) = self.state.terminals.get_mut(terminal_id) {
            let session = terminal.persisted_agent_session.take();
            terminal.clear_agent_runtime_identity_after_respawn();
            if let Some(session) = session {
                terminal.set_persisted_agent_session(session);
            }
            terminal.fail_restore(reason, None);
            terminal.revision = terminal.revision.saturating_add(1);
        }
        let updates = self
            .state
            .resolve_agent_status_for_terminal_at(terminal_id, crate::pane::unix_now_secs());
        self.emit_agent_status_resolutions(updates);
    }

    fn start_pending_agent_resume(
        &mut self,
        pane_id: crate::layout::PaneId,
        terminal_id: crate::terminal::TerminalId,
        cwd: std::path::PathBuf,
        plan: crate::agent_resume::AgentResumePlan,
        rows: u16,
        cols: u16,
        allow_empty_theme: bool,
    ) -> bool {
        let host_terminal_theme = self.state.host_terminal_theme;
        if host_terminal_theme.is_empty() && !allow_empty_theme {
            return false;
        }

        let Some(resume_command) = shell_command_from_argv(&plan.argv) else {
            tracing::warn!(
                pane = pane_id.raw(),
                terminal = %terminal_id,
                agent = %plan.agent,
                "failed to start deferred agent resume with empty argv"
            );
            self.fail_pending_agent_resume(
                &terminal_id,
                "The saved resume command is empty.".into(),
            );
            return true;
        };
        let Some(launch_env) = self
            .find_pane(pane_id)
            .and_then(|(ws_idx, _)| self.pane_launch_env(ws_idx, pane_id, Vec::new()))
        else {
            self.fail_pending_agent_resume(
                &terminal_id,
                "The saved pane has no launch environment.".into(),
            );
            return true;
        };

        if !cwd.is_dir() {
            self.fail_pending_agent_resume(
                &terminal_id,
                "Saved directory is unavailable. Restore the directory and restart this session."
                    .into(),
            );
            return true;
        }

        let runtime = match crate::terminal::TerminalRuntime::spawn(
            pane_id,
            rows,
            cols,
            cwd,
            self.state.pane_scrollback_limit_bytes,
            host_terminal_theme,
            self.state.host_terminal_appearance,
            crate::pane::PaneShellConfig::new(&self.state.default_shell, self.state.shell_mode),
            &launch_env,
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        ) {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::warn!(
                    pane = pane_id.raw(),
                    terminal = %terminal_id,
                    agent = %plan.agent,
                    err = %err,
                    "failed to start shell for deferred agent resume"
                );
                self.fail_pending_agent_resume(&terminal_id, format!("Could not start the saved shell: {err}. Fix the shell configuration and restart this session."));
                return true;
            }
        };

        if let Some(terminal) = self.state.terminals.get(&terminal_id) {
            runtime.restore_input_or_command_at(terminal.input_or_command_at);
        }
        let mut input = resume_command;
        input.push('\r');
        if let Err(err) = runtime.try_send_bytes_with_activity(Bytes::from(input), false) {
            tracing::warn!(
                pane = pane_id.raw(),
                terminal = %terminal_id,
                agent = %plan.agent,
                err = %err,
                "failed to send deferred agent resume command to shell"
            );
            runtime.shutdown();
            // The shell is gone. Resolve the hold against its cleared identity.
            let updates = self.state.clear_agent_identity_after_respawn(&terminal_id);
            self.emit_agent_status_resolutions(updates);
            return false;
        }

        runtime.watch_resume_input(
            pane_id,
            self.event_tx.clone(),
            crate::pane::AGENT_RESUME_SETTLE_DEADLINE_SECS,
        );
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.pending_agent_resume_plan = None;
            terminal.respawn_shell_on_exit = false;
        }
        // Queuing the command only starts the resume. The event loop reads
        // the next status deadline directly from the panes on every wakeup.
        let now = crate::pane::unix_now_secs();
        for pane in self
            .state
            .workspaces
            .iter_mut()
            .flat_map(|ws| &mut ws.tabs)
            .flat_map(|tab| tab.panes.values_mut())
            .filter(|pane| pane.attached_terminal_id == terminal_id)
        {
            pane.arm_agent_resume_settle(now, crate::pane::AGENT_RESUME_SETTLE_DEADLINE_SECS);
        }
        true
    }
}

fn derived_pending_agent_resume_pane_infos(
    tab: &crate::workspace::Tab,
    terminal_area: Rect,
    pane_borders: crate::config::PaneBordersConfig,
    pane_gaps: bool,
    pane_outer_borders: bool,
) -> Vec<crate::layout::PaneInfo> {
    crate::ui::apply_pane_chrome(
        tab.layout.panes(terminal_area),
        pane_borders,
        pane_gaps,
        pane_outer_borders,
    )
    .into_iter()
    .map(|mut info| {
        let pane_inner = crate::ui::pane_inner_rect(info.rect, info.borders);
        info.inner_rect = stable_terminal_inner_rect(pane_inner);
        info
    })
    .collect()
}

fn stable_terminal_inner_rect(pane_inner: Rect) -> Rect {
    if pane_inner.width <= 4 {
        return pane_inner;
    }

    Rect::new(
        pane_inner.x,
        pane_inner.y,
        pane_inner.width.saturating_sub(1),
        pane_inner.height,
    )
}

fn shell_command_from_argv(argv: &[String]) -> Option<String> {
    let mut parts = argv.iter();
    let first = shell_quote(parts.next()?);
    let mut command = first;
    for part in parts {
        command.push(' ');
        command.push_str(&shell_quote(part));
    }
    Some(command)
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'='
            )
    }) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn test_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        )
    }

    #[cfg(unix)]
    fn pending_app(
        status: crate::api::schema::AgentStatus,
    ) -> (App, crate::layout::PaneId, crate::terminal::TerminalId) {
        use crate::api::schema::AgentStatus;
        let mut app = test_app();
        let mut ws = crate::workspace::Workspace::test_new("restored");
        let id = ws.tabs[0].root_pane;
        let terminal = ws.terminal_id(id).unwrap().clone();
        let pane = ws.pane_state_mut(id).unwrap();
        *pane = crate::pane::PaneState::restored(
            terminal.clone(),
            status,
            1000,
            crate::pane::unix_now_secs() - 25,
        );
        pane.seen = status != AgentStatus::Done;
        pane.hold_for_agent_resume();
        app.state.workspaces = vec![ws, crate::workspace::Workspace::test_new("foreground")];
        app.state.active = Some(1);
        app.state.ensure_test_terminals();
        let term = app.state.terminals.get_mut(&terminal).unwrap();
        term.set_detected_state(
            Some(crate::detect::Agent::Pi),
            crate::detect::AgentState::Idle,
        );
        term.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "herdr:pi".into(),
            agent: "pi".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("session").unwrap(),
        });
        term.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "pi".into(),
            argv: long_running_test_argv(),
            dedupe_key: "session".into(),
        });
        app.state.sync_agent_status_clocks_about_at(
            crate::pane::unix_now_secs(),
            id,
            crate::events::StatusReading::Provisional,
        );
        (app, id, terminal)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_notification_survives_blocker_verdict_and_live_handoff_exit() {
        use crate::api::schema::AgentStatus;
        use crate::app::state::ToastKind;
        use crate::detect::{Agent, AgentState};
        use crate::events::{AppEvent, StatusReading};
        for exit in [false, true] {
            let (mut app, id, terminal) = pending_app(if exit {
                AgentStatus::Working
            } else {
                AgentStatus::Done
            });
            let state = &mut app.state;
            state.toast_config.delivery = crate::config::ToastDelivery::Herdr;
            state.toast_config.delay_seconds = 0;
            let term = state.terminals.get_mut(&terminal).unwrap();
            term.pending_agent_resume_plan = None;
            if exit {
                term.set_hook_authority_with_session_ref(
                    "herdr:pi".into(),
                    "pi".into(),
                    AgentState::Working,
                    None,
                    None,
                    Some(1),
                )
                .unwrap();
                assert!(term.full_lifecycle_hook_authority_active());
                let baseline = term.handoff_sequence_baseline();
                term.restore_handoff_sequences(Some(1), None, Some(baseline));
            }
            let pane = state.workspaces[0].pane_state_mut(id).unwrap();
            *pane = crate::pane::PaneState::restored(
                terminal.clone(),
                pane.agent_status(),
                1000,
                crate::pane::unix_now_secs(),
            );
            pane.seen = exit;
            let update = state
                .handle_app_event(AppEvent::StateChanged {
                    pane_id: id,
                    agent: Some(Agent::Pi),
                    state: if exit {
                        AgentState::Idle
                    } else {
                        AgentState::Blocked
                    },
                    visible_blocker: !exit,
                    visible_working: false,
                    process_exited: exit,
                    observed_at: Instant::now(),
                    reading: StatusReading::Verdict,
                })
                .pop()
                .unwrap();
            assert!(!update.suppress_completion);
            assert_eq!(state.workspaces[0].pane_state(id).unwrap().seen, !exit);
            assert_eq!(
                state.terminals[&terminal]
                    .last_agent_completion_seq
                    .is_some(),
                exit
            );
            assert_eq!(
                state.toast.as_ref().map(|toast| toast.kind),
                Some(if exit {
                    ToastKind::Finished
                } else {
                    ToastKind::NeedsAttention
                })
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_preserves_unread_only_for_the_original_agent() {
        use crate::api::schema::AgentStatus;
        use crate::detect::{Agent, AgentState};
        use crate::events::{AppEvent, StatusReading};
        for (captured, detector) in [
            (AgentStatus::Done, Some(Agent::Codex)),
            (AgentStatus::Done, Some(Agent::Pi)),
            (AgentStatus::Done, None),
            (AgentStatus::Idle, None),
        ] {
            let (mut app, id, terminal) = pending_app(captured);
            let state = &mut app.state;
            state.workspaces[0]
                .pane_state_mut(id)
                .unwrap()
                .arm_agent_resume_settle(crate::pane::unix_now_secs(), 90);
            let event = |agent, state| AppEvent::StateChanged {
                pane_id: id,
                agent: Some(agent),
                state,
                visible_blocker: false,
                visible_working: state == AgentState::Working,
                process_exited: false,
                observed_at: Instant::now(),
                reading: StatusReading::Verdict,
            };
            state.handle_app_event(event(Agent::Pi, AgentState::Working));
            if detector == Some(Agent::Codex) {
                state.handle_app_event(event(Agent::Codex, AgentState::Working));
                assert!(state.workspaces[0].pane_state(id).unwrap().seen);
                state.handle_app_event(event(Agent::Codex, AgentState::Idle));
                assert_eq!(
                    state.workspaces[0].pane_state(id).unwrap().agent_status(),
                    AgentStatus::Idle
                );
                continue;
            }
            if detector == Some(Agent::Pi) {
                let updates = state.handle_app_event(AppEvent::HookMetadataReported {
                    pane_id: id,
                    source: "custom:title".into(),
                    agent_label: Some("pi".into()),
                    applies_to_source: None,
                    title: Some("Updated".into()),
                    display_agent: None,
                    state_labels: Default::default(),
                    clear_title: false,
                    clear_display_agent: false,
                    clear_state_labels: false,
                    seq: Some(1),
                    ttl: None,
                });
                assert!(!updates.is_empty());
                assert!(!state.workspaces[0].pane_state(id).unwrap().seen);
                state.handle_app_event(event(Agent::Pi, AgentState::Idle));
            } else {
                state.handle_app_event(AppEvent::HookStateReported {
                    pane_id: id,
                    source: "herdr:pi".into(),
                    agent_label: "pi".into(),
                    state: AgentState::Idle,
                    message: None,
                    seq: Some(1),
                    session_ref: None,
                    cancelled: false,
                });
            }
            let pane = state.workspaces[0].pane_state(id).unwrap();
            assert!(!pane.awaits_agent_status_resolution());
            assert_eq!(pane.agent_status_pair(), (captured, 1000));
            assert_eq!(state.terminals[&terminal].last_agent_completion_seq, None);
            assert!(state.pending_agent_notifications.is_empty() && state.toast.is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_invalid_launch_releases_hold() {
        for empty in [true, false] {
            let (mut app, id, terminal) = pending_app(crate::api::schema::AgentStatus::Idle);
            let mut plan = app.state.terminals[&terminal]
                .pending_agent_resume_plan
                .clone()
                .unwrap();
            let target = if empty {
                plan.argv.clear();
                id
            } else {
                crate::layout::PaneId::alloc()
            };
            app.start_pending_agent_resume(
                target,
                terminal.clone(),
                std::env::current_dir().unwrap(),
                plan,
                24,
                80,
                true,
            );
            assert!(!app.has_pending_agent_resumes());
            assert_eq!(
                app.state.workspaces[0]
                    .pane_state(id)
                    .unwrap()
                    .agent_status(),
                crate::api::schema::AgentStatus::Unknown
            );
            assert!(app.state.terminals[&terminal]
                .effective_agent_label()
                .is_none());
            assert!(!app.state.workspaces[0]
                .pane_state(id)
                .unwrap()
                .awaits_agent_status_resolution());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_spinner_preserves_age_and_unread_without_completion() {
        use crate::api::schema::AgentStatus;
        use crate::detect::{Agent, AgentState};
        use crate::events::{AppEvent, StatusReading};
        for captured in [AgentStatus::Idle, AgentStatus::Done, AgentStatus::Working] {
            let (mut app, id, terminal) = pending_app(captured);
            let boot = crate::pane::unix_now_secs();
            assert!(app
                .state
                .next_agent_status_resolution_deadline(Instant::now())
                .is_none());
            assert!(app.start_pending_agent_resume_for_terminal(&terminal, 24, 80, true));
            assert!(app
                .state
                .next_agent_status_resolution_deadline(Instant::now())
                .is_some());
            let start = Instant::now();
            for (seconds, state, reading) in [
                (0, AgentState::Unknown, StatusReading::Provisional),
                (1, AgentState::Unknown, StatusReading::Verdict),
                (2, AgentState::Working, StatusReading::Provisional),
                (6, AgentState::Working, StatusReading::Verdict),
                (7, AgentState::Idle, StatusReading::Verdict),
            ] {
                app.state.session_dirty = false;
                let updates = app.state.handle_app_event(AppEvent::StateChanged {
                    pane_id: id,
                    agent: Some(Agent::Pi),
                    state,
                    visible_blocker: false,
                    visible_working: state == AgentState::Working,
                    process_exited: false,
                    observed_at: start + std::time::Duration::from_secs(seconds),
                    reading,
                });
                assert!(updates.iter().all(|update| update.suppress_completion));
                app.state.sync_agent_status_clocks();
                let pane = app.state.workspaces[0].pane_state(id).unwrap();
                assert_eq!(pane.seen, captured != AgentStatus::Done);
                if state != AgentState::Idle {
                    assert!(pane.awaits_agent_status_resolution());
                    assert_eq!(pane.agent_status_pair(), (captured, 1000));
                } else {
                    assert!(app.state.session_dirty);
                    assert!(!pane.awaits_agent_status_resolution());
                    assert_eq!(pane.durable_agent_status().resolve_by, None);
                    if captured == AgentStatus::Working {
                        assert_eq!(pane.agent_status(), AgentStatus::Idle);
                        assert!(pane.agent_status_changed_at() >= boot);
                    } else {
                        assert_eq!(pane.agent_status_pair(), (captured, 1000));
                    }
                }
            }
            assert_eq!(
                app.state.terminals[&terminal].last_agent_completion_seq,
                None
            );
            assert!(app.state.pending_agent_notifications.is_empty());
            assert!(app.state.toast.is_none());
            app.shutdown_terminal_runtime(terminal);
        }
    }

    #[tokio::test]
    async fn pending_agent_resume_spacing_survives_events_and_failed_restores() {
        for delay_ms in [100, 250, 0] {
            let config: crate::config::Config = toml::from_str(&format!(
                "[session]\nstartup_per_agent_delay_ms = {delay_ms}"
            ))
            .unwrap();
            let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut app = App::new(
                &config,
                crate::app::AppPolicy::TEST,
                None,
                api_rx,
                crate::api::EventHub::default(),
            );
            app.state.workspaces = (0..4)
                .map(|_| crate::workspace::Workspace::test_new("restore"))
                .collect();
            app.state.active = Some(0);
            app.state.view.terminal_area = Rect::new(0, 0, 100, 30);
            app.state.ensure_test_terminals();
            let missing = std::env::current_dir()
                .unwrap()
                .join("__missing_resume_cwd__");
            assert!(!missing.exists());
            for terminal in app.state.terminals.values_mut() {
                terminal.cwd = missing.clone();
                terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                    agent: "codex".into(),
                    argv: vec!["codex".into()],
                    dedupe_key: terminal.id.to_string(),
                });
            }
            let now = Instant::now();
            app.sync_pending_agent_resume_deadline(now);
            assert!(!app.start_pending_agent_resumes(now, false));
            assert!(app.start_pending_agent_resumes(now, true));
            if delay_ms != 0 {
                let next = now + std::time::Duration::from_millis(delay_ms);
                assert_eq!(
                    app.state
                        .terminals
                        .values()
                        .filter(|t| t.restore_error.is_some())
                        .count(),
                    1
                );
                // Geometry changes clear the wakeup, but must preserve the launch gap.
                app.pending_agent_resume_deadline = None;
                app.sync_pending_agent_resume_deadline(now);
                assert_eq!(app.pending_agent_resume_deadline, Some(next));
                assert!(!app
                    .start_pending_agent_resumes(next - std::time::Duration::from_millis(1), true));
                // A late wakeup must not release every overdue agent in a burst.
                for processed in 2..=4 {
                    let late = now + std::time::Duration::from_secs(processed * 10);
                    assert!(app.start_pending_agent_resumes(late, true));
                    assert_eq!(
                        app.state
                            .terminals
                            .values()
                            .filter(|t| t.restore_error.is_some())
                            .count(),
                        processed as usize
                    );
                }
            }
            assert!(!app.has_pending_agent_resumes());
            assert!(app.pending_agent_resume_deadline.is_none());
            assert!(app.next_agent_resume_at.is_none());
            assert_eq!(
                app.state
                    .terminals
                    .values()
                    .filter(|t| t.restore_error.is_some())
                    .count(),
                4
            );
        }
    }

    #[cfg(unix)]
    fn long_running_test_argv() -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()]
    }

    #[cfg(unix)]
    fn marker_resume_test_argv() -> Vec<String> {
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '%s' 'restored agent: shell quoted | marker'; sleep 5".into(),
        ]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_deferred_restore_keeps_session_reference_without_retrying_elsewhere() {
        for missing_shell in [false, true] {
            let mut app = test_app();
            let workspace = crate::workspace::Workspace::test_new("unavailable");
            let pane_id = workspace.tabs[0].root_pane;
            let terminal_id = workspace.terminal_id(pane_id).unwrap().clone();
            app.state.workspaces = vec![workspace];
            app.state.active = Some(0);
            app.state.ensure_test_terminals();
            if missing_shell {
                app.state.default_shell = "__herdr_missing_resume_shell__".into();
            }
            let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
            if !missing_shell {
                terminal.cwd = std::env::current_dir()
                    .unwrap()
                    .join("__herdr_missing_resume_cwd__");
                assert!(!terminal.cwd.exists());
            }
            let session = crate::agent_resume::PersistedAgentSession {
                source: "herdr:codex".into(),
                agent: "codex".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id("resume-test").unwrap(),
            };
            terminal.persisted_agent_session = Some(session.clone());
            terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                agent: "codex".into(),
                argv: long_running_test_argv(),
                dedupe_key: "resume-test".into(),
            });
            let before = crate::pane::unix_now_secs();
            app.start_pending_agent_resume_for_terminal(&terminal_id, 24, 80, true);
            assert!(app.terminal_runtimes.get(&terminal_id).is_none());
            let terminal = &app.state.terminals[&terminal_id];
            assert!(terminal.pending_agent_resume_plan.is_none());
            assert_eq!(terminal.persisted_agent_session.as_ref(), Some(&session));
            assert!(terminal.restore_error.is_some());
            // The agent can no longer run here, so the failure dates its end.
            assert!(terminal.ended_at.is_some_and(|at| at >= before));
            assert!(!app.has_pending_agent_resumes());
            assert!(!app.start_pending_agent_resume_for_terminal(&terminal_id, 24, 80, true));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_waits_for_host_theme_before_launch() {
        let mut app = test_app();
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        let pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.view.pane_infos = pane_infos;
        let terminal = app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist");
        terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: marker_resume_test_argv(),
            dedupe_key: "herdr:codex\0codex\0Id\0codex-session".into(),
        });

        assert!(!app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&terminal_id).is_none());

        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());
        let terminal = app
            .state
            .terminals
            .get(&terminal_id)
            .expect("terminal should survive launch");
        assert!(terminal.pending_agent_resume_plan.is_none());
        assert!(!terminal.respawn_shell_on_exit);

        let runtime = app
            .terminal_runtimes
            .get(&terminal_id)
            .expect("pending resume should leave a shell runtime");
        let marker = "restored agent: shell quoted | marker";
        for _ in 0..20 {
            if runtime
                .snapshot_history()
                .is_some_and(|text| text.contains(marker))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            runtime
                .snapshot_history()
                .expect("runtime should expose terminal history")
                .contains(marker),
            "deferred restore should inject the resume argv into the restored shell"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_can_launch_after_theme_wait_expires() {
        let mut app = test_app();
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.view.pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "herdr:codex\0codex\0Id\0codex-session".into(),
        });

        app.sync_pending_agent_resume_deadline(std::time::Instant::now());
        assert!(!app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.start_pending_agent_resumes(Instant::now(), true));
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_launches_hidden_panes_with_current_terminal_area() {
        let mut app = test_app();
        let active_workspace = crate::workspace::Workspace::test_new("active");
        let active_pane = active_workspace.tabs[0].root_pane;
        let active_terminal = active_workspace.terminal_id(active_pane).cloned().unwrap();
        let hidden_workspace = crate::workspace::Workspace::test_new("hidden");
        let hidden_pane = hidden_workspace.tabs[0].root_pane;
        let hidden_terminal = hidden_workspace.terminal_id(hidden_pane).cloned().unwrap();
        app.state.view.pane_infos = active_workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![active_workspace, hidden_workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        for terminal_id in [&active_terminal, &hidden_terminal] {
            app.state
                .terminals
                .get_mut(terminal_id)
                .expect("test terminal should exist")
                .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                agent: "codex".into(),
                argv: long_running_test_argv(),
                dedupe_key: format!("herdr:codex\0codex\0Id\0{terminal_id}"),
            });
        }
        app.pending_agent_resume_deadline =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));

        let now = Instant::now();
        assert!(app.start_pending_agent_resumes(now, false));
        assert!(app.terminal_runtimes.get(&active_terminal).is_some());
        assert!(app.terminal_runtimes.get(&hidden_terminal).is_none());
        assert!(!app.start_pending_agent_resumes(now, true));
        assert!(
            app.start_pending_agent_resumes(now + std::time::Duration::from_millis(100), false,)
        );
        assert!(app.terminal_runtimes.get(&hidden_terminal).is_some());
        assert!(
            app.pending_agent_resume_deadline.is_none(),
            "launched pending resumes should clear the wakeup deadline"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_launches_inactive_tab_panes_with_current_terminal_area() {
        let mut app = test_app();
        let mut workspace = crate::workspace::Workspace::test_new("tabs");
        let active_pane = workspace.tabs[0].root_pane;
        let inactive_tab = workspace.test_add_tab(Some("agents"));
        let inactive_pane = workspace.tabs[inactive_tab].root_pane;
        let inactive_terminal = workspace.tabs[inactive_tab]
            .terminal_id(inactive_pane)
            .cloned()
            .unwrap();
        app.state.view.pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        assert!(app
            .state
            .workspaces
            .first()
            .and_then(|ws| ws.tabs[0].terminal_id(active_pane))
            .is_some());
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&inactive_terminal)
            .expect("inactive tab terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "herdr:codex\0codex\0Id\0inactive-tab-session".into(),
        });

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&inactive_terminal).is_some());
        assert!(
            app.state
                .terminals
                .get(&inactive_terminal)
                .expect("inactive tab terminal should still exist")
                .pending_agent_resume_plan
                .is_none(),
            "inactive tab restored panes should not wait for tab focus"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_launches_zoom_hidden_active_tab_panes() {
        let mut app = test_app();
        let mut workspace = crate::workspace::Workspace::test_new("zoomed");
        let hidden_pane = workspace.tabs[0].root_pane;
        let visible_pane = workspace.test_split(ratatui::layout::Direction::Horizontal);
        workspace.tabs[0].zoomed = true;
        let hidden_terminal = workspace.terminal_id(hidden_pane).cloned().unwrap();
        app.state.view.pane_infos = vec![crate::layout::PaneInfo {
            id: visible_pane,
            rect: ratatui::layout::Rect::new(0, 0, 100, 30),
            inner_rect: ratatui::layout::Rect::new(1, 1, 98, 28),
            scrollbar_rect: None,
            borders: ratatui::widgets::Borders::ALL,
            is_focused: true,
        }];
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&hidden_terminal)
            .expect("hidden zoom pane terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "herdr:codex\0codex\0Id\0zoom-hidden-session".into(),
        });

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&hidden_terminal).is_some());
        assert!(
            app.state
                .terminals
                .get(&hidden_terminal)
                .expect("hidden zoom pane terminal should still exist")
                .pending_agent_resume_plan
                .is_none(),
            "zoom-hidden restored panes should not wait for pane focus"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_uses_current_terminal_area_for_background_panes() {
        let mut app = test_app();
        let previous_workspace = crate::workspace::Workspace::test_new("previous");
        let previous_pane = previous_workspace.tabs[0].root_pane;
        let previous_terminal = previous_workspace
            .terminal_id(previous_pane)
            .cloned()
            .unwrap();
        let current_workspace = crate::workspace::Workspace::test_new("current");
        app.state.view.pane_infos = previous_workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        app.state.workspaces = vec![previous_workspace, current_workspace];
        app.state.active = Some(1);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&previous_terminal)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "herdr:codex\0codex\0Id\0codex-session".into(),
        });

        app.sync_pending_agent_resume_deadline(std::time::Instant::now());
        assert!(app.pending_agent_resume_deadline.is_some());
        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&previous_terminal).is_some());
        assert!(
            app.state
                .terminals
                .get(&previous_terminal)
                .expect("previous terminal should still exist")
                .pending_agent_resume_plan
                .is_none(),
            "background restored panes should not wait for focus once terminal area is known"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_launches_with_inner_rect_size() {
        let mut app = test_app();
        let mut workspace = crate::workspace::Workspace::test_new("split");
        let pane_id = workspace.test_split(ratatui::layout::Direction::Horizontal);
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.view.pane_infos = vec![crate::layout::PaneInfo {
            id: pane_id,
            rect: ratatui::layout::Rect::new(0, 0, 100, 30),
            inner_rect: ratatui::layout::Rect::new(1, 1, 98, 28),
            scrollbar_rect: None,
            borders: ratatui::widgets::Borders::ALL,
            is_focused: true,
        }];
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "herdr:codex\0codex\0Id\0codex-session".into(),
        });

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert_eq!(
            app.terminal_runtimes
                .get(&terminal_id)
                .expect("pending resume should launch")
                .current_size(),
            (28, 98)
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[test]
    fn shell_command_from_argv_quotes_resume_arguments() {
        let argv = vec![
            "claude".to_string(),
            "--resume".to_string(),
            "session with ' quote".to_string(),
        ];

        assert_eq!(
            shell_command_from_argv(&argv).as_deref(),
            Some("claude --resume 'session with '\\'' quote'")
        );
        assert_eq!(shell_command_from_argv(&[]), None);
    }
}
