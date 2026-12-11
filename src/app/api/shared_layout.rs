//! Structural changes on mirrored workspaces, written to herdr-app's layout document.
//!
//! Every change is an intent written through the document's compare-and-swap loop; the model
//! then changes only by applying the document that results, as for a change from herdr-app.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::layout::Direction;
use serde_json::Value;
use tracing::{debug, warn};

use super::responses::{encode_error, encode_success};
use super::App;
use crate::api::schema::{
    EventData, EventEnvelope, EventKind, Method, PaneMoveDestination, PaneMoveParams,
    PaneMoveResult, PaneRenameParams, PaneSplitParams, ResponseResult, SplitDirection,
    TabCreateParams,
};
use crate::layout::{Node, PaneId};
use crate::shared_layout::doc::{weight, SharedLayout, SplitOrigin, Tree};
use crate::shared_layout::ops::{self, Axis, Edge, Intent};
use crate::shared_layout::write::{
    self, PaneIdentity, PendingResize, TerminalSpec, WriteError, Written,
};
use crate::shared_layout::ReservedPane;

/// How long a drag must rest before its ratios are written.
pub(crate) const RESIZE_SETTLE: Duration = Duration::from_millis(300);

impl App {
    /// The response to a structural change on a mirrored workspace; None leaves the call to
    /// the native handlers.
    pub(super) fn handle_shared_layout_change(
        &mut self,
        id: &str,
        method: &Method,
    ) -> Option<String> {
        if let Method::LayoutApply(params) = method {
            if self.layout_is_shared() && params.tab_id.is_none() && params.workspace_id.is_none() {
                return Some(encode_error(
                    id.to_owned(),
                    "mirrored_layout",
                    "cannot apply a layout as a new workspace while the layout is shared",
                ));
            }
        }
        let target = self.structural_target(method)?;
        let mirrored = target
            .workspaces
            .iter()
            .filter(|ws_idx| {
                self.state
                    .workspaces
                    .get(**ws_idx)
                    .is_some_and(|ws| ws.is_mirrored())
            })
            .count();
        if mirrored == 0 {
            return None;
        }
        let refuse = |app: &mut Self| {
            app.refuse_mirrored_change(method)
                .map(|message| encode_error(id.to_owned(), "mirrored_layout", message))
        };
        if self.shared_layout.backend.is_none() || mirrored != target.workspaces.len() {
            return refuse(self);
        }
        if let Some(reason) = self.shared_layout.read_only.clone() {
            let message = format!("cannot {}: {reason}", target.action);
            self.shared_layout_notice(crate::shared_layout::READ_ONLY_TITLE, &message);
            return Some(encode_error(id.to_owned(), "mirrored_layout", message));
        }
        let id = id.to_owned();
        Some(match method {
            Method::PaneSplit(params) => self.shared_pane_split(id, params.clone()),
            Method::PaneClose(target) => self.shared_pane_close(id, &target.pane_id),
            Method::PaneRename(params) => self.shared_pane_rename(id, params.clone()),
            Method::PaneSwap(params) => {
                let before = self.mirrored_pane_orders();
                let response = self.handle_pane_swap(id, params.clone());
                self.commit_swaps(&before);
                response
            }
            Method::PaneMove(params) => self.shared_pane_move(id, params.clone()),
            Method::PaneResize(params) => {
                let response = self.handle_pane_resize(id, params.clone());
                let ws_idx = match params.pane_id.as_deref() {
                    Some(pane_id) => self.parse_pane_id(pane_id).map(|(ws_idx, _)| ws_idx),
                    None => self.state.active,
                };
                if let Some(ws_idx) = ws_idx {
                    self.commit_ratios(ws_idx);
                }
                response
            }
            Method::LayoutSetSplitRatio(params) => {
                let response = self.handle_layout_set_split_ratio(id, params.clone());
                let ws_idx = match (&params.tab_id, &params.pane_id) {
                    (Some(tab_id), _) => self.parse_tab_id(tab_id).map(|(ws_idx, _)| ws_idx),
                    (None, Some(pane_id)) => self.parse_pane_id(pane_id).map(|(ws_idx, _)| ws_idx),
                    (None, None) => self.state.active,
                };
                if let Some(ws_idx) = ws_idx {
                    self.defer_ratios(ws_idx);
                }
                response
            }
            Method::TabCreate(params) => self.shared_tab_create(id, params.clone()),
            Method::TabRename(params) => {
                let Some(intent) = self.parse_tab_id(&params.tab_id).and_then(|(ws, tab)| {
                    Some(Intent::RenameTab {
                        tab: self.mirror_tab_key(ws, tab)?,
                        name: params.label.clone(),
                    })
                }) else {
                    return Some(encode_error(id, "tab_not_found", "tab not found"));
                };
                match self.write_shared(vec![intent]) {
                    Ok(_) => self.handle_tab_get_after_write(id, &params.tab_id),
                    Err(err) => encode_error(id, "mirrored_layout", err.to_string()),
                }
            }
            Method::TabMove(params) => {
                let Some((ws_idx, tab_idx)) = self.parse_tab_id(&params.tab_id) else {
                    return Some(encode_error(id, "tab_not_found", "tab not found"));
                };
                let tabs = self.state.workspaces[ws_idx].tabs.len();
                if params.insert_index > tabs {
                    return Some(encode_error(
                        id,
                        "tab_move_failed",
                        format!("insert_index {} is out of bounds", params.insert_index),
                    ));
                }
                let index = if tab_idx < params.insert_index {
                    params.insert_index - 1
                } else {
                    params.insert_index
                };
                let Some(tab) = self.mirror_tab_key(ws_idx, tab_idx) else {
                    return Some(encode_error(id, "tab_not_found", "tab not found"));
                };
                match self.write_shared(vec![Intent::MoveTab { tab, index }]) {
                    Ok(_) => encode_success(
                        id,
                        ResponseResult::TabList {
                            tabs: self.tab_list_info(ws_idx),
                        },
                    ),
                    Err(err) => encode_error(id, "mirrored_layout", err.to_string()),
                }
            }
            Method::TabClose(target) => {
                let Some(intent) = self.parse_tab_id(&target.tab_id).and_then(|(ws, tab)| {
                    Some(Intent::CloseTab {
                        tab: self.mirror_tab_key(ws, tab)?,
                    })
                }) else {
                    return Some(encode_error(id, "tab_not_found", "tab not found"));
                };
                self.close_shared(id, intent)
            }
            Method::WorkspaceRename(params) => {
                let Some(space) = self
                    .parse_workspace_id(&params.workspace_id)
                    .and_then(|ws_idx| self.mirror_space_key(ws_idx))
                else {
                    return Some(encode_error(
                        id,
                        "workspace_not_found",
                        "workspace not found",
                    ));
                };
                let intent = Intent::RenameSpace {
                    space: space.clone(),
                    name: params.label.clone(),
                };
                match self.write_shared(vec![intent]) {
                    Ok(_) => match self.mirrored_workspace(&space) {
                        Some(ws_idx) => encode_success(
                            id,
                            ResponseResult::WorkspaceInfo {
                                workspace: self.workspace_info(ws_idx),
                            },
                        ),
                        None => encode_error(id, "workspace_not_found", "workspace not found"),
                    },
                    Err(err) => encode_error(id, "mirrored_layout", err.to_string()),
                }
            }
            Method::WorkspaceMove(params) => self.shared_workspace_move(id, params),
            Method::WorkspaceClose(target) => {
                let Some(space) = self
                    .parse_workspace_id(&target.workspace_id)
                    .and_then(|ws_idx| self.mirror_space_key(ws_idx))
                else {
                    return Some(encode_error(
                        id,
                        "workspace_not_found",
                        "workspace not found",
                    ));
                };
                self.close_shared(id, Intent::CloseSpace { space })
            }
            _ => return refuse(self),
        })
    }

    pub(super) fn shared_layout_notice(&mut self, title: &str, context: &str) {
        self.state.toast = Some(crate::app::state::ToastNotification {
            kind: crate::app::ToastKind::NeedsAttention,
            title: title.to_owned(),
            context: context.to_owned(),
            position: None,
            target: None,
        });
    }

    /// Writes `intents` (after any drag waiting to be written) and applies the document that
    /// results. Intents whose target is gone are dropped with a notice, closes silently.
    pub(crate) fn write_shared(&mut self, intents: Vec<Intent>) -> Result<Written, WriteError> {
        let mut batch = self.take_pending_ratios();
        batch.extend(intents);
        let Some(backend) = self.shared_layout.backend.as_mut() else {
            return Err(WriteError::Failed("layout sharing is off".into()));
        };
        let result = write::write(backend.as_mut(), &batch, &mut std::thread::sleep);
        match &result {
            Ok(written) => {
                debug!(
                    version = written.version,
                    wrote = written.wrote,
                    dropped = written.dropped.len(),
                    "wrote herdr-app's layout"
                );
                let layout = SharedLayout::decode(written.value.clone(), written.version);
                self.apply_shared_layout(layout, false);
                let notices = written
                    .dropped
                    .iter()
                    .filter(|dropped| !dropped.intent.is_close())
                    .map(|dropped| dropped.reason.clone())
                    .collect::<Vec<_>>();
                if !notices.is_empty() {
                    self.shared_layout_notice(
                        crate::shared_layout::WRITE_FAILED_TITLE,
                        &notices.join("; "),
                    );
                }
            }
            Err(err) => {
                warn!(%err, "cannot write herdr-app's layout");
                if let WriteError::ReadOnly(reason) = err {
                    self.shared_layout.read_only = Some(reason.clone());
                }
                self.shared_layout_notice(
                    crate::shared_layout::WRITE_FAILED_TITLE,
                    &err.to_string(),
                );
                // The model may hold a speculative change; the document decides.
                self.reapply_shared_layout();
            }
        }
        // Identities a write did not use are released.
        self.shared_layout.reserved = Default::default();
        result
    }

    /// Applies the last document again, undoing any local change it does not hold.
    pub(crate) fn reapply_shared_layout(&mut self) {
        let (Some(value), Some(version)) = (
            self.shared_layout.applied.clone(),
            self.shared_layout.applied_version,
        ) else {
            return;
        };
        self.apply_shared_layout(SharedLayout::decode(value, version), false);
    }

    /// Writes an intent that places a terminal started for it; a failed write ends it.
    pub(crate) fn write_placing(&mut self, intent: Intent) -> Result<(), String> {
        let address = intent.new_terminal().map(str::to_owned);
        let outcome = match self.write_shared(vec![intent.clone()]) {
            Ok(written) => match written.dropped.iter().find(|d| d.intent == intent) {
                Some(dropped) => Err(dropped.reason.clone()),
                None => Ok(()),
            },
            Err(err) => Err(err.to_string()),
        };
        if outcome.is_err() {
            if let (Some(address), Some(backend)) = (address, self.shared_layout.backend.as_mut()) {
                backend.kill_terminal(&address);
            }
        }
        outcome
    }

    /// Ends every terminal the close removes, whoever started it, then removes the nodes.
    fn close_shared(&mut self, id: String, intent: Intent) -> String {
        let terminals = self
            .shared_layout
            .applied
            .as_ref()
            .map(|doc| ops::terminals_closed_by(doc, &intent))
            .unwrap_or_default();
        if let Some(backend) = self.shared_layout.backend.as_mut() {
            for address in &terminals {
                backend.kill_terminal(address);
            }
        }
        match self.write_shared(vec![intent]) {
            Ok(_) => encode_success(id, ResponseResult::Ok {}),
            Err(err) => encode_error(id, "mirrored_layout", err.to_string()),
        }
    }

    pub(super) fn mirror_space_key(&self, ws_idx: usize) -> Option<String> {
        Some(
            self.state
                .workspaces
                .get(ws_idx)?
                .mirror
                .as_ref()?
                .key
                .clone(),
        )
    }

    pub(super) fn mirror_tab_key(&self, ws_idx: usize, tab_idx: usize) -> Option<String> {
        let mirror = self.state.workspaces.get(ws_idx)?.mirror.as_ref()?;
        Some(mirror.tabs.get(tab_idx)?.key.clone())
    }

    pub(super) fn mirror_pane_key(
        &self,
        ws_idx: usize,
        pane_id: PaneId,
    ) -> Option<(usize, String)> {
        let mirror = self.state.workspaces.get(ws_idx)?.mirror.as_ref()?;
        mirror.tabs.iter().enumerate().find_map(|(tab_idx, tab)| {
            tab.panes
                .iter()
                .find(|pane| pane.pane_id == pane_id)
                .map(|pane| (tab_idx, pane.key.clone()))
        })
    }

    fn mirrored_workspace(&self, space: &str) -> Option<usize> {
        self.state
            .workspaces
            .iter()
            .position(|ws| ws.mirror.as_ref().is_some_and(|mirror| mirror.key == space))
    }

    fn mirrored_pane(&self, key: &str) -> Option<(usize, usize, PaneId)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(ws_idx, ws)| {
                ws.mirror
                    .as_ref()?
                    .tabs
                    .iter()
                    .enumerate()
                    .find_map(|(tab_idx, tab)| {
                        tab.panes
                            .iter()
                            .find(|pane| pane.key == key)
                            .map(|pane| (ws_idx, tab_idx, pane.pane_id))
                    })
            })
    }

    fn mirrored_tab(&self, tab: &str) -> Option<(usize, usize)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(ws_idx, ws)| {
                let position = ws.mirror.as_ref()?.tabs.iter().position(|t| t.key == tab)?;
                Some((ws_idx, position))
            })
    }

    fn handle_tab_get_after_write(&mut self, id: String, tab_id: &str) -> String {
        match self
            .parse_tab_id(tab_id)
            .and_then(|(ws_idx, tab_idx)| self.tab_info(ws_idx, tab_idx))
        {
            Some(tab) => encode_success(id, ResponseResult::TabInfo { tab }),
            None => encode_error(id, "tab_not_found", "tab not found"),
        }
    }

    /// Promises a new pane's identity to the node `key` the next write adds, so its terminal
    /// starts with the ids the pane will have.
    fn reserve_pane(&mut self, ws_idx: usize, key: &str) -> Option<usize> {
        let ws = self.state.workspaces.get_mut(ws_idx)?;
        let number = ws.next_public_pane_number;
        ws.next_public_pane_number += 1;
        self.shared_layout.reserved.panes.insert(
            key.to_owned(),
            ReservedPane {
                pane_id: PaneId::alloc(),
                number: Some(number),
                terminal_id: None,
            },
        );
        Some(number)
    }

    fn reserve_tab(&mut self, ws_idx: usize, key: &str) -> Option<usize> {
        let ws = self.state.workspaces.get_mut(ws_idx)?;
        let number = ws.next_public_tab_number;
        ws.next_public_tab_number += 1;
        self.shared_layout
            .reserved
            .tabs
            .insert(key.to_owned(), number);
        Some(number)
    }

    fn identity(&self, ws_idx: usize, tab_number: usize, pane_number: usize) -> PaneIdentity {
        let workspace_id = self.public_workspace_id(ws_idx);
        PaneIdentity {
            tab_id: crate::workspace::public_tab_id_for_number(&workspace_id, tab_number),
            pane_id: crate::workspace::public_pane_id_for_number(&workspace_id, pane_number),
            workspace_id,
        }
    }

    // Each argument is a distinct part of the terminal's launch.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn terminal_spec(
        &self,
        cwd: PathBuf,
        env: Vec<(String, String)>,
        (rows, cols): (u16, u16),
        space: &str,
        tab: &str,
        identity: PaneIdentity,
    ) -> TerminalSpec {
        TerminalSpec {
            identity,
            cwd,
            env,
            rows,
            cols,
            space: space.to_owned(),
            tab: tab.to_owned(),
            default_shell: self.state.default_shell.clone(),
            shell_mode: self.state.shell_mode,
            key: ops::fresh_id("hk_"),
        }
    }

    pub(crate) fn run_shared_terminal(&mut self, spec: &TerminalSpec) -> Result<String, String> {
        let address = match self.shared_layout.backend.as_mut() {
            Some(backend) => backend.run_terminal(spec)?,
            None => return Err("layout sharing is off".into()),
        };
        self.shared_layout.private.insert(
            address.clone(),
            crate::persist::SharedPaneSnapshot {
                key: Some(spec.key.clone()),
                ..Default::default()
            },
        );
        Ok(address)
    }

    fn focus_shared_pane(&mut self, ws_idx: usize, tab_idx: usize, pane_id: PaneId) {
        let previous = self.state.current_pane_focus_target();
        self.state.switch_workspace_tab(ws_idx, tab_idx);
        if let Some(tab) = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .and_then(|ws| ws.tabs.get_mut(tab_idx))
        {
            tab.layout.focus_pane(pane_id);
        }
        self.state
            .record_pane_focus_change(previous, ws_idx, pane_id);
        self.state.mode = crate::app::Mode::Terminal;
    }

    fn shared_pane_split(&mut self, id: String, params: PaneSplitParams) -> String {
        let target = match (&params.target_pane_id, &params.workspace_id) {
            (Some(pane_id), _) => self.parse_pane_id(pane_id),
            (None, workspace_id) => workspace_id
                .as_deref()
                .map_or(self.state.active, |ws| self.parse_workspace_id(ws))
                .and_then(|ws_idx| {
                    Some((
                        ws_idx,
                        self.state.workspaces.get(ws_idx)?.focused_pane_id()?,
                    ))
                }),
        };
        let Some((ws_idx, target_pane)) = target else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let (Some((tab_idx, node)), Some(space)) = (
            self.mirror_pane_key(ws_idx, target_pane),
            self.mirror_space_key(ws_idx),
        ) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some(tab) = self.mirror_tab_key(ws_idx, tab_idx) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let env = match super::env::normalize_launch_env(params.env) {
            Ok(env) => env,
            Err((code, message)) => return encode_error(id, &code, message),
        };
        let (axis, direction) = match params.direction {
            SplitDirection::Right => (Axis::Row, Direction::Horizontal),
            SplitDirection::Down => (Axis::Column, Direction::Vertical),
        };
        let size = self
            .state
            .new_pane_size(crate::ui::NewPanePlacement::Split {
                ws_idx,
                target: target_pane,
                direction,
                ratio: params.ratio.unwrap_or(0.5),
            });
        let cwd = params.cwd.map(PathBuf::from).unwrap_or_else(|| {
            let follow = self.launch_cwd_for_pane_in_workspace(ws_idx, target_pane);
            self.resolve_new_terminal_cwd(follow)
        });
        let pane = ops::fresh_id("p");
        let tab_number = self.state.workspaces[ws_idx].tabs[tab_idx].number;
        let Some(pane_number) = self.reserve_pane(ws_idx, &pane) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let identity = self.identity(ws_idx, tab_number, pane_number);
        let spec = self.terminal_spec(cwd, env, size, &space, &tab, identity);
        let address = match self.run_shared_terminal(&spec) {
            Ok(address) => address,
            Err(err) => {
                self.shared_layout.reserved = Default::default();
                return encode_error(id, "pane_split_failed", err);
            }
        };
        let intent = Intent::SplitPane {
            target: node,
            axis,
            pane: pane.clone(),
            container: ops::fresh_id("s"),
            address,
            ratio: params.ratio,
        };
        if let Err(err) = self.write_placing(intent) {
            return encode_error(id, "pane_split_failed", err);
        }
        self.respond_new_pane(id, &pane, params.focus)
    }

    pub(super) fn respond_new_pane(&mut self, id: String, key: &str, focus: bool) -> String {
        let Some((ws_idx, tab_idx, pane_id)) = self.mirrored_pane(key) else {
            return encode_error(id, "pane_not_found", "the new pane left the layout");
        };
        if focus {
            self.focus_shared_pane(ws_idx, tab_idx, pane_id);
        }
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: pane.clone() },
        });
        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    fn shared_pane_close(&mut self, id: String, pane_id: &str) -> String {
        let Some((ws_idx, pane)) = self.parse_pane_id(pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some((_, node)) = self.mirror_pane_key(ws_idx, pane) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        self.close_shared(id, Intent::ClosePane { pane: node })
    }

    fn shared_pane_rename(&mut self, id: String, params: PaneRenameParams) -> String {
        let Some((ws_idx, pane)) = self.parse_pane_id(&params.pane_id) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let Some((_, node)) = self.mirror_pane_key(ws_idx, pane) else {
            return encode_error(id, "pane_not_found", "pane not found");
        };
        let intent = Intent::RenamePane {
            pane: node.clone(),
            title: params.label.unwrap_or_default(),
        };
        if let Err(err) = self.write_shared(vec![intent]) {
            return encode_error(id, "mirrored_layout", err.to_string());
        }
        match self
            .mirrored_pane(&node)
            .and_then(|(ws_idx, _, pane_id)| self.pane_info(ws_idx, pane_id))
        {
            Some(pane) => encode_success(id, ResponseResult::PaneInfo { pane }),
            None => encode_error(id, "pane_not_found", "pane not found"),
        }
    }

    fn shared_tab_create(&mut self, id: String, params: TabCreateParams) -> String {
        let Some(ws_idx) = params
            .workspace_id
            .as_deref()
            .map_or(self.state.active, |ws| self.parse_workspace_id(ws))
        else {
            return encode_error(id, "workspace_not_found", "workspace not found");
        };
        let Some(space) = self.mirror_space_key(ws_idx) else {
            return encode_error(id, "workspace_not_found", "workspace not found");
        };
        let env = match super::env::normalize_launch_env(params.env) {
            Ok(env) => env,
            Err((code, message)) => return encode_error(id, &code, message),
        };
        let cwd = params.cwd.map(PathBuf::from).unwrap_or_else(|| {
            let follow = self.focused_pane_cwd_in_workspace(ws_idx);
            self.resolve_new_terminal_cwd(follow)
        });
        let active = self.state.workspaces[ws_idx].active_tab_index();
        let after = self.mirror_tab_key(ws_idx, active);
        let size = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let tab = ops::fresh_id("tb");
        let pane = ops::fresh_id("p");
        let (Some(tab_number), Some(pane_number)) = (
            self.reserve_tab(ws_idx, &tab),
            self.reserve_pane(ws_idx, &pane),
        ) else {
            return encode_error(id, "workspace_not_found", "workspace not found");
        };
        let identity = self.identity(ws_idx, tab_number, pane_number);
        let spec = self.terminal_spec(cwd, env, size, &space, &tab, identity);
        let address = match self.run_shared_terminal(&spec) {
            Ok(address) => address,
            Err(err) => {
                self.shared_layout.reserved = Default::default();
                return encode_error(id, "tab_create_failed", err);
            }
        };
        let intent = Intent::NewTab {
            space,
            tab: tab.clone(),
            name: params.label.unwrap_or_default(),
            pane,
            address,
            after,
        };
        if let Err(err) = self.write_placing(intent) {
            return encode_error(id, "tab_create_failed", err);
        }
        let Some((ws_idx, tab_idx)) = self.mirrored_tab(&tab) else {
            return encode_error(id, "tab_not_found", "the new tab left the layout");
        };
        if params.focus {
            self.state.switch_workspace_tab(ws_idx, tab_idx);
        }
        let Some(tab) = self.tab_info(ws_idx, tab_idx) else {
            return encode_error(id, "tab_not_found", "tab not found");
        };
        self.emit_event(EventEnvelope {
            event: EventKind::TabCreated,
            data: EventData::TabCreated { tab: tab.clone() },
        });
        encode_success(id, ResponseResult::TabInfo { tab })
    }

    fn shared_workspace_move(
        &mut self,
        id: String,
        params: &crate::api::schema::WorkspaceMoveParams,
    ) -> String {
        let Some(index) = self.parse_workspace_id(&params.workspace_id) else {
            return encode_error(id, "workspace_not_found", "workspace not found");
        };
        if params.insert_index > self.state.workspaces.len() {
            return encode_error(
                id,
                "workspace_move_failed",
                format!("insert_index {} is out of bounds", params.insert_index),
            );
        }
        let Some(space) = self.mirror_space_key(index) else {
            return encode_error(id, "workspace_not_found", "workspace not found");
        };
        let target = if index < params.insert_index {
            params.insert_index - 1
        } else {
            params.insert_index
        };
        // Mirrored workspaces follow the native ones; count the mirrored ones before the slot.
        let position = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .filter(|(ws_idx, _)| *ws_idx != index)
            .map(|(_, ws)| ws)
            .take(target)
            .filter(|ws| ws.is_mirrored())
            .count();
        match self.write_shared(vec![Intent::MoveSpace {
            space,
            index: position,
        }]) {
            Ok(_) => encode_success(
                id,
                ResponseResult::WorkspaceList {
                    workspaces: self.workspace_list_info(),
                },
            ),
            Err(err) => encode_error(id, "mirrored_layout", err.to_string()),
        }
    }

    fn shared_pane_move(&mut self, id: String, params: PaneMoveParams) -> String {
        let Some((source_ws, source_pane)) = self.parse_pane_id(&params.pane_id) else {
            return encode_error(id, "pane_not_found", "source pane not found");
        };
        let Some((source_tab, node)) = self.mirror_pane_key(source_ws, source_pane) else {
            return encode_error(id, "pane_not_found", "source pane not found");
        };
        let previous_pane_id = self
            .public_pane_id(source_ws, source_pane)
            .unwrap_or_else(|| params.pane_id.clone());
        let previous_workspace_id = self.public_workspace_id(source_ws);
        let previous_tab_id = self
            .public_tab_id(source_ws, source_tab)
            .unwrap_or_default();
        let intent = match &params.destination {
            PaneMoveDestination::Tab {
                tab_id,
                target_pane_id,
                split,
                ..
            } => {
                let Some((ws_idx, tab_idx)) = self.parse_tab_id(tab_id) else {
                    return encode_error(id, "tab_not_found", "target tab not found");
                };
                let target = match target_pane_id {
                    Some(pane_id) => self.parse_pane_id(pane_id).map(|(_, pane)| pane),
                    None => self.state.workspaces[ws_idx]
                        .tabs
                        .get(tab_idx)
                        .map(|tab| tab.layout.focused()),
                };
                let Some((_, target)) =
                    target.and_then(|target| self.mirror_pane_key(ws_idx, target))
                else {
                    return encode_error(id, "pane_not_found", "target pane not found");
                };
                if target == node {
                    return encode_error(
                        id,
                        "pane_move_failed",
                        "a pane cannot move beside itself",
                    );
                }
                Intent::MovePane {
                    pane: node.clone(),
                    target,
                    edge: match split {
                        SplitDirection::Right => Edge::Right,
                        SplitDirection::Down => Edge::Bottom,
                    },
                    container: ops::fresh_id("s"),
                }
            }
            PaneMoveDestination::NewTab {
                workspace_id,
                label,
            } => {
                let ws_idx = match workspace_id {
                    Some(workspace_id) => self.parse_workspace_id(workspace_id),
                    None => Some(source_ws),
                };
                let Some(ws_idx) = ws_idx else {
                    return encode_error(id, "workspace_not_found", "workspace not found");
                };
                let Some(space) = self.mirror_space_key(ws_idx) else {
                    return encode_error(id, "workspace_not_found", "workspace not found");
                };
                let active = self.state.workspaces[ws_idx].active_tab_index();
                Intent::MovePaneToNewTab {
                    pane: node.clone(),
                    space,
                    tab: ops::fresh_id("tb"),
                    name: label.clone().unwrap_or_default(),
                    after: self.mirror_tab_key(ws_idx, active),
                }
            }
            PaneMoveDestination::NewWorkspace { label, .. } => {
                let folder = self
                    .launch_cwd_for_pane_in_workspace(source_ws, source_pane)
                    .map(|cwd| cwd.display().to_string())
                    .unwrap_or_default();
                Intent::MovePaneToNewSpace {
                    pane: node.clone(),
                    space: ops::fresh_id("sp"),
                    name: label.clone().unwrap_or_default(),
                    folder,
                    tab: ops::fresh_id("tb"),
                }
            }
        };
        let created_space = match &intent {
            Intent::MovePaneToNewSpace { space, .. } => Some(space.clone()),
            _ => None,
        };
        // The pane keeps its id and its running terminal, whose environment names it.
        let terminal_id = self.state.workspaces[source_ws]
            .tabs
            .get(source_tab)
            .and_then(|tab| tab.terminal_id(source_pane))
            .cloned();
        self.shared_layout.reserved.panes.insert(
            node.clone(),
            ReservedPane {
                pane_id: source_pane,
                number: None,
                terminal_id,
            },
        );
        if let Some(space) = &created_space {
            self.shared_layout
                .reserved
                .spaces
                .insert(space.clone(), crate::workspace::generate_workspace_id());
        }
        let created_tab = match &intent {
            Intent::MovePaneToNewTab { tab, .. } => Some(tab.clone()),
            Intent::MovePaneToNewSpace { tab, .. } => Some(tab.clone()),
            _ => None,
        };
        match self.write_shared(vec![intent.clone()]) {
            Ok(written) => {
                if let Some(dropped) = written.dropped.iter().find(|d| d.intent == intent) {
                    return encode_error(id, "pane_move_failed", dropped.reason.clone());
                }
            }
            Err(err) => return encode_error(id, "pane_move_failed", err.to_string()),
        }
        let Some((ws_idx, tab_idx, pane_id)) = self.mirrored_pane(&node) else {
            return encode_error(id, "pane_not_found", "the moved pane left the layout");
        };
        if self.public_workspace_id(ws_idx) != previous_workspace_id {
            // The old public id in the program's environment keeps naming the pane.
            self.state
                .public_pane_id_aliases
                .insert(previous_pane_id.clone(), pane_id);
        }
        if params.focus {
            self.focus_shared_pane(ws_idx, tab_idx, pane_id);
        }
        let (Some(pane), Some(target_layout)) = (
            self.pane_info(ws_idx, pane_id),
            self.pane_layout_snapshot(ws_idx, tab_idx),
        ) else {
            return encode_error(id, "pane_layout_unavailable", "pane layout unavailable");
        };
        let source_layout = self
            .parse_tab_id(&previous_tab_id)
            .filter(|place| *place != (ws_idx, tab_idx))
            .and_then(|(ws, tab)| self.pane_layout_snapshot(ws, tab))
            .map(Box::new);
        let created_workspace = created_space
            .and_then(|space| self.mirrored_workspace(&space))
            .map(|ws| self.workspace_info(ws));
        let created_tab = created_tab
            .and_then(|tab| self.mirrored_tab(&tab))
            .and_then(|(ws, tab)| self.tab_info(ws, tab));
        let focused_pane_id = target_layout.focused_pane_id.clone();
        let move_result = PaneMoveResult {
            changed: true,
            reason: None,
            previous_pane_id: previous_pane_id.clone(),
            previous_workspace_id: previous_workspace_id.clone(),
            previous_tab_id: previous_tab_id.clone(),
            pane: Box::new(pane.clone()),
            source_layout,
            target_layout: Box::new(target_layout),
            created_workspace: created_workspace.clone(),
            created_tab: created_tab.clone(),
            closed_workspace_id: None,
            closed_tab_id: None,
            focused_pane_id,
        };
        self.emit_event(EventEnvelope {
            event: EventKind::PaneMoved,
            data: EventData::PaneMoved {
                previous_pane_id,
                previous_workspace_id,
                previous_tab_id,
                pane: Box::new(pane),
                created_workspace,
                created_tab,
                closed_workspace_id: None,
                closed_tab_id: None,
            },
        });
        encode_success(id, ResponseResult::PaneMove { move_result })
    }

    /// Each mirrored tab's pane keys in tree order, to see what a native swap changed.
    fn mirrored_pane_orders(&self) -> Vec<(String, Vec<String>)> {
        let mut orders = Vec::new();
        for ws in &self.state.workspaces {
            let Some(mirror) = ws.mirror.as_ref() else {
                continue;
            };
            for (tab, mirror_tab) in ws.tabs.iter().zip(&mirror.tabs) {
                let keys = tab
                    .layout
                    .pane_ids()
                    .into_iter()
                    .filter_map(|pane_id| {
                        mirror_tab
                            .panes
                            .iter()
                            .find(|pane| pane.pane_id == pane_id)
                            .map(|pane| pane.key.clone())
                    })
                    .collect();
                orders.push((mirror_tab.key.clone(), keys));
            }
        }
        orders
    }

    /// Writes the swap a native handler made in a mirrored tab.
    fn commit_swaps(&mut self, before: &[(String, Vec<String>)]) {
        let after = self.mirrored_pane_orders();
        let mut intents = Vec::new();
        for (tab, keys) in &after {
            let Some((_, old)) = before.iter().find(|(key, _)| key == tab) else {
                continue;
            };
            let moved = old
                .iter()
                .zip(keys)
                .filter(|(old, new)| old != new)
                .map(|(old, _)| old.clone())
                .collect::<Vec<_>>();
            if let [pane, target] = moved.as_slice() {
                intents.push(Intent::SwapPanes {
                    pane: pane.clone(),
                    target: target.clone(),
                });
            }
        }
        if !intents.is_empty() {
            let _ = self.write_shared(intents);
        }
    }

    /// Resize intents for every split whose local ratio left the document's.
    fn ratio_intents(&self, ws_idx: usize) -> Vec<Intent> {
        let (Some(ws), Some(doc)) = (
            self.state.workspaces.get(ws_idx),
            self.shared_layout.applied.as_ref(),
        ) else {
            return Vec::new();
        };
        let Some(mirror) = ws.mirror.as_ref() else {
            return Vec::new();
        };
        let mut intents = Vec::new();
        for (tab, mirror_tab) in ws.tabs.iter().zip(&mirror.tabs) {
            if let Some(view) = mirror_tab.root.as_ref() {
                diff_ratios(view, tab.layout.root(), doc, &mut intents);
            }
        }
        intents
    }

    /// Writes a keyboard resize at once.
    fn commit_ratios(&mut self, ws_idx: usize) {
        let intents = self.ratio_intents(ws_idx);
        if !intents.is_empty() {
            let _ = self.write_shared(intents);
        }
    }

    /// A drag sends many ratios; the last one is written once the drag rests.
    fn defer_ratios(&mut self, ws_idx: usize) {
        let Some(ws) = self.state.workspaces.get(ws_idx) else {
            return;
        };
        self.shared_layout.pending_resize = Some(PendingResize {
            workspace_id: ws.id.clone(),
            tab: ws.active_tab_index(),
            due: Instant::now() + RESIZE_SETTLE,
        });
    }

    fn take_pending_ratios(&mut self) -> Vec<Intent> {
        let Some(pending) = self.shared_layout.pending_resize.take() else {
            return Vec::new();
        };
        self.state
            .workspaces
            .iter()
            .position(|ws| ws.id == pending.workspace_id)
            .map(|ws_idx| self.ratio_intents(ws_idx))
            .unwrap_or_default()
    }

    /// Writes a drag's ratios once it has rested.
    pub(crate) fn flush_due_shared_resize(&mut self, now: Instant) -> bool {
        if !self
            .shared_layout
            .pending_resize
            .as_ref()
            .is_some_and(|pending| now >= pending.due)
        {
            return false;
        }
        let intents = self.take_pending_ratios();
        if intents.is_empty() {
            return false;
        }
        let _ = self.write_shared(intents);
        true
    }

    /// Ends every terminal in the shared layout, as stopping ends native panes.
    pub(crate) fn kill_shared_layout_terminals(&mut self) {
        let Some(doc) = self.shared_layout.applied.as_ref() else {
            return;
        };
        if self.shared_layout.backend.is_none() {
            return;
        }
        let terminals = ops::all_terminals(doc);
        debug!(
            count = terminals.len(),
            "ending the shared layout's terminals"
        );
        #[cfg(unix)]
        for address in terminals {
            crate::core_backend::kill_terminal_later(address);
        }
        #[cfg(not(unix))]
        drop(terminals);
    }
}

fn diff_ratios(view: &Tree, node: &Node, doc: &Value, out: &mut Vec<Intent>) {
    let (
        Tree::Split {
            ratio: old,
            first,
            second,
            origin,
            ..
        },
        Node::Split {
            ratio: new,
            first: new_first,
            second: new_second,
            ..
        },
    ) = (view, node)
    else {
        return;
    };
    if (old - new).abs() > 1e-4 {
        if let Some(intent) = resize_intent(doc, origin, *new) {
            out.push(intent);
        }
    }
    diff_ratios(first, new_first, doc, out);
    diff_ratios(second, new_second, doc, out);
}

/// New weights for the children a split divides: the first takes `ratio` of their total and
/// the rest keep their proportions. Other children keep their weights.
fn resize_intent(doc: &Value, origin: &SplitOrigin, ratio: f32) -> Option<Intent> {
    let container = ops::find_node_value(doc, &origin.container)?;
    let children = container.get("children")?.as_array()?;
    let shares = origin
        .children
        .iter()
        .map(|id| {
            children
                .iter()
                .find(|child| child.get("id").and_then(Value::as_str) == Some(id))
                .map(|child| (id.clone(), weight(child)))
        })
        .collect::<Option<Vec<_>>>()?;
    let (first, rest) = shares.split_first()?;
    let total: f32 = shares.iter().map(|(_, share)| share).sum();
    let rest_total = total - first.1;
    let ratio = ratio.clamp(0.0, 1.0);
    let mut weights = vec![(first.0.clone(), total * ratio)];
    for (id, share) in rest {
        let scaled = if rest_total > 0.0 {
            share * (1.0 - ratio) * total / rest_total
        } else {
            (1.0 - ratio) * total / rest.len() as f32
        };
        weights.push((id.clone(), scaled));
    }
    Some(Intent::Resize {
        container: origin.container.clone(),
        weights,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::*;
    use crate::config::Config;
    use crate::shared_layout::write::fake::FakeStore;
    use crate::shared_layout::write::{DocStore, SetError, SharedBackend};

    #[derive(Default)]
    struct Shared {
        store: FakeStore,
        runs: Vec<TerminalSpec>,
        killed: Vec<String>,
        next: usize,
    }

    #[derive(Clone, Default)]
    struct FakeBackend(Arc<Mutex<Shared>>);

    impl DocStore for FakeBackend {
        fn get(&mut self) -> Result<(Value, u64), String> {
            self.0.lock().unwrap().store.get()
        }

        fn set(&mut self, value: &Value, version: u64) -> Result<u64, SetError> {
            self.0.lock().unwrap().store.set(value, version)
        }
    }

    impl SharedBackend for FakeBackend {
        fn run_terminal(&mut self, spec: &TerminalSpec) -> Result<String, String> {
            let mut shared = self.0.lock().unwrap();
            shared.next += 1;
            shared.runs.push(spec.clone());
            Ok(format!("t{}", 100 + shared.next))
        }

        fn kill_terminal(&mut self, address: &str) {
            self.0.lock().unwrap().killed.push(address.to_owned());
        }
    }

    fn document() -> Value {
        json!({"spaces": [{"id": "sp1", "name": "app", "folder": "/tmp", "rest": 1, "tabs": [
            {"id": "tb1", "name": "", "root": {"id": "tb1", "type": "row", "children": [
                {"id": "pa", "type": "block", "content": {"terminal": "t1"}, "size": {"weight": 0.5}},
                {"id": "pb", "type": "block", "content": {"terminal": "t2"}, "size": {"weight": 0.5},
                 "title": "b"}]}},
            {"id": "tb2", "name": "two", "root": {"id": "tb2", "type": "row", "children": [
                {"id": "pc", "type": "block", "content": {"terminal": "t3"}}]}}]}]})
    }

    fn app_with(document: Value) -> (App, FakeBackend) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let backend = FakeBackend::default();
        backend.0.lock().unwrap().store = FakeStore::new(document.clone());
        app.shared_layout.backend = Some(Box::new(backend.clone()));
        app.apply_shared_layout(SharedLayout::decode(document, 1), false);
        (app, backend)
    }

    fn call(app: &mut App, method: &str, params: Value) -> Value {
        let request =
            serde_json::from_value(json!({"id": "t", "method": method, "params": params})).unwrap();
        serde_json::from_str(&app.handle_api_request(request)).unwrap()
    }

    fn pane_id(app: &App, key: &str) -> String {
        let (ws_idx, _, pane) = app.mirrored_pane(key).unwrap();
        app.public_pane_id(ws_idx, pane).unwrap()
    }

    fn stored(backend: &FakeBackend) -> (Value, u64, usize) {
        let shared = backend.0.lock().unwrap();
        (
            shared.store.value.clone(),
            shared.store.version,
            shared.store.sets,
        )
    }

    fn node<'a>(doc: &'a Value, id: &str) -> &'a Value {
        ops::find_node_value(doc, id).unwrap()
    }

    #[tokio::test]
    async fn a_rename_lands_in_the_document_and_the_model_follows_it() {
        let (mut app, backend) = app_with(document());
        let pane = pane_id(&app, "pa");
        let response = call(
            &mut app,
            "pane.rename",
            json!({"pane_id": pane, "label": "web"}),
        );
        assert_eq!(response["result"]["pane"]["label"], "web", "{response}");
        let (doc, version, _) = stored(&backend);
        assert_eq!(node(&doc, "pa")["title"], "web");
        assert_eq!(app.shared_layout.applied_version, Some(version));
        assert_eq!(doc["spaces"][0]["rest"], 1);
    }

    #[tokio::test]
    async fn a_split_starts_a_labelled_terminal_then_writes_its_block() {
        let (mut app, backend) = app_with(document());
        let pane = pane_id(&app, "pa");
        let response = call(
            &mut app,
            "pane.split",
            json!({"target_pane_id": pane, "direction": "down", "focus": true}),
        );
        assert!(response.get("result").is_some(), "{response}");
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.runs.len(), 1);
        assert_eq!(
            (shared.runs[0].space.as_str(), shared.runs[0].tab.as_str()),
            ("sp1", "tb1")
        );
        let wrapper = &shared.store.value["spaces"][0]["tabs"][0]["root"]["children"][0];
        assert_eq!(wrapper["type"], "column");
        assert_eq!(wrapper["size"], json!({"weight": 0.5}));
        assert_eq!(wrapper["children"][1]["content"]["terminal"], "t101");
        let identity = shared.runs[0].identity.clone();
        drop(shared);
        assert_eq!(app.state.workspaces[0].tabs[0].panes.len(), 3);
        let new_key = wrapper_key(&app);
        let (_, _, focused) = app.mirrored_pane(&new_key).unwrap();
        assert_eq!(app.state.workspaces[0].tabs[0].layout.focused(), focused);
        let pane = &response["result"]["pane"];
        assert_eq!(pane["pane_id"], identity.pane_id.as_str(), "{response}");
        assert_eq!(pane["tab_id"], identity.tab_id.as_str());
        assert_eq!(pane["workspace_id"], identity.workspace_id.as_str());
        assert!(app.shared_layout.reserved.panes.is_empty());
    }

    fn wrapper_key(app: &App) -> String {
        let doc = app.shared_layout.applied.clone().unwrap();
        doc["spaces"][0]["tabs"][0]["root"]["children"][0]["children"][1]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn a_split_whose_write_fails_for_good_ends_its_terminal() {
        let (mut app, backend) = app_with(document());
        backend.0.lock().unwrap().store.conflicts = write::MAX_ATTEMPTS;
        let pane = pane_id(&app, "pa");
        let response = call(
            &mut app,
            "pane.split",
            json!({"target_pane_id": pane, "direction": "right"}),
        );
        assert_eq!(response["error"]["code"], "pane_split_failed", "{response}");
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.killed, vec!["t101".to_owned()]);
        assert_eq!(shared.store.value, document());
        drop(shared);
        assert_eq!(app.shared_layout.reserved, Default::default(), "released");
        assert_eq!(app.state.workspaces[0].tabs[0].panes.len(), 2);
    }

    #[tokio::test]
    async fn closing_ends_every_terminal_in_it_then_removes_the_nodes() {
        let (mut app, backend) = app_with(document());
        let pane = pane_id(&app, "pb");
        let response = call(&mut app, "pane.close", json!({"pane_id": pane}));
        assert!(response.get("result").is_some(), "{response}");
        let (doc, _, _) = stored(&backend);
        assert!(ops::find_node_value(&doc, "pb").is_none());
        assert_eq!(node(&doc, "pa")["size"], json!({"weight": 1.0}));
        assert_eq!(backend.0.lock().unwrap().killed, vec!["t2".to_owned()]);
        assert_eq!(app.state.workspaces[0].tabs[0].panes.len(), 1);

        let tab = app.public_tab_id(0, 1).unwrap();
        call(&mut app, "tab.close", json!({"tab_id": tab}));
        let workspace = app.public_workspace_id(0);
        call(
            &mut app,
            "workspace.close",
            json!({"workspace_id": workspace}),
        );
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.killed, vec!["t2", "t3", "t1"]);
        assert_eq!(shared.store.value, json!({"spaces": []}));
        drop(shared);
        assert!(app.state.workspaces.iter().all(|ws| !ws.is_mirrored()));
    }

    #[tokio::test]
    async fn tab_and_space_renames_and_moves_land() {
        let (mut app, backend) = app_with(document());
        let tab = app.public_tab_id(0, 1).unwrap();
        call(
            &mut app,
            "tab.rename",
            json!({"tab_id": tab, "label": "logs"}),
        );
        call(
            &mut app,
            "tab.move",
            json!({"tab_id": tab, "insert_index": 0}),
        );
        let workspace = app.public_workspace_id(0);
        call(
            &mut app,
            "workspace.rename",
            json!({"workspace_id": workspace, "label": "work"}),
        );
        let (doc, _, sets) = stored(&backend);
        assert_eq!(sets, 3);
        assert_eq!(doc["spaces"][0]["name"], "work");
        assert_eq!(doc["spaces"][0]["tabs"][0]["id"], "tb2");
        assert_eq!(doc["spaces"][0]["tabs"][0]["name"], "logs");
        assert_eq!(
            app.state.workspaces[0].tabs[0].custom_name.as_deref(),
            Some("logs")
        );
    }

    #[tokio::test]
    async fn a_new_tab_goes_after_the_active_one_with_a_labelled_terminal() {
        let (mut app, backend) = app_with(document());
        let workspace = app.public_workspace_id(0);
        let response = call(
            &mut app,
            "tab.create",
            json!({"workspace_id": workspace, "label": "x"}),
        );
        assert!(response.get("result").is_some(), "{response}");
        let (doc, _, _) = stored(&backend);
        let tabs = doc["spaces"][0]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[1]["name"], "x");
        assert_eq!(tabs[1]["root"]["id"], tabs[1]["id"]);
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.runs[0].tab, tabs[1]["id"].as_str().unwrap());
        let identity = shared.runs[0].identity.clone();
        drop(shared);
        assert_eq!(
            response["result"]["tab"]["tab_id"],
            identity.tab_id.as_str()
        );
        let pane_key = tabs[1]["root"]["children"][0]["id"].as_str().unwrap();
        let (ws_idx, _, pane) = app.mirrored_pane(pane_key).unwrap();
        assert_eq!(app.public_pane_id(ws_idx, pane), Some(identity.pane_id));
        assert_eq!(
            app.state.workspaces[0].tabs[2].number, 2,
            "existing tabs keep their numbers"
        );
        assert_eq!(app.state.workspaces[0].tabs[1].number, 3);
    }

    #[tokio::test]
    async fn focus_zoom_typing_and_scrolling_never_write() {
        let (mut app, backend) = app_with(document());
        let a = pane_id(&app, "pa");
        let b = pane_id(&app, "pb");
        let tab = app.public_tab_id(0, 1).unwrap();
        let workspace = app.public_workspace_id(0);
        call(&mut app, "pane.focus", json!({"pane_id": b}));
        call(&mut app, "pane.zoom", json!({"pane_id": a, "mode": "on"}));
        call(
            &mut app,
            "pane.send_text",
            json!({"pane_id": a, "text": "ls\r"}),
        );
        call(
            &mut app,
            "pane.scroll",
            json!({"pane_id": a, "offset_from_bottom": 3}),
        );
        call(&mut app, "tab.focus", json!({"tab_id": tab}));
        call(
            &mut app,
            "workspace.focus",
            json!({"workspace_id": workspace}),
        );
        let (doc, version, sets) = stored(&backend);
        assert_eq!((sets, version), (0, 1));
        assert_eq!(doc, document());
    }

    #[tokio::test]
    async fn a_drag_is_written_once_when_it_rests() {
        let (mut app, backend) = app_with(document());
        let tab = app.public_tab_id(0, 0).unwrap();
        for ratio in [0.6, 0.65, 0.7] {
            call(
                &mut app,
                "layout.set_split_ratio",
                json!({"tab_id": tab, "path": [], "ratio": ratio}),
            );
        }
        assert_eq!(stored(&backend).2, 0, "nothing is written mid-drag");
        assert!(!app.flush_due_shared_resize(Instant::now()));
        assert!(app.flush_due_shared_resize(Instant::now() + RESIZE_SETTLE * 2));
        let (doc, _, sets) = stored(&backend);
        assert_eq!(sets, 1);
        let a = node(&doc, "pa")["size"]["weight"].as_f64().unwrap();
        let b = node(&doc, "pb")["size"]["weight"].as_f64().unwrap();
        assert!((a - 0.7).abs() < 1e-5 && (b - 0.3).abs() < 1e-5, "{a} {b}");
    }

    #[tokio::test]
    async fn a_swap_lands_as_one_swap() {
        let (mut app, backend) = app_with(document());
        let a = pane_id(&app, "pa");
        let b = pane_id(&app, "pb");
        let response = call(
            &mut app,
            "pane.swap",
            json!({"source_pane_id": a, "target_pane_id": b}),
        );
        assert!(response.get("result").is_some(), "{response}");
        let (doc, _, sets) = stored(&backend);
        assert_eq!(sets, 1);
        let ids: Vec<_> = doc["spaces"][0]["tabs"][0]["root"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!("pb"), json!("pa")]);
    }

    #[tokio::test]
    async fn a_pane_moves_across_tabs_and_the_emptied_tab_closes() {
        let (mut app, backend) = app_with(document());
        let c = pane_id(&app, "pc");
        let tab = app.public_tab_id(0, 0).unwrap();
        let a = pane_id(&app, "pa");
        let response = call(
            &mut app,
            "pane.move",
            json!({"pane_id": c, "destination": {"type": "tab", "tab_id": tab,
                   "target_pane_id": a, "split": "right"}}),
        );
        assert!(response.get("result").is_some(), "{response}");
        let (doc, _, _) = stored(&backend);
        assert_eq!(doc["spaces"][0]["tabs"].as_array().unwrap().len(), 1);
        assert_eq!(app.state.workspaces[0].tabs.len(), 1);
        assert_eq!(app.state.workspaces[0].tabs[0].panes.len(), 3);
        assert!(
            backend.0.lock().unwrap().killed.is_empty(),
            "a move never kills"
        );
        assert_eq!(pane_id(&app, "pc"), c, "the moved pane keeps its public id");
        assert_eq!(
            response["result"]["move_result"]["pane"]["pane_id"],
            c.as_str()
        );
    }

    #[tokio::test]
    async fn a_pane_moved_to_a_new_space_keeps_its_id_and_terminal() {
        let (mut app, _backend) = app_with(document());
        let (ws_idx, _, before) = app.mirrored_pane("pc").unwrap();
        let old_public = pane_id(&app, "pc");
        let terminal = app.state.workspaces[ws_idx].tabs[1]
            .terminal_id(before)
            .cloned();
        let response = call(
            &mut app,
            "pane.move",
            json!({"pane_id": old_public, "destination": {"type": "new_workspace", "label": "n"}}),
        );
        assert!(response.get("result").is_some(), "{response}");
        let (ws_idx, tab_idx, after) = app.mirrored_pane("pc").unwrap();
        assert_eq!(after, before, "same pane");
        assert_eq!(
            app.state.workspaces[ws_idx].tabs[tab_idx]
                .terminal_id(after)
                .cloned(),
            terminal,
            "same terminal, never re-attached"
        );
        assert_eq!(
            app.parse_pane_id(&old_public),
            Some((ws_idx, after)),
            "the old id still resolves"
        );
        app.state.assert_invariants_for_test();
    }

    #[tokio::test]
    async fn a_document_with_an_unknown_node_type_refuses_writes() {
        let mut value = document();
        value["spaces"][0]["tabs"][1]["root"]["children"][0]["type"] = json!("sidebar");
        let (mut app, backend) = app_with(value.clone());
        assert!(app.shared_layout.read_only.is_some());
        let pane = pane_id(&app, "pa");
        let response = call(
            &mut app,
            "pane.rename",
            json!({"pane_id": pane, "label": "x"}),
        );
        assert_eq!(response["error"]["code"], "mirrored_layout", "{response}");
        assert_eq!(stored(&backend), (value, 1, 0));

        let mut fixed = document();
        fixed["spaces"][0]["name"] = json!("fixed");
        app.apply_shared_layout(SharedLayout::decode(fixed, 2), false);
        assert!(
            app.shared_layout.read_only.is_none(),
            "re-checked on every version"
        );
    }

    #[tokio::test]
    async fn without_sharing_mirrored_changes_stay_refused_and_natives_are_untouched() {
        let (mut app, backend) = app_with(document());
        app.shared_layout.backend = None;
        let pane = pane_id(&app, "pa");
        let response = call(
            &mut app,
            "pane.rename",
            json!({"pane_id": pane, "label": "x"}),
        );
        assert_eq!(response["error"]["code"], "mirrored_layout", "{response}");
        assert_eq!(stored(&backend).2, 0);
    }

    #[tokio::test]
    async fn an_older_read_never_replaces_a_newer_write() {
        let (mut app, _backend) = app_with(document());
        let pane = pane_id(&app, "pa");
        call(
            &mut app,
            "pane.rename",
            json!({"pane_id": pane, "label": "new"}),
        );
        app.apply_shared_layout(SharedLayout::decode(document(), 1), false);
        let doc = app.shared_layout.applied.clone().unwrap();
        assert_eq!(node(&doc, "pa")["title"], "new");
    }
}
