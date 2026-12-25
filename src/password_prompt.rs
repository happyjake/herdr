//! Runtime observation of password input on a pane's own PTY.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::platform::password_request::{ProcessIdentity, TerminalInputMode, TerminalObservation};
use crate::terminal::TerminalId;

const CONFIRMATION: Duration = Duration::from_millis(200);
const FOCUSED_DELAY: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FarShell {
    pub command: String,
}

#[derive(Default)]
pub(crate) struct Watcher(HashMap<TerminalId, Watch>);

enum Watch {
    Hidden {
        process: ProcessIdentity,
        since: Instant,
        stage: Stage,
    },
    Ssh {
        process: ProcessIdentity,
        info: Option<FarShell>,
    },
}

#[derive(PartialEq, Eq)]
enum Stage {
    Observing,
    Opened,
    Answered(Instant),
}

#[derive(Default)]
pub(crate) struct Transition {
    pub ended: bool,
    pub ready: Option<ProcessIdentity>,
    pub far_shell_changed: bool,
}

impl Watcher {
    pub(crate) fn observe(
        &mut self,
        terminal: &TerminalId,
        observation: Option<TerminalObservation>,
        focused: bool,
        now: Instant,
        ssh_command: impl FnOnce(ProcessIdentity) -> Option<String>,
    ) -> Transition {
        let previous = self.0.get(terminal);
        if let Some(observation) =
            observation.filter(|sample| sample.mode == TerminalInputMode::HiddenLine)
        {
            let process = observation.foreground;
            if let Some(Watch::Hidden {
                process: prior,
                since,
                stage,
            }) = previous
            {
                if *prior == process {
                    let enough_time = now.duration_since(*since)
                        >= if focused { FOCUSED_DELAY } else { CONFIRMATION };
                    let can_ask = match stage {
                        Stage::Observing => true,
                        Stage::Opened => false,
                        Stage::Answered(at) => now.duration_since(*at) >= RETRY_DELAY,
                    };
                    return Transition {
                        ready: (enough_time && can_ask).then_some(process),
                        ..Transition::default()
                    };
                }
            }
            let ended = matches!(previous, Some(Watch::Hidden { .. }));
            let far_shell_changed = previous.and_then(Watch::far_shell).is_some();
            self.0.insert(
                terminal.clone(),
                Watch::Hidden {
                    process,
                    since: now,
                    stage: Stage::Observing,
                },
            );
            return Transition {
                ended,
                far_shell_changed,
                ..Transition::default()
            };
        }

        let ssh = observation
            .filter(|sample| sample.far_shell())
            .map(|sample| sample.foreground);
        if let Some(process) = ssh {
            if matches!(previous, Some(Watch::Ssh { process: prior, .. }) if *prior == process) {
                return Transition::default();
            }
        } else if previous.is_none() {
            return Transition::default();
        }
        let next = ssh.map(|process| Watch::Ssh {
            process,
            info: ssh_command(process).map(|command| FarShell { command }),
        });
        let change = Transition {
            ended: matches!(previous, Some(Watch::Hidden { .. })),
            far_shell_changed: previous.and_then(Watch::far_shell)
                != next.as_ref().and_then(Watch::far_shell),
            ..Transition::default()
        };
        match next {
            Some(watch) => {
                self.0.insert(terminal.clone(), watch);
            }
            None => {
                self.0.remove(terminal);
            }
        }
        change
    }

    pub(crate) fn opened(&mut self, terminal: &TerminalId) {
        if let Some(Watch::Hidden { stage, .. }) = self.0.get_mut(terminal) {
            *stage = Stage::Opened;
        }
    }

    pub(crate) fn answered(&mut self, terminal: &TerminalId, now: Instant) {
        if let Some(Watch::Hidden { stage, .. }) = self.0.get_mut(terminal) {
            *stage = Stage::Answered(now);
        }
    }

    pub(crate) fn reconsider(&mut self, terminal: &TerminalId, now: Instant) {
        if let Some(Watch::Hidden { since, stage, .. }) = self.0.get_mut(terminal) {
            *since = now;
            *stage = Stage::Observing;
        }
    }

    pub(crate) fn retain_live(&mut self, mut live: impl FnMut(&TerminalId) -> bool) {
        self.0.retain(|terminal, _| live(terminal));
    }

    pub(crate) fn far_shell(&self, terminal: &str) -> Option<&FarShell> {
        self.0.get(terminal)?.far_shell()
    }

    pub(crate) fn far_shell_process(&self, terminal: &TerminalId) -> Option<ProcessIdentity> {
        match self.0.get(terminal)? {
            Watch::Ssh {
                process,
                info: Some(_),
            } => Some(*process),
            _ => None,
        }
    }
}

impl Watch {
    fn far_shell(&self) -> Option<&FarShell> {
        match self {
            Self::Ssh { info, .. } => info.as_ref(),
            Self::Hidden { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_focused_hidden_read_waits_ten_seconds_and_an_unfocused_one_confirms_twice() {
        let terminal = TerminalId::alloc();
        let start = Instant::now();
        let process = ProcessIdentity {
            pid: 42,
            start_time: 1,
        };
        let mut watcher = Watcher::default();
        let mut look = |millis, focused, hidden, foreground| {
            watcher.observe(
                &terminal,
                Some(TerminalObservation {
                    foreground,
                    mode: if hidden {
                        TerminalInputMode::HiddenLine
                    } else {
                        TerminalInputMode::Echoing
                    },
                    ssh: false,
                }),
                focused,
                start + Duration::from_millis(millis),
                |_| None,
            )
        };
        assert_eq!(look(0, true, true, process).ready, None);
        assert_eq!(look(9999, true, true, process).ready, None);
        assert_eq!(look(10000, true, true, process).ready, Some(process));
        assert!(look(10001, true, false, process).ended);
        assert_eq!(look(10100, false, true, process).ready, None);
        assert_eq!(look(10299, false, true, process).ready, None);
        let replacement = ProcessIdentity {
            start_time: 2,
            ..process
        };
        let changed = look(10300, false, true, replacement);
        assert!(changed.ended);
        assert_eq!(changed.ready, None);
        assert_eq!(
            look(10500, false, true, replacement).ready,
            Some(replacement)
        );
    }
}
