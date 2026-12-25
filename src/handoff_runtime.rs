#[cfg(unix)]
use serde::{Deserialize, Serialize};

/// Long-lived pane runtime transferred during server replacement.
///
/// Handoff preserves server-owned session state such as PTYs, processes, agent
/// identity, and durable plugin/session metadata. It intentionally does not
/// preserve transient coordination such as in-flight requests, waits,
/// subscriptions, client sockets, or pane-to-pane messages; clients reconnect
/// and retry those operations after replacement.
#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffRuntimeState {
    #[serde(skip)]
    pub(crate) private: bool,
    pub pane_id: u32,
    pub child_pid: u32,
    pub rows: u16,
    pub cols: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    #[serde(default)]
    pub keyboard_protocol_flags: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_protocol_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_state: Option<crate::pane::InputState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<String>,
    /// Detection evidence can be cleared independently of the display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_osc_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_osc_progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_osc_owner: Option<HandoffOscOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_history_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<crate::terminal::state::HandoffAgentState>,
    /// Ordering and completion facts survive server replacement, not cold restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_agent_state_change_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_agent_completion_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_baseline: Option<crate::terminal::state::HandoffSequenceBaseline>,
    /// Present only while a caller is reading output from a captured position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_capture: Option<crate::pty::output::OutputCapture>,
}

#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffOscOwner {
    pub agent: String,
    pub pid: u32,
}

#[cfg(unix)]
impl HandoffRuntimeState {
    pub fn with_pane_id(mut self, pane_id: crate::layout::PaneId) -> Self {
        self.pane_id = pane_id.raw();
        self
    }

    /// Whether the exporting server recorded this pane on the alternate
    /// screen. Answered here on the carried manifest data — importers must
    /// not re-query a terminal that does not exist yet on their side.
    pub fn carries_alternate_screen(&self) -> bool {
        self.input_state
            .as_ref()
            .is_some_and(|input_state| input_state.alternate_screen)
    }
}

#[derive(Debug)]
pub(crate) struct ImportedHandoffRuntime {
    #[cfg(unix)]
    pub master_fd: std::os::fd::RawFd,
    #[cfg(unix)]
    pub state: HandoffRuntimeState,
}
