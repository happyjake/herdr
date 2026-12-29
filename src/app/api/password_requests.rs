use super::responses;
use crate::api::schema::{
    EventData, EventEnvelope, EventKind, PasswordAnswerSource, ResponseResult,
};
use crate::app::App;
use crate::layout::PaneId;
use crate::password_request::{
    judge_terminal_prompt, terminal_ssh_command, Answer, Ask, AskDisposition, EndedBy, Outcome,
    Password, RecordPane, Resolution, Transfer,
};
use crate::platform::password_request::{PasswordDestination, ProcessIdentity};
use crate::terminal::TerminalId;
use std::time::Instant;

impl App {
    pub(super) fn open_password_request(&mut self, id: String, ask: Transfer<Ask>) -> String {
        let Some(ask) = ask.take() else {
            return closed(id);
        };
        // A checked sign-in is placed by the socket peer's ancestry. The
        // caller can belong to a private pane hidden by the local API view.
        let public = self.public_request && !ask.judgment.is_sign_in();
        self.with_public_view(public, |app| app.place_password_request(id, ask))
    }

    fn place_password_request(&mut self, id: String, ask: Ask) -> String {
        let pane = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .filter(|(ws, _)| self.workspace_visible(*ws))
            .find_map(|(ws_idx, workspace)| {
                workspace
                    .tabs
                    .iter()
                    .flat_map(|tab| &tab.panes)
                    .find_map(|(&pane_id, pane)| {
                        let terminal = &pane.attached_terminal_id;
                        let pid = self.terminal_runtimes.get(terminal)?.child_pid()?;
                        ask.ancestry.contains(&pid).then_some((
                            ws_idx,
                            pane_id,
                            terminal.clone(),
                            pid,
                        ))
                    })
            });
        let Some((ws_idx, pane_id, terminal, shell_pid)) = pane else {
            return responses::encode_error(
                id,
                "password_request_unplaced",
                "caller belongs to no pane",
            );
        };
        let record_pane = self.password_request_record_pane(ws_idx, pane_id);
        if record_pane.is_none() && !self.state.is_private(ws_idx) {
            return responses::encode_error(
                id,
                "password_request_unplaced",
                "caller belongs to no pane",
            );
        };
        let graces_before = self.password_requests.grace_count(&terminal);
        let caller = ask.judgment.caller;
        let result =
            self.password_requests
                .open(ask, &id, terminal.clone(), shell_pid, record_pane);
        if matches!(result, Ok(AskDisposition::Pending)) {
            let duplicate = self
                .password_requests
                .prompt_index(&terminal)
                .filter(|&index| {
                    self.password_requests.open[index]
                        .prompt_destination()
                        .is_some_and(|destination| destination.foreground == caller)
                });
            if let Some(index) = duplicate {
                self.password_requests
                    .prompts
                    .reconsider(&terminal, Instant::now());
                self.finish_password_request(index, Outcome::CommandEnded, None, None);
            } else {
                self.publish_password_requests(ws_idx, pane_id);
            }
        } else if self.password_requests.grace_count(&terminal) != graces_before {
            self.publish_password_pane_update(ws_idx, pane_id);
        }
        match result {
            Ok(_) => responses::encode_success(id, ResponseResult::Ok {}),
            Err(code) => responses::encode_error(id, code, "could not open password request"),
        }
    }

    pub(super) fn resolve_password_request(
        &mut self,
        id: String,
        resolution: Transfer<Resolution>,
    ) -> String {
        let Some(Resolution {
            request_id,
            answer,
            by,
        }) = resolution.take()
        else {
            return closed(id);
        };
        let Some(index) = self.password_request_index(&request_id) else {
            return closed(id);
        };
        if let Some(outcome) = self.password_request_ended(index) {
            self.finish_password_request(index, outcome, None, None);
            return closed(id);
        }
        if let (Some(answer), Some(code_back)) = (
            answer.as_ref(),
            self.password_requests.open[index]
                .info
                .facts
                .sign_in_code_back(),
        ) {
            if !code_back {
                return responses::encode_error(
                    id,
                    "invalid_params",
                    "this sign-in request does not accept a code",
                );
            }
            if answer.with != Some(PasswordAnswerSource::Typed) {
                return responses::encode_error(
                    id,
                    "invalid_params",
                    "sign-in codes must be sent with typed",
                );
            }
        }
        if answer.as_ref().is_some_and(|answer| answer.grace)
            && self.password_requests.open[index]
                .info
                .keep
                .as_ref()
                .is_none_or(|keep| !keep.grace)
        {
            return responses::encode_error(
                id,
                "invalid_params",
                "this request does not support a password grace",
            );
        }
        let outcome = if answer.is_some() {
            Outcome::Answered
        } else {
            Outcome::Declined
        };
        if self.finish_password_request(index, outcome, answer, Some(by)) != outcome {
            return closed(id);
        }
        responses::encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn mark_password_request_read(&mut self, id: String, request_id: &str) -> String {
        let Some(index) = self.password_request_index(request_id) else {
            return closed(id);
        };
        if let Some(outcome) = self.password_request_ended(index) {
            self.finish_password_request(index, outcome, None, None);
            return closed(id);
        }
        let request = &mut self.password_requests.open[index];
        if !request.info.read {
            request.info.read = true;
            let terminal = request.terminal.clone();
            if let Some((ws_idx, pane)) = self.password_request_pane(&terminal) {
                self.publish_password_requests(ws_idx, pane);
            }
        }
        responses::encode_success(id, ResponseResult::Ok {})
    }

    pub(crate) fn password_request_poll_due(&mut self, now: Instant) -> bool {
        self.password_requests.poll_due(now)
    }

    pub(crate) fn poll_password_requests(&mut self, now: Instant, focused: &[(usize, PaneId)]) {
        self.reap_password_graces();
        for index in (0..self.password_requests.open.len()).rev() {
            let request = &self.password_requests.open[index];
            if request.info.at.is_some() && self.terminal_runtimes.get(&request.terminal).is_some()
            {
                // Pane prompts are sampled together below.
                continue;
            }
            if let Some(outcome) = self.password_request_ended(index) {
                self.finish_password_request(index, outcome, None, None);
            }
        }
        self.poll_password_prompts(now, focused);
    }

    fn poll_password_prompts(&mut self, now: Instant, focused: &[(usize, PaneId)]) {
        self.password_requests
            .prompts
            .retain_live(|terminal| self.terminal_runtimes.get(terminal).is_some());
        let mut changes = Vec::new();
        for (ws, workspace) in self.state.workspaces.iter().enumerate() {
            for (&pane, state) in workspace.tabs.iter().flat_map(|tab| &tab.panes) {
                let terminal = &state.attached_terminal_id;
                let observation = self
                    .terminal_runtimes
                    .get(terminal)
                    .and_then(|runtime| runtime.observe_password_terminal());
                let transition = self.password_requests.prompts.observe(
                    terminal,
                    observation,
                    focused.contains(&(ws, pane)),
                    now,
                    terminal_ssh_command,
                );
                if transition.ended || transition.ready.is_some() || transition.far_shell_changed {
                    changes.push((ws, pane, terminal.clone(), transition));
                }
            }
        }
        for (ws, pane, terminal, transition) in changes {
            let withdrawn = transition.ended
                && self
                    .password_requests
                    .prompt_index(&terminal)
                    .is_some_and(|index| {
                        self.finish_password_request(index, Outcome::CommandEnded, None, None);
                        true
                    });
            if let Some(caller) = transition.ready {
                self.open_terminal_password_prompt(ws, pane, terminal, caller);
            } else if transition.far_shell_changed && !withdrawn {
                self.publish_password_pane_update(ws, pane);
            }
        }
    }

    fn open_terminal_password_prompt(
        &mut self,
        ws: usize,
        pane: PaneId,
        terminal: TerminalId,
        caller: ProcessIdentity,
    ) {
        if self.password_requests.helper_waits(&terminal, caller)
            || self.password_requests.prompt_index(&terminal).is_some()
        {
            return;
        }
        let Some(runtime) = self.terminal_runtimes.get(&terminal) else {
            return;
        };
        let Some(shell) = runtime.child_pid().and_then(ProcessIdentity::read) else {
            return;
        };
        let Some(judgment) = judge_terminal_prompt(caller) else {
            return;
        };
        let target = PasswordDestination {
            shell,
            foreground: caller,
            hidden: true,
        };
        if !runtime
            .observe_password_terminal()
            .is_some_and(|sample| target.matches(sample))
        {
            return;
        }
        let record = self.password_request_record_pane(ws, pane);
        if record.is_none() && !self.state.is_private(ws) {
            return;
        }
        let before = self.password_requests.grace_count(&terminal);
        match self.password_requests.open_prompt(
            terminal.clone(),
            shell,
            judgment,
            record,
            |destination, password| runtime.write_password_line(destination, password),
        ) {
            Ok(AskDisposition::Pending) => self.publish_password_requests(ws, pane),
            _ if before != self.password_requests.grace_count(&terminal) => {
                self.publish_password_pane_update(ws, pane);
            }
            _ => {}
        }
    }

    pub(super) fn type_ssh_password(
        &self,
        id: String,
        pane_id: &str,
        command: &str,
        password: Transfer<Password>,
    ) -> String {
        let delivered = password.take().is_some_and(|password| {
            self.type_ssh_password_in_pane(pane_id, command, &password)
                .unwrap_or(false)
        });
        if delivered {
            responses::encode_success(id, ResponseResult::Ok {})
        } else {
            responses::encode_error(
                id,
                "password_entry_refused",
                "pane is not ready for SSH password entry",
            )
        }
    }

    fn type_ssh_password_in_pane(
        &self,
        pane_id: &str,
        command: &str,
        password: &Password,
    ) -> Option<bool> {
        let (ws, pane) = self.parse_pane_id(pane_id)?;
        let terminal = self.state.workspaces.get(ws)?.terminal_id(pane)?;
        // The person chose the SSH they were shown, not whichever runs now.
        let prompts = &self.password_requests.prompts;
        if prompts.far_shell(terminal.as_str())?.command != command {
            return Some(false);
        }
        let foreground = prompts.far_shell_process(terminal)?;
        let runtime = self.terminal_runtimes.get(terminal)?;
        let shell = ProcessIdentity::read(runtime.child_pid()?)?;
        Some(runtime.write_password_line(
            PasswordDestination {
                shell,
                foreground,
                hidden: false,
            },
            password,
        ))
    }

    pub(crate) fn end_password_requests_for_shutdown(&mut self) {
        for terminal in self.password_requests.clear_graces() {
            if let Some((ws_idx, pane)) = self.password_request_pane(&terminal) {
                self.publish_password_pane_update(ws_idx, pane);
            }
        }
        while !self.password_requests.open.is_empty() {
            self.finish_password_request(0, Outcome::ServerEnded, None, None);
        }
    }

    pub(super) fn end_password_grace(&mut self, id: String, grace_id: &str) -> String {
        self.reap_password_graces();
        let Some(terminal) = self.password_requests.end_grace(grace_id) else {
            return responses::encode_error(
                id,
                "password_grace_closed",
                "password grace is closed",
            );
        };
        if let Some((ws_idx, pane)) = self.password_request_pane(&terminal) {
            self.publish_password_pane_update(ws_idx, pane);
        }
        responses::encode_success(id, ResponseResult::Ok {})
    }

    fn reap_password_graces(&mut self) {
        let changes = self
            .password_requests
            .reap_graces(|terminal| self.terminal_runtimes.get(terminal)?.child_pid());
        for terminal in changes {
            if let Some((ws_idx, pane)) = self.password_request_pane(&terminal) {
                self.publish_password_pane_update(ws_idx, pane);
            }
        }
    }

    fn password_request_index(&self, request_id: &str) -> Option<usize> {
        self.password_requests.open.iter().position(|request| {
            request.info.id == request_id && (!self.public_request || request.record_pane.is_some())
        })
    }

    fn password_request_ended(&mut self, index: usize) -> Option<Outcome> {
        let request = &self.password_requests.open[index];
        let terminal_live = self.password_request_pane(&request.terminal).is_some()
            && self
                .terminal_runtimes
                .get(&request.terminal)
                .and_then(|runtime| runtime.child_pid())
                == Some(request.shell_pid);
        if let Some(destination) = request.prompt_destination() {
            let live = terminal_live
                && destination.shell.is_live()
                && self
                    .terminal_runtimes
                    .get(&request.terminal)
                    .and_then(|runtime| runtime.observe_password_terminal())
                    .is_some_and(|sample| destination.matches(sample));
            (!live).then_some(Outcome::CommandEnded)
        } else {
            self.password_requests.open[index].ended(terminal_live)
        }
    }

    fn finish_password_request(
        &mut self,
        index: usize,
        outcome: Outcome,
        answer: Option<Answer>,
        by: Option<EndedBy>,
    ) -> Outcome {
        let pane = self.password_request_pane(&self.password_requests.open[index].terminal);
        if let Some(record_pane) =
            pane.and_then(|(ws, pane)| self.password_request_record_pane(ws, pane))
        {
            if let Some(existing) = &mut self.password_requests.open[index].record_pane {
                *existing = record_pane;
            }
        }
        let terminal = &self.password_requests.open[index].terminal;
        let runtime = self.terminal_runtimes.get(terminal);
        let outcome =
            self.password_requests
                .finish(index, outcome, answer, by, |destination, password| {
                    runtime
                        .is_some_and(|runtime| runtime.write_password_line(destination, password))
                });
        if let Some((ws_idx, pane)) = pane {
            self.publish_password_requests(ws_idx, pane);
        }
        outcome
    }

    pub(crate) fn remember_password_request_panes(&mut self) {
        // An ending can be observed after the pane and terminal have been
        // removed. Keep the last attached metadata across a layout change.
        for index in 0..self.password_requests.open.len() {
            let terminal = &self.password_requests.open[index].terminal;
            if let Some(record_pane) = self
                .password_request_pane(terminal)
                .and_then(|(ws, pane)| self.password_request_record_pane(ws, pane))
            {
                if let Some(existing) = &mut self.password_requests.open[index].record_pane {
                    *existing = record_pane;
                }
            }
        }
    }

    fn password_request_record_pane(&self, ws: usize, pane: PaneId) -> Option<RecordPane> {
        if self.state.is_private(ws) {
            return None;
        }
        let terminal = self.state.workspaces.get(ws)?.terminal_id(pane)?;
        let terminal = self.state.terminals.get(terminal)?;
        Some(RecordPane {
            pane_id: self.public_pane_id(ws, pane)?,
            pane_label: terminal.manual_label.clone(),
            agent: terminal.effective_agent_label().map(str::to_owned),
        })
    }

    fn password_request_pane(&self, terminal: &TerminalId) -> Option<(usize, PaneId)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(ws_idx, workspace)| {
                workspace
                    .tabs
                    .iter()
                    .flat_map(|tab| &tab.panes)
                    .find_map(|(&pane_id, pane)| {
                        (&pane.attached_terminal_id == terminal).then_some((ws_idx, pane_id))
                    })
            })
    }

    fn publish_password_requests(&mut self, ws_idx: usize, pane_id: PaneId) {
        self.publish_password_pane_update(ws_idx, pane_id);
        if let Some(event) = self.pane_kept_presentation_event(ws_idx, pane_id) {
            self.publish_event(event, false);
        }
    }

    fn publish_password_pane_update(&mut self, ws_idx: usize, pane_id: PaneId) {
        if let Some(pane) = self.pane_info(ws_idx, pane_id) {
            self.publish_event(
                EventEnvelope {
                    event: EventKind::PaneUpdated,
                    data: EventData::PaneUpdated { pane },
                },
                false,
            );
        }
    }
}

fn closed(id: String) -> String {
    responses::encode_error(id, "password_request_closed", "password request is closed")
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::app::AppPolicy;
    use crate::ipc::LocalStream;
    use crate::password_request::{judge_requester, Password};
    use crate::platform::password_request::ProcessIdentity;
    use crate::terminal::TerminalRuntime;
    use crate::workspace::Workspace;
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[tokio::test]
    async fn private_password_requests_survive_placement_without_leaving_a_record() {
        let dir = std::env::temp_dir().join(format!("request-record-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Default::default(),
            AppPolicy::TEST,
            None,
            rx,
            Default::default(),
        );
        app.password_requests.record = crate::password_request::Record::at(dir.clone());
        let identity = ProcessIdentity::read(std::process::id()).unwrap();
        for private in [false, true] {
            let mut workspace = Workspace::test_new("workspace");
            let pane = workspace.tabs[0].root_pane;
            if private {
                workspace.mark_private_for_test();
            }
            app.state.workspaces = vec![workspace];
            app.state.ensure_test_terminals();
            let terminal = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
            let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, b"");
            runtime
                .child_pid_handle()
                .store(identity.pid, Ordering::Relaxed);
            app.terminal_runtimes.insert(terminal, runtime);
            let (server, _helper) = UnixStream::pair().unwrap();
            server.set_nonblocking(true).unwrap();
            let reply = app.open_password_request(
                "ask".into(),
                Transfer::new(Ask {
                    stream: LocalStream::UdSocket(server.into()),
                    peer: identity,
                    ancestry: vec![identity.pid],
                    judgment: judge_requester(identity, None, "Fixture").unwrap(),
                }),
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&reply).unwrap()["result"]["type"],
                "ok"
            );
            assert_eq!(app.pane_info(0, pane).unwrap().password_requests.len(), 1);
            app.state.workspaces.clear();
            app.end_password_requests_for_shutdown();
            assert!(app.password_requests.record.drain());
            assert_eq!(
                std::fs::read_to_string(dir.join("password-requests.log"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn answer_checks_a_dead_caller_while_the_stream_and_request_are_still_open() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            AppPolicy::TEST,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("request")];
        app.state.ensure_test_terminals();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
        let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        let shell_pid = std::process::id();
        runtime
            .child_pid_handle()
            .store(shell_pid, Ordering::Relaxed);
        app.terminal_runtimes.insert(terminal, runtime);

        let (held, helper) = UnixStream::pair().unwrap();
        held.set_nonblocking(true).unwrap();
        helper
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut caller = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let identity = ProcessIdentity::read(caller.id()).unwrap();
        let request = app.open_password_request(
            "ask".into(),
            Transfer::new(Ask {
                stream: LocalStream::UdSocket(held.into()),
                peer: identity,
                ancestry: vec![identity.pid, shell_pid],
                judgment: judge_requester(identity, None, "Fixture").unwrap(),
            }),
        );
        drop(caller.stdin.take());
        caller.wait().unwrap();
        assert!(ProcessIdentity::read(identity.pid).is_none());

        let reply: serde_json::Value = serde_json::from_str(&request).unwrap();
        assert_eq!(reply["result"]["type"], "ok");
        let mut helper = BufReader::new(helper);
        let mut line = String::new();
        helper.read_line(&mut line).unwrap();
        let opened: serde_json::Value = serde_json::from_str(&line).unwrap();
        let id = opened["result"]["request_id"].as_str().unwrap();
        let pane_info = app.pane_info(0, pane).unwrap();
        assert_eq!(pane_info.password_requests[0].id, id);

        let marker = format!("fixture-{}", std::process::id());
        let raw: Box<serde_json::value::RawValue> =
            serde_json::from_str(&serde_json::to_string(&marker).unwrap()).unwrap();
        let reply = app.resolve_password_request(
            "answer".into(),
            Transfer::new(Resolution {
                request_id: id.into(),
                answer: Some(Answer {
                    password: Password::from_json(&raw).unwrap(),
                    with: Default::default(),
                    grace: false,
                }),
                by: EndedBy::Managing,
            }),
        );
        let refused: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(refused["error"]["code"], "password_request_closed");
        assert!(app.pane_info(0, pane).unwrap().password_requests.is_empty());
        let mut remaining = String::new();
        helper.read_to_string(&mut remaining).unwrap();
        let ended: serde_json::Value = serde_json::from_str(&remaining).unwrap();
        assert_eq!(ended["result"]["outcome"], "command_ended");
        assert!(ended["result"].get("password").is_none());
    }
}
