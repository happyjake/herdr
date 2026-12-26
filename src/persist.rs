//! Session persistence — save/restore workspaces, layouts, and working directories.
//!
//! Stored at `~/.config/herdr/session.json`.
//! Optional pane screen history is stored separately at `session-history.json`.
//! Installed plugins are persisted separately at `plugins.json`.

mod io;
pub mod logbook;
pub mod plugin_registry;
mod restore;
mod snapshot;
#[cfg(unix)]
pub(crate) use snapshot::capture_workspace;
pub(crate) mod workspace_ids;
mod writer;

pub use self::io::{clear_history, load, load_from_path, load_history, session_path};
pub use self::restore::restore;
pub(crate) use self::restore::restored_worktree_space_membership;
#[cfg(unix)]
pub use self::restore::{handoff_pane_aliases, restore_handoff};
pub use self::snapshot::{
    capture, capture_history, DirectionSnapshot, LayoutSnapshot, SessionHistorySnapshot,
    SessionSnapshot, TabSnapshot, WorkspaceSnapshot,
};
// Production code reaches these through persist-internal paths; only the
// unix live-handoff tests name them through the crate-level re-export.
#[cfg(all(test, unix))]
pub use self::snapshot::{PaneAgentSessionSnapshot, PaneSnapshot};
pub(crate) use self::writer::SessionWriter;
