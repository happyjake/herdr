use super::responses;
use crate::api::schema::{EventData, EventEnvelope, EventKind, ResponseResult};
use crate::app::App;
use crate::layout::PaneId;
use crate::password_request::{Ask, EndedBy, Outcome, Password, Resolution, Transfer};
use crate::terminal::TerminalId;
use std::time::Instant;

impl App {
    pub(super) fn open_password_request(&mut self, id: String, ask: Transfer<Ask>) -> String {
        let Some(ask) = ask.take() else {
            return closed(id);
        };
        let pane = self
            .state
            .workspaces
            .iter()
            .enumerate()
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
        match self.password_requests.open(ask, &id, terminal, shell_pid) {
            Ok(_) => {
                self.publish_password_requests(ws_idx, pane_id);
                responses::encode_success(id, ResponseResult::Ok {})
            }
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
            password,
            by,
        }) = resolution.take()
        else {
            return closed(id);
        };
        let Some(index) = self.password_request_index(&request_id) else {
            return closed(id);
        };
        if let Some(outcome) = self.password_request_ended(index, Instant::now()) {
            self.finish_password_request(index, outcome, None, None);
            return closed(id);
        }
        let outcome = if password.is_some() {
            Outcome::Answered
        } else {
            Outcome::Declined
        };
        if self.finish_password_request(index, outcome, password, Some(by)) != outcome {
            return closed(id);
        }
        responses::encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn mark_password_request_read(&mut self, id: String, request_id: &str) -> String {
        let Some(index) = self.password_request_index(request_id) else {
            return closed(id);
        };
        if let Some(outcome) = self.password_request_ended(index, Instant::now()) {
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

    pub(crate) fn poll_password_requests(&mut self, now: Instant) {
        if !self.password_requests.poll_due(now) {
            return;
        }
        for index in (0..self.password_requests.open.len()).rev() {
            if let Some(outcome) = self.password_request_ended(index, now) {
                self.finish_password_request(index, outcome, None, None);
            }
        }
    }

    pub(crate) fn end_password_requests_for_shutdown(&mut self) {
        while !self.password_requests.open.is_empty() {
            self.finish_password_request(0, Outcome::ServerEnded, None, None);
        }
    }

    fn password_request_index(&self, request_id: &str) -> Option<usize> {
        self.password_requests
            .open
            .iter()
            .position(|request| request.info.id == request_id)
    }

    fn password_request_ended(&mut self, index: usize, now: Instant) -> Option<Outcome> {
        let request = &self.password_requests.open[index];
        let terminal_live = self.password_request_pane(&request.terminal).is_some()
            && self
                .terminal_runtimes
                .get(&request.terminal)
                .and_then(|runtime| runtime.child_pid())
                == Some(request.shell_pid);
        self.password_requests.open[index].ended(terminal_live, now)
    }

    fn finish_password_request(
        &mut self,
        index: usize,
        outcome: Outcome,
        password: Option<Password>,
        by: Option<EndedBy>,
    ) -> Outcome {
        let (terminal, outcome) = self.password_requests.finish(index, outcome, password, by);
        if let Some((ws_idx, pane)) = self.password_request_pane(&terminal) {
            self.publish_password_requests(ws_idx, pane);
        }
        outcome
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
        if let Some(pane) = self.pane_info(ws_idx, pane_id) {
            self.event_hub.push(EventEnvelope {
                event: EventKind::PaneUpdated,
                data: EventData::PaneUpdated { pane },
            });
        }
        if let Some(event) = self.pane_kept_presentation_event(ws_idx, pane_id) {
            self.event_hub.push(event);
        }
    }
}

fn closed(id: String) -> String {
    responses::encode_error(id, "password_request_closed", "password request is closed")
}
