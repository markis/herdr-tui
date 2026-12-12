//! Session persistence — save/restore workspaces, layouts, and working directories.
//!
//! Stored at `~/.config/herdr/session.json`.
//! Optional pane screen history is stored separately at `session-history.json`.
//! Installed plugins are persisted separately at `plugins.json`.

mod io;
pub mod plugin_registry;
mod restore;
mod snapshot;
mod writer;

pub use self::io::{clear_history, load, load_history};
pub use self::restore::restore;
pub(crate) use self::restore::restore_pane_private_fields;
pub(crate) use self::restore::restored_worktree_space_membership;
#[cfg(unix)]
pub use self::restore::{handoff_pane_aliases, restore_handoff};
pub use self::snapshot::{
    capture, capture_history, capture_shared, DirectionSnapshot, LayoutSnapshot, PaneSnapshot,
    SessionHistorySnapshot, SessionSnapshot, SharedLayoutSnapshot, SharedPaneSnapshot,
    SharedSpaceSnapshot, SharedTabSnapshot, StoppedSharedLayout, TabSnapshot, WorkspaceSnapshot,
};
#[cfg(test)]
pub use self::snapshot::{PaneAgentResumeSnapshot, PaneAgentSessionSnapshot};
pub(crate) use self::writer::SessionWriter;
