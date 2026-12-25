use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{new_id, request_time, OpenRequest, Password, Requester, MAX_PER_PANE};
use crate::platform::password_request::ProcessIdentity;
use crate::terminal::TerminalId;

const LIFETIME: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PasswordGraceInfo {
    pub id: String,
    pub asks: String,
    pub requester: Requester,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<GraceSecretInfo>,
    pub opened_at: u64,
    pub ends_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GraceSecretInfo {
    pub name: String,
    pub project: String,
}

pub(super) struct Grace {
    keep_id: String,
    pub(super) source_request: String,
    pub(super) deadline: Duration,
    info: PasswordGraceInfo,
    pub(super) password: Password,
}

impl Grace {
    pub(super) fn is_current(&self, now: Duration) -> bool {
        now < self.deadline
    }
}

struct TerminalGraces {
    shell: ProcessIdentity,
    entries: Vec<Grace>,
}

impl TerminalGraces {
    fn retain_live(&mut self, shell_pid: Option<u32>, now: Option<Duration>) {
        match now {
            Some(now) if shell_pid == Some(self.shell.pid) && self.shell.is_live() => {
                self.entries.retain(|grace| grace.is_current(now));
            }
            _ => self.entries.clear(),
        }
    }
}

/// Only the server's runtime owns passwords. The API gets separate metadata.
#[derive(Default)]
pub(super) struct Graces(HashMap<TerminalId, TerminalGraces>);

impl Graces {
    pub(super) fn projection(&self, terminal: &str) -> Vec<PasswordGraceInfo> {
        let Some(graces) = self.0.get(terminal) else {
            return Vec::new();
        };
        let Ok(now) = request_time() else {
            return Vec::new();
        };
        graces
            .entries
            .iter()
            .filter(|grace| grace.is_current(now))
            .map(|grace| grace.info.clone())
            .collect()
    }

    pub(super) fn count(&self, terminal: &TerminalId) -> usize {
        self.0
            .get(terminal)
            .map_or(0, |graces| graces.entries.len())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn matching(&self, request: &OpenRequest) -> Option<(&Grace, ProcessIdentity)> {
        let keep = request.info.keep.as_ref().filter(|keep| keep.grace)?;
        let graces = self.0.get(&request.terminal)?;
        let grace = graces
            .entries
            .iter()
            .find(|grace| grace.keep_id == keep.id)?;
        Some((grace, graces.shell))
    }

    pub(super) fn open(&mut self, request: &OpenRequest, password: Password) -> bool {
        let Some(keep) = request.info.keep.as_ref().filter(|keep| keep.grace) else {
            return false;
        };
        let Some(shell) = request.shell_identity.filter(|shell| shell.is_live()) else {
            return false;
        };
        let Some(deadline) = request_time()
            .ok()
            .and_then(|now| now.checked_add(LIFETIME))
        else {
            return false;
        };
        let Ok(id) = new_id("pg") else {
            return false;
        };
        let facts = &request.info.facts;
        let secret = facts.secret.as_ref().and_then(|secret| {
            Some(GraceSecretInfo {
                name: secret.name.clone(),
                project: secret.run.as_ref()?.project.clone()?,
            })
        });
        self.prune(&request.terminal, shell.pid);
        let graces = self
            .0
            .entry(request.terminal.clone())
            .or_insert_with(|| TerminalGraces {
                shell,
                entries: Vec::new(),
            });
        graces.entries.retain(|grace| grace.keep_id != keep.id);
        if graces.entries.len() >= MAX_PER_PANE {
            return false;
        }
        let opened_at = crate::pane::unix_now_secs();
        graces.entries.push(Grace {
            keep_id: keep.id.clone(),
            source_request: request.info.id.clone(),
            deadline,
            info: PasswordGraceInfo {
                id,
                asks: facts.asks.clone(),
                requester: facts.requester.clone(),
                secret,
                opened_at,
                ends_at: opened_at + LIFETIME.as_secs(),
            },
            password,
        });
        true
    }

    pub(super) fn prune(&mut self, terminal: &TerminalId, shell_pid: u32) {
        if let Some(graces) = self.0.get_mut(terminal) {
            graces.retain_live(Some(shell_pid), request_time().ok());
            if graces.entries.is_empty() {
                self.0.remove(terminal);
            }
        }
    }

    pub(super) fn reap(
        &mut self,
        mut child_pid: impl FnMut(&TerminalId) -> Option<u32>,
    ) -> Vec<TerminalId> {
        if self.0.is_empty() {
            return Vec::new();
        }
        let now = request_time().ok();
        let mut changed = Vec::new();
        self.0.retain(|terminal, graces| {
            let len = graces.entries.len();
            graces.retain_live(child_pid(terminal), now);
            if graces.entries.len() != len {
                changed.push(terminal.clone());
            }
            !graces.entries.is_empty()
        });
        changed
    }

    pub(super) fn end_retry(
        &mut self,
        terminal: &TerminalId,
        previous: Option<&str>,
        current: Option<&str>,
    ) {
        if let Some(graces) = self.0.get_mut(terminal) {
            graces.entries.retain(|grace| {
                previous != Some(&grace.keep_id) && current != Some(&grace.keep_id)
            });
            if graces.entries.is_empty() {
                self.0.remove(terminal);
            }
        }
    }

    pub(super) fn end(&mut self, id: &str) -> Option<TerminalId> {
        let (terminal, graces) = self
            .0
            .iter_mut()
            .find(|(_, graces)| graces.entries.iter().any(|grace| grace.info.id == id))?;
        graces.entries.retain(|grace| grace.info.id != id);
        let terminal = terminal.clone();
        if graces.entries.is_empty() {
            self.0.remove(&terminal);
        }
        Some(terminal)
    }

    pub(super) fn clear_terminal(&mut self, terminal: &TerminalId) {
        self.0.remove(terminal);
    }

    pub(super) fn clear(&mut self) -> Vec<TerminalId> {
        self.0.drain().map(|(terminal, _)| terminal).collect()
    }
}
