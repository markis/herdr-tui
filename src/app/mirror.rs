//! Applies herdr-app's layout document to the app: reconcile, then attach terminal panes.

use tracing::{debug, warn};

use super::App;
use crate::api::schema::{EventData, EventEnvelope, EventKind};
use crate::shared_layout::{doc, AttachRequest, MirrorHooks, SharedLayout};

impl App {
    pub(crate) fn apply_shared_layout(&mut self, layout: SharedLayout, force: bool) {
        if let Some(saved) = self.shared_layout.startup_saved.take() {
            self.decide_shared_startup(saved, layout.raw, layout.version);
            return;
        }
        let version = layout.version;
        // A read from before this server's own write can arrive after it.
        if !force
            && self
                .shared_layout
                .applied_version
                .is_some_and(|applied| version < applied)
        {
            debug!(version, "skipping an older herdr-app layout");
            return;
        }
        self.track_shared_layout(&layout.raw, version);
        let spaces = match layout.index {
            Ok(spaces) => spaces,
            Err(reason) => {
                warn!(version, reason, "cannot read herdr-app's layout document");
                self.state.toast = Some(super::state::ToastNotification {
                    kind: super::ToastKind::NeedsAttention,
                    title: "herdr-app layout unreadable".to_owned(),
                    context: reason.clone(),
                    position: None,
                    target: None,
                });
                // The last readable layout stays on screen.
                if self.state.workspaces.iter().any(|ws| ws.is_mirrored()) {
                    return;
                }
                doc::unreadable_document(&reason)
            }
        };
        let hooks = MirrorHooks {
            events: self.event_tx.clone(),
            render_notify: self.render_notify.clone(),
            render_dirty: self.render_dirty.clone(),
        };
        let runtimes = &self.terminal_runtimes;
        let needs_attach = |terminal_id: &crate::terminal::TerminalId| {
            force && runtimes.get(terminal_id).is_none()
        };
        let outcome = self.state.reconcile_shared_layout(
            &spaces,
            &hooks,
            &needs_attach,
            &self.shared_layout.reserved,
        );
        debug!(
            version,
            spaces = spaces.len(),
            attach = outcome.attach.len(),
            created = outcome.created.len(),
            removed = outcome.removed.len(),
            "applied herdr-app's layout"
        );
        for request in outcome.attach {
            self.attach_mirrored_terminal(request);
        }
        self.shutdown_detached_terminal_runtimes();

        for workspace_id in outcome.removed {
            self.emit_event(EventEnvelope {
                event: EventKind::WorkspaceClosed,
                data: EventData::WorkspaceClosed {
                    workspace_id,
                    workspace: None,
                },
            });
        }
        for ws_idx in 0..self.state.workspaces.len() {
            let ws = &self.state.workspaces[ws_idx];
            if !ws.is_mirrored() {
                continue;
            }
            if outcome.created.contains(&ws.id) {
                if !self.shared_layout.announced_by_caller.contains(&ws.id) {
                    self.emit_workspace_open_events(ws_idx);
                }
            } else {
                for tab_idx in 0..ws.tabs.len() {
                    self.emit_layout_updated_event(ws_idx, tab_idx);
                }
            }
        }
        if self.layout_is_shared() {
            self.schedule_session_save();
        }
        self.refresh_unplaced_terminals();
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
    }

    /// Records the document the model now shows and whether it may be edited.
    fn track_shared_layout(&mut self, raw: &serde_json::Value, version: u64) {
        self.shared_layout.applied_version = Some(version);
        self.shared_layout.applied = Some(raw.clone());
        let read_only = crate::shared_layout::validate::validate(raw).err();
        if read_only.is_some() && read_only != self.shared_layout.read_only {
            if let Some(reason) = &read_only {
                warn!(version, reason, "herdr-app's layout is read-only");
                if self.shared_layout.backend.is_some() {
                    self.state.toast = Some(super::state::ToastNotification {
                        kind: super::ToastKind::NeedsAttention,
                        title: crate::shared_layout::READ_ONLY_TITLE.to_owned(),
                        context: format!("herdr leaves it as it is: {reason}"),
                        position: None,
                        target: None,
                    });
                }
            }
        }
        self.shared_layout.read_only = read_only;
    }

    #[cfg(unix)]
    fn attach_mirrored_terminal(&mut self, request: AttachRequest) {
        let AttachRequest {
            pane_id,
            terminal_id,
            address,
        } = request;
        let Some((ws_idx, _)) = self.find_pane(pane_id) else {
            return;
        };
        let Some(cwd) = self
            .state
            .terminals
            .get(&terminal_id)
            .map(|t| t.cwd.clone())
        else {
            return;
        };
        let (rows, cols) = self
            .state
            .new_pane_size(crate::ui::NewPanePlacement::Existing {
                ws_idx,
                pane: pane_id,
            });
        let private = self.take_shared_pane_private(&address);
        let mut session_terminal = crate::core_backend::SessionTerminal::mirrored(&address);
        if let Some(private) = &private {
            if let Some(key) = &private.key {
                session_terminal = session_terminal.with_key(key);
            }
            // A pid other than the saved one means core gave the pane a new shell: resume.
            session_terminal = session_terminal.with_saved_pid(private.core_pid);
            if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                crate::persist::restore_pane_private_fields(terminal, private);
            }
        }
        let adopted = crate::terminal::TerminalRuntime::adopt_core_terminal(
            pane_id,
            rows,
            cols,
            cwd,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.pane_host_terminal_appearance(),
            crate::pane::PaneShellConfig::new(&self.state.default_shell, self.state.shell_mode),
            &crate::pane::PaneLaunchEnv::default(),
            &session_terminal,
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        );
        let problem = match adopted {
            Ok(runtime) => {
                if let Some(previous) = self.terminal_runtimes.insert(terminal_id.clone(), runtime)
                {
                    previous.shutdown();
                }
                None
            }
            Err(err) => {
                warn!(address, %err, "cannot attach to a herdr-app terminal");
                if let Some(private) = private {
                    self.shared_layout.private.insert(address.clone(), private);
                }
                Some(format!(
                    "Cannot show herdr-core terminal {address}: {err}\n\nIt stays in herdr-app's layout."
                ))
            }
        };
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.restore_error = problem;
        }
    }

    #[cfg(not(unix))]
    fn attach_mirrored_terminal(&mut self, _request: AttachRequest) {}

    /// A mirrored pane whose program ended stays until herdr-app removes it from its layout.
    /// Returns false for panes of native workspaces.
    pub(crate) fn keep_ended_mirrored_pane(&mut self, pane_id: crate::layout::PaneId) -> bool {
        let Some((ws_idx, pane)) = self.find_pane(pane_id) else {
            return false;
        };
        if !self.state.workspaces[ws_idx].is_mirrored() {
            return false;
        }
        let terminal_id = pane.attached_terminal_id.clone();
        if let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) {
            self.emit_event(EventEnvelope {
                event: EventKind::PaneExited,
                data: EventData::PaneExited {
                    pane_id: public_pane_id,
                    workspace_id: self.public_workspace_id(ws_idx),
                },
            });
        }
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.restore_error =
                Some("This terminal has ended. herdr-app removes it from its layout.".to_owned());
        }
        self.shutdown_terminal_runtime(terminal_id);
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
        true
    }
}

/// Where an API method would change a workspace's structure, and how to name that change.
pub(crate) struct StructuralTarget {
    pub(crate) workspaces: Vec<usize>,
    pub(crate) action: &'static str,
}

impl App {
    fn optional_pane_workspace(&self, pane_id: Option<&str>) -> Option<usize> {
        match pane_id {
            Some(pane_id) => self.parse_pane_id(pane_id).map(|(ws_idx, _)| ws_idx),
            None => self.state.active,
        }
    }

    fn optional_workspace(&self, workspace_id: Option<&str>) -> Option<usize> {
        match workspace_id {
            Some(workspace_id) => self.parse_workspace_id(workspace_id),
            None => self.state.active,
        }
    }

    pub(crate) fn structural_target(
        &self,
        method: &crate::api::schema::Method,
    ) -> Option<StructuralTarget> {
        use crate::api::schema::{Method, PaneMoveDestination, PluginPanePlacement};
        let one = |ws_idx: Option<usize>, action| {
            Some(StructuralTarget {
                workspaces: ws_idx.into_iter().collect(),
                action,
            })
        };
        let tab = |tab_id: &str| self.parse_tab_id(tab_id).map(|(ws_idx, _)| ws_idx);
        let pane = |pane_id: &str| self.parse_pane_id(pane_id).map(|(ws_idx, _)| ws_idx);
        match method {
            Method::WorkspaceRename(params) => one(
                self.parse_workspace_id(&params.workspace_id),
                "rename this workspace",
            ),
            Method::WorkspaceMove(params) => one(
                self.parse_workspace_id(&params.workspace_id),
                "move this workspace",
            ),
            Method::WorkspaceMoveBlock(params) => Some(StructuralTarget {
                workspaces: params
                    .workspace_ids
                    .iter()
                    .filter_map(|id| self.parse_workspace_id(id))
                    .collect(),
                action: "move this workspace",
            }),
            Method::WorkspaceClose(target) => one(
                self.parse_workspace_id(&target.workspace_id),
                "close this workspace",
            ),
            Method::WorktreeRemove(params) => one(
                self.parse_workspace_id(&params.workspace_id),
                "remove this worktree",
            ),
            Method::TabCreate(params) => one(
                self.optional_workspace(params.workspace_id.as_deref()),
                "create a tab here",
            ),
            Method::TabRename(params) => one(tab(&params.tab_id), "rename this tab"),
            Method::TabMove(params) => one(tab(&params.tab_id), "move this tab"),
            Method::TabClose(target) => one(tab(&target.tab_id), "close this tab"),
            Method::PaneSplit(params) => one(
                match (&params.target_pane_id, &params.workspace_id) {
                    (Some(pane_id), _) => pane(pane_id),
                    (None, workspace_id) => self.optional_workspace(workspace_id.as_deref()),
                },
                "split this pane",
            ),
            Method::PaneSwap(params) => Some(StructuralTarget {
                workspaces: [
                    self.optional_pane_workspace(
                        params
                            .source_pane_id
                            .as_deref()
                            .or(params.pane_id.as_deref()),
                    ),
                    params.target_pane_id.as_deref().and_then(pane),
                ]
                .into_iter()
                .flatten()
                .collect(),
                action: "swap panes",
            }),
            Method::PaneMove(params) => Some(StructuralTarget {
                workspaces: [
                    pane(&params.pane_id),
                    match &params.destination {
                        PaneMoveDestination::Tab { tab_id, .. } => tab(tab_id),
                        PaneMoveDestination::NewTab { workspace_id, .. } => {
                            self.optional_workspace(workspace_id.as_deref())
                        }
                        PaneMoveDestination::NewWorkspace { .. } => None,
                    },
                ]
                .into_iter()
                .flatten()
                .collect(),
                action: "move this pane",
            }),
            Method::PaneClose(target) => one(pane(&target.pane_id), "close this pane"),
            Method::PaneRename(params) => one(pane(&params.pane_id), "rename this pane"),
            Method::PaneResize(params) => one(
                self.optional_pane_workspace(params.pane_id.as_deref()),
                "resize this pane",
            ),
            Method::LayoutSetSplitRatio(params) => one(
                match (&params.tab_id, &params.pane_id) {
                    (Some(tab_id), _) => tab(tab_id),
                    (None, pane_id) => self.optional_pane_workspace(pane_id.as_deref()),
                },
                "resize this split",
            ),
            Method::LayoutApply(params) => one(
                match (&params.tab_id, &params.workspace_id) {
                    (Some(tab_id), _) => tab(tab_id),
                    (None, Some(workspace_id)) => self.parse_workspace_id(workspace_id),
                    // Without a target a layout opens a new workspace.
                    (None, None) => None,
                },
                "apply a layout here",
            ),
            Method::PluginPaneOpen(params)
                if params.placement.unwrap_or_default() != PluginPanePlacement::Popup =>
            {
                one(
                    match (&params.target_pane_id, &params.workspace_id) {
                        (Some(pane_id), _) => pane(pane_id),
                        (None, workspace_id) => self.optional_workspace(workspace_id.as_deref()),
                    },
                    "open a plugin pane here",
                )
            }
            _ => None,
        }
    }

    /// The notice for an API call that would change a mirrored workspace's structure.
    pub(crate) fn refuse_mirrored_change(
        &mut self,
        method: &crate::api::schema::Method,
    ) -> Option<String> {
        let target = self.structural_target(method)?;
        target
            .workspaces
            .into_iter()
            .find_map(|ws_idx| self.state.refuse_if_mirrored(ws_idx, target.action))
    }
}
