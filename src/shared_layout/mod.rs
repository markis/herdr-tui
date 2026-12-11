//! A read-only mirror of herdr-app's layout: the local core's `herdr-app` document shown as
//! extra workspaces. The TUI never writes the document and never kills a mirrored terminal.

pub(crate) mod doc;
mod reconcile;
#[cfg(unix)]
pub(crate) mod sync;

use crate::layout::PaneId;

pub(crate) use doc::{LeafKind, SharedLayout};
pub(crate) use reconcile::{AttachRequest, MirrorHooks};

pub(crate) const DOC_NAME: &str = "herdr-app";
pub(crate) const READ_ONLY_TITLE: &str = "herdr-app layout is read-only";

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
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MirrorPane {
    pub key: String,
    pub pane_id: PaneId,
    pub kind: LeafKind,
}

/// The notice for a structural change refused in a mirrored workspace.
pub(crate) fn refusal_message(action: &str) -> String {
    format!("cannot {action}: this workspace mirrors herdr-app's layout, which herdr only reads")
}
