//! herdr-app's layout shared with the TUI: the local core's `herdr-app` document shown as
//! extra workspaces, and structural edits on them written back to the document.

pub(crate) mod doc;
pub(crate) mod ops;
mod reconcile;
pub(crate) mod revive;
pub(crate) mod source;
#[cfg(unix)]
pub(crate) mod sync;
pub(crate) mod unplaced;
pub(crate) mod validate;
pub(crate) mod write;

use std::collections::HashMap;

use crate::layout::PaneId;
use crate::terminal::TerminalId;

pub(crate) use doc::{LeafKind, SharedLayout};
pub(crate) use reconcile::{AttachRequest, MirrorHooks};

pub(crate) const DOC_NAME: &str = "herdr-app";
pub(crate) const READ_ONLY_TITLE: &str = "herdr-app layout is read-only";
pub(crate) const WRITE_FAILED_TITLE: &str = "herdr-app layout not changed";

/// Marks a workspace that mirrors one herdr-app space.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MirrorSpace {
    pub key: String,
    /// One per workspace tab, in the same order.
    pub tabs: Vec<MirrorTab>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MirrorTab {
    pub key: String,
    pub panes: Vec<MirrorPane>,
    /// The projected tree the tab's layout was built from.
    pub root: Option<doc::Tree>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MirrorPane {
    pub key: String,
    pub pane_id: PaneId,
    pub kind: LeafKind,
}

/// Identities promised to document nodes about to be written, so a pane started for a node
/// gets its herdr ids (and their environment) before the node exists.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Reservations {
    /// Space id → workspace id.
    pub spaces: HashMap<String, String>,
    /// Tab id → public tab number.
    pub tabs: HashMap<String, usize>,
    /// Node id → pane identity.
    pub panes: HashMap<String, ReservedPane>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReservedPane {
    pub pane_id: PaneId,
    /// The public pane number in its workspace; None takes the next free one.
    pub number: Option<usize>,
    /// A moving pane's terminal, kept attached across the move.
    pub terminal_id: Option<TerminalId>,
}

/// The notice for a structural change refused in a mirrored workspace.
pub(crate) fn refusal_message(action: &str) -> String {
    format!("cannot {action}: this workspace mirrors herdr-app's layout, which herdr only reads")
}
