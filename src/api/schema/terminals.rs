use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::SplitDirection;

/// A live terminal of this server's herdr-core session that no pane of the shared layout shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnplacedTerminalInfo {
    /// The core address, such as `t7`.
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The foreground program's folder, else the folder it started in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The foreground program's name, else the started program's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Core lost its program and is starting a new shell in it.
    #[serde(default)]
    pub lost: bool,
    /// The state word the program last reported to herdr-core (OSC 7501), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// When core started it, in milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<u64>,
}

/// Places an unplaced terminal as a split of a pane; nothing is restarted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TerminalPlaceParams {
    /// The core address from `terminal.unplaced.list`.
    pub address: String,
    /// The pane to split; without it, the focused pane of `tab_id`, else of the active tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    /// Right when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<SplitDirection>,
    #[serde(default)]
    pub focus: bool,
}
