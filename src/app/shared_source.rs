//! With layout sharing on, herdr-app's document holds every workspace: start-up seeds or
//! reads it, `herdr layout import` adds saved workspaces to it, and new workspaces are
//! written into it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::{json, Value};
use tracing::{info, warn};

use super::App;
use crate::layout::PaneId;
use crate::persist::{SharedLayoutSnapshot, SharedPaneSnapshot, WorkspaceSnapshot};
use crate::shared_layout::source::{self, BuiltSpace, PanePlacement, Startup};
use crate::shared_layout::write::{PaneIdentity, SetError, TerminalSpec};
use crate::shared_layout::{ops, LeafKind, ReservedPane, SharedLayout};

pub(crate) const KEPT_ASIDE_TITLE: &str = "Saved workspaces not shared";

/// Saved workspaces turned into spaces, with the terminals that had to be found or started.
#[derive(Default)]
struct Prepared {
    spaces: Vec<BuiltSpace>,
    /// Indices into the saved list, one per space.
    sources: Vec<usize>,
    /// Terminals started for these spaces, by space id; ended if their space is not written.
    started: HashMap<String, Vec<String>>,
    /// Running terminals taken back: address, key, space and tab, labelled once written.
    kept: Vec<(String, String, String, String)>,
}

impl App {
    /// Whether herdr-app's document holds every workspace.
    pub(crate) fn layout_is_shared(&self) -> bool {
        self.shared_layout.backend.is_some()
    }

    /// Start-up with sharing on: read the document, then seed it, keep saved workspaces aside,
    /// or just show it. A failed read waits for the reader's first document.
    pub(crate) fn start_shared_layout(
        &mut self,
        saved: Vec<WorkspaceSnapshot>,
        saved_active: Option<usize>,
        private: Option<SharedLayoutSnapshot>,
    ) {
        let mut private = private.unwrap_or_default();
        if let Some(stopped) = private.stopped.take() {
            // The record from the stop holds the private data as it was before panes ended.
            let mut layout = stopped.layout.clone();
            layout.active_space = layout.active_space.or(private.active_space.take());
            for (key, space) in std::mem::take(&mut private.spaces) {
                layout.spaces.entry(key).or_insert(space);
            }
            for (key, tab) in std::mem::take(&mut private.tabs) {
                layout.tabs.entry(key).or_insert(tab);
            }
            for (key, pane) in std::mem::take(&mut private.panes) {
                layout.panes.entry(key).or_insert(pane);
            }
            private = layout;
            self.shared_layout.stopped = Some(*stopped);
        }
        self.shared_layout.private = private.panes.clone().into_iter().collect();
        let mut view = private;
        if let Some(space) = saved_active
            .and_then(|index| saved.get(index))
            .and_then(|ws| ws.id.clone())
        {
            // A seeded workspace that was active stays active; set once its space id is known.
            view.active_space.get_or_insert(format!("#source:{space}"));
        }
        self.shared_layout.view = Some(view);
        let read = match self.shared_layout.backend.as_mut() {
            Some(backend) => backend.get(),
            None => return,
        };
        match read {
            Ok((value, version)) => self.decide_shared_startup(saved, value, version),
            Err(err) => {
                warn!(%err, "cannot read herdr-app's layout at start; deciding on the first read");
                self.shared_layout.startup_saved = Some(saved);
            }
        }
    }

    /// Seeds, keeps aside or just applies, then applies the saved view once.
    pub(crate) fn decide_shared_startup(
        &mut self,
        mut saved: Vec<WorkspaceSnapshot>,
        value: Value,
        version: u64,
    ) {
        // Ids generated for the document's spaces must not take a saved workspace's id.
        let saved_view_ids = self
            .shared_layout
            .view
            .iter()
            .flat_map(|view| view.spaces.values())
            .filter_map(|space| space.workspace_id.clone())
            .collect::<Vec<_>>();
        crate::workspace::reserve_workspace_id_values(
            saved
                .iter()
                .filter_map(|ws| ws.id.as_deref())
                .chain(saved_view_ids.iter().map(String::as_str)),
        );
        for ws in &mut saved {
            // A workspace saved without an id gets one, so its import is recorded.
            ws.id
                .get_or_insert_with(crate::workspace::generate_workspace_id);
        }
        let (value, version) = match self.shared_layout.stopped.clone() {
            Some(stopped) => self.revive_stopped_layout(&stopped, value, version),
            None => self.close_dead_shared_panes(value, version),
        };
        let layout = SharedLayout::decode(value.clone(), version);
        let readable =
            layout.index.is_ok() && crate::shared_layout::validate::validate(&value).is_ok();
        match source::startup(&value, version, readable, &saved) {
            Startup::Seed(indices) => {
                info!(
                    workspaces = indices.len(),
                    "seeding herdr-app's empty layout"
                );
                self.seed_shared_layout(&saved, &indices, value, version);
            }
            Startup::KeepAside(indices) => {
                self.reserve_saved_view(&layout);
                self.apply_shared_layout(layout, false);
                self.keep_aside(&saved, &indices);
            }
            Startup::Plain => {
                self.reserve_saved_view(&layout);
                self.apply_shared_layout(layout, false);
            }
        }
        self.shared_layout.reserved = Default::default();
        crate::workspace::reserve_workspace_ids(&self.state.workspaces);
        self.apply_saved_view();
        self.show_revive_failure();
        if std::mem::take(&mut self.shared_layout.revived) {
            // The record of the stop is cleared on disk before anything else can happen.
            self.save_session_now();
        } else {
            self.schedule_session_save();
        }
    }

    fn keep_aside(&mut self, saved: &[WorkspaceSnapshot], indices: &[usize]) {
        let aside: Vec<WorkspaceSnapshot> = indices
            .iter()
            .filter_map(|index| saved.get(*index).cloned())
            .collect();
        if aside.is_empty() {
            return;
        }
        let context = format!(
            "{} saved workspace{} not in herdr-app's layout; `herdr layout import` adds {}",
            aside.len(),
            if aside.len() == 1 { " is" } else { "s are" },
            if aside.len() == 1 { "it" } else { "them" },
        );
        warn!(workspaces = aside.len(), "{context}");
        self.state.toast = Some(super::state::ToastNotification {
            kind: super::ToastKind::NeedsAttention,
            title: KEPT_ASIDE_TITLE.to_owned(),
            context,
            position: None,
            target: None,
        });
        self.shared_layout.pending_import.extend(aside);
    }

    /// Writes the saved workspaces at `indices` as the document's spaces. If another writer
    /// got there first, its document wins and the workspaces wait for an import.
    fn seed_shared_layout(
        &mut self,
        saved: &[WorkspaceSnapshot],
        indices: &[usize],
        current: Value,
        version: u64,
    ) {
        let prepared = self.prepare_saved_spaces(saved, indices);
        let mut doc = if current.is_object() {
            current.clone()
        } else {
            json!({})
        };
        doc["spaces"] = Value::Array(
            prepared
                .spaces
                .iter()
                .map(|space| space.value.clone())
                .collect(),
        );
        let written = match crate::shared_layout::validate::validate(&doc) {
            Ok(()) => match self.shared_layout.backend.as_mut() {
                Some(backend) => backend.set(&doc, version),
                None => Err(SetError::Failed("layout sharing is off".into())),
            },
            Err(reason) => Err(SetError::Failed(reason)),
        };
        match written {
            Ok(new_version) => {
                self.place_kept_terminals(&prepared, None);
                self.note_seeded_view(&prepared);
                self.apply_shared_layout(SharedLayout::decode(doc, new_version), false);
            }
            Err(err) => {
                warn!(?err, "herdr-app's layout changed while seeding it; it wins");
                self.discard_prepared(&prepared, &HashSet::new());
                let (value, version) = match self.shared_layout.backend.as_mut() {
                    Some(backend) => backend.get().unwrap_or((current, version)),
                    None => (current, version),
                };
                let layout = SharedLayout::decode(value, version);
                self.reserve_saved_view(&layout);
                self.apply_shared_layout(layout, false);
                let aside: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|index| saved[*index].shared_space.is_none())
                    .collect();
                self.keep_aside(saved, &aside);
            }
        }
    }

    /// Builds spaces from saved workspaces: a pane whose kept terminal still runs takes it
    /// back by its `herdr.terminal` key; any other pane gets a fresh shell first. Identities and
    /// private data for the new panes are recorded for the write that follows.
    fn prepare_saved_spaces(&mut self, saved: &[WorkspaceSnapshot], indices: &[usize]) -> Prepared {
        let mut prepared = Prepared::default();
        let Some(mut backend) = self.shared_layout.backend.take() else {
            return prepared;
        };
        let wants_live = indices.iter().any(|index| {
            saved[*index]
                .tabs
                .iter()
                .flat_map(|tab| tab.panes.values())
                .any(|pane| pane.core_terminal.is_some())
        });
        let live = if wants_live {
            backend.live_terminals().unwrap_or_else(|err| {
                warn!(%err, "cannot list herdr-core terminals; saved panes get new shells");
                HashMap::new()
            })
        } else {
            HashMap::new()
        };
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let default_shell = self.state.default_shell.clone();
        let shell_mode = self.state.shell_mode;
        let mut used_ids: HashSet<String> = self
            .state
            .workspaces
            .iter()
            .map(|ws| ws.id.clone())
            .collect();
        let mut claimed = HashSet::new();
        for &index in indices {
            let ws = &saved[index];
            let workspace_id = ws
                .id
                .clone()
                .filter(|id| !used_ids.contains(id))
                .unwrap_or_else(crate::workspace::generate_workspace_id);
            used_ids.insert(workspace_id.clone());
            let mut next_number = ws
                .public_pane_numbers
                .values()
                .map(|number| number + 1)
                .max()
                .unwrap_or(1)
                .max(ws.next_public_pane_number);
            let mut started = Vec::new();
            let mut kept = Vec::new();
            let mut private = Vec::new();
            let mut place = |placement: PanePlacement<'_>| -> Option<String> {
                let pane = placement.saved;
                let mut entry = SharedPaneSnapshot {
                    agent_name: pane.agent_name.clone(),
                    managed_agent_kind: pane.managed_agent_kind.clone(),
                    agent_session: pane.agent_session.clone(),
                    agent_resume: pane.agent_resume.clone(),
                    launch_argv: pane.launch_argv.clone(),
                    ..SharedPaneSnapshot::default()
                };
                let live_terminal = pane
                    .core_terminal
                    .as_deref()
                    .filter(|key| !claimed.contains(*key))
                    .and_then(|key| Some((key, live.get(key)?)));
                if let Some((key, terminal)) = live_terminal {
                    claimed.insert(key.to_owned());
                    kept.push((
                        terminal.address.clone(),
                        key.to_owned(),
                        placement.space.to_owned(),
                        placement.tab.to_owned(),
                    ));
                    entry.key = Some(key.to_owned());
                    entry.core_pid = pane.core_pid;
                    private.push((terminal.address.clone(), entry));
                    return Some(terminal.address.clone());
                }
                let number = placement.pane_number.unwrap_or_else(|| {
                    let number = next_number;
                    next_number += 1;
                    number
                });
                let cwd = Some(pane.cwd.clone())
                    .filter(|cwd| cwd.is_dir())
                    .unwrap_or_else(home_dir);
                let key = ops::fresh_id("hk_");
                let spec = TerminalSpec {
                    identity: PaneIdentity {
                        tab_id: crate::workspace::public_tab_id_for_number(
                            &workspace_id,
                            placement.tab_number,
                        ),
                        pane_id: crate::workspace::public_pane_id_for_number(&workspace_id, number),
                        workspace_id: workspace_id.clone(),
                    },
                    cwd,
                    env: Vec::new(),
                    rows,
                    cols,
                    space: placement.space.to_owned(),
                    tab: placement.tab.to_owned(),
                    default_shell: default_shell.clone(),
                    shell_mode,
                    key: key.clone(),
                };
                match backend.run_terminal(&spec) {
                    Ok(address) => {
                        started.push(address.clone());
                        entry.key = Some(key);
                        entry.number = Some(number);
                        // A new shell where an agent ran: its resume plan, if any, runs once.
                        entry.core_pid = Some(0);
                        private.push((address.clone(), entry));
                        Some(address)
                    }
                    Err(err) => {
                        warn!(%err, "cannot start a shell for a saved pane");
                        None
                    }
                }
            };
            let Some(mut built) = source::build_space(ws, &mut place) else {
                continue;
            };
            built.workspace_id = Some(workspace_id.clone());
            built.view.workspace_id = Some(workspace_id.clone());
            let reserved = &mut self.shared_layout.reserved;
            reserved.spaces.insert(built.id.clone(), workspace_id);
            for (tab, view) in &built.tabs {
                if let Some(number) = view.number {
                    reserved.tabs.insert(tab.clone(), number);
                }
            }
            for pane in &built.panes {
                let entry = private.iter().find(|(address, _)| *address == pane.address);
                let number = pane
                    .number
                    .or_else(|| entry.and_then(|(_, entry)| entry.number));
                reserved.panes.insert(
                    pane.node.clone(),
                    ReservedPane {
                        pane_id: PaneId::alloc(),
                        number,
                        terminal_id: None,
                    },
                );
            }
            for (address, entry) in private {
                self.shared_layout.private.insert(address, entry);
            }
            prepared.started.insert(built.id.clone(), started);
            prepared.kept.extend(kept);
            prepared.sources.push(index);
            prepared.spaces.push(built);
        }
        self.shared_layout.backend = Some(backend);
        prepared
    }

    /// Labels the terminals taken back for the spaces now written (all when `written` is None).
    fn place_kept_terminals(&mut self, prepared: &Prepared, written: Option<&HashSet<String>>) {
        let Some(backend) = self.shared_layout.backend.as_mut() else {
            return;
        };
        for (address, key, space, tab) in &prepared.kept {
            if written.is_none_or(|written| written.contains(space)) {
                backend.place_terminal(address, key, space, tab);
            }
        }
    }

    /// Ends the shells started for spaces that were not written and forgets their data.
    fn discard_prepared(&mut self, prepared: &Prepared, written: &HashSet<String>) {
        for space in &prepared.spaces {
            if written.contains(&space.id) {
                continue;
            }
            for pane in &space.panes {
                self.shared_layout.private.remove(&pane.address);
            }
            if let (Some(started), Some(backend)) = (
                prepared.started.get(&space.id),
                self.shared_layout.backend.as_mut(),
            ) {
                for address in started {
                    backend.kill_terminal(address);
                }
            }
        }
    }

    /// Records the seeded spaces' tabs, focus and zoom as the view to apply.
    fn note_seeded_view(&mut self, prepared: &Prepared) {
        let view = self.shared_layout.view.get_or_insert_with(Default::default);
        for space in &prepared.spaces {
            view.spaces.insert(space.id.clone(), space.view.clone());
            for (tab, tab_view) in &space.tabs {
                view.tabs.insert(tab.clone(), tab_view.clone());
            }
            if let Some(source) = space.value[source::SPACE_FIELD]["source"].as_str() {
                if view.active_space.as_deref() == Some(&format!("#source:{source}")) {
                    view.active_space = Some(space.id.clone());
                }
            }
        }
    }

    /// Promises the saved workspace ids and public numbers to the spaces, tabs and panes
    /// the first apply creates.
    fn reserve_saved_view(&mut self, layout: &SharedLayout) {
        let (Some(view), Ok(spaces)) = (self.shared_layout.view.as_ref(), layout.index.as_ref())
        else {
            return;
        };
        let mut used: HashSet<String> = self
            .state
            .workspaces
            .iter()
            .map(|ws| ws.id.clone())
            .collect();
        let reserved = &mut self.shared_layout.reserved;
        for space in spaces {
            if let Some(id) = view
                .spaces
                .get(&space.key)
                .and_then(|saved| saved.workspace_id.clone())
                .filter(|id| used.insert(id.clone()))
            {
                reserved.spaces.insert(space.key.clone(), id);
            }
            for tab in &space.tabs {
                if let Some(number) = view.tabs.get(&tab.key).and_then(|saved| saved.number) {
                    reserved.tabs.insert(tab.key.clone(), number);
                }
                for leaf in tab.root.leaves() {
                    let LeafKind::Terminal { address } = &leaf.kind else {
                        continue;
                    };
                    if let Some(number) = view.panes.get(address).and_then(|pane| pane.number) {
                        reserved.panes.insert(
                            leaf.key.clone(),
                            ReservedPane {
                                pane_id: PaneId::alloc(),
                                number: Some(number),
                                terminal_id: None,
                            },
                        );
                    }
                }
            }
        }
    }

    /// Puts back the saved active space, each space's active tab, and focus and zoom per tab.
    fn apply_saved_view(&mut self) {
        let Some(view) = self.shared_layout.view.take() else {
            return;
        };
        for ws in &mut self.state.workspaces {
            let Some(mirror) = ws.mirror.as_ref() else {
                continue;
            };
            if let Some(tab_idx) = view
                .spaces
                .get(&mirror.key)
                .and_then(|space| space.active_tab.as_ref())
                .and_then(|key| mirror.tabs.iter().position(|tab| &tab.key == key))
            {
                ws.active_tab = tab_idx;
            }
            for (tab, mirror_tab) in ws.tabs.iter_mut().zip(&mirror.tabs) {
                let Some(saved) = view.tabs.get(&mirror_tab.key) else {
                    continue;
                };
                if let Some(pane) = saved
                    .focus
                    .as_ref()
                    .and_then(|key| mirror_tab.panes.iter().find(|pane| &pane.key == key))
                {
                    tab.layout.focus_pane(pane.pane_id);
                }
                tab.zoomed = saved.zoomed && tab.panes.len() > 1;
            }
        }
        if let Some(ws_idx) = view.active_space.as_ref().and_then(|key| {
            self.state
                .workspaces
                .iter()
                .position(|ws| ws.mirror.as_ref().is_some_and(|mirror| &mirror.key == key))
        }) {
            self.state.switch_workspace(ws_idx);
        }
    }

    /// `herdr layout import`: adds the saved workspaces kept aside at start-up as new spaces,
    /// each once. Returns the workspaces added.
    pub(crate) fn import_saved_workspaces(&mut self) -> Result<Vec<usize>, (String, String)> {
        if !self.layout_is_shared() {
            return Err((
                "layout_sharing_off".into(),
                "layout import needs `[core] share_layout = true` on the core backend".into(),
            ));
        }
        if let Some(reason) = self.shared_layout.read_only.clone() {
            return Err(("mirrored_layout".into(), format!("cannot import: {reason}")));
        }
        let present = self
            .shared_layout
            .applied
            .as_ref()
            .map(source::imported_sources)
            .unwrap_or_default();
        let pending = std::mem::take(&mut self.shared_layout.pending_import);
        let (done, pending): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|ws| ws.id.as_ref().is_some_and(|id| present.contains(id)));
        if !done.is_empty() {
            info!(workspaces = done.len(), "saved workspaces already imported");
        }
        if pending.is_empty() {
            self.schedule_session_save();
            return Ok(Vec::new());
        }
        let indices: Vec<usize> = (0..pending.len()).collect();
        let prepared = self.prepare_saved_spaces(&pending, &indices);
        let intent = ops::Intent::AppendSpaces {
            spaces: prepared
                .spaces
                .iter()
                .map(|space| space.value.clone())
                .collect(),
        };
        for space in &prepared.spaces {
            if let Some(id) = &space.workspace_id {
                self.shared_layout.announced_by_caller.insert(id.clone());
            }
        }
        let result = self.write_shared(vec![intent]);
        self.shared_layout.announced_by_caller.clear();
        let written: HashSet<String> = match &result {
            Ok(written) => prepared
                .spaces
                .iter()
                .filter(|space| ops::find_space_value(&written.value, &space.id).is_some())
                .map(|space| space.id.clone())
                .collect(),
            Err(_) => HashSet::new(),
        };
        self.discard_prepared(&prepared, &written);
        self.place_kept_terminals(&prepared, Some(&written));
        let imported_sources: HashSet<usize> = prepared
            .spaces
            .iter()
            .zip(&prepared.sources)
            .filter(|(space, _)| written.contains(&space.id))
            .map(|(_, index)| *index)
            .collect();
        let now_present = self
            .shared_layout
            .applied
            .as_ref()
            .map(source::imported_sources)
            .unwrap_or_default();
        // A workspace that could not be written (no pane could start) stays for a later import.
        self.shared_layout.pending_import = pending
            .into_iter()
            .enumerate()
            .filter(|(index, ws)| {
                !imported_sources.contains(index)
                    && !ws.id.as_ref().is_some_and(|id| now_present.contains(id))
            })
            .map(|(_, ws)| ws)
            .collect();
        self.schedule_session_save();
        if let Err(err) = result {
            return Err(("layout_import_failed".into(), err.to_string()));
        }
        let mut added = Vec::new();
        for space in prepared
            .spaces
            .iter()
            .filter(|space| written.contains(&space.id))
        {
            if let Some(ws_idx) = self
                .state
                .workspaces
                .iter()
                .position(|ws| ws.mirror.as_ref().is_some_and(|m| m.key == space.id))
            {
                self.emit_workspace_open_events(ws_idx);
                added.push(ws_idx);
            }
        }
        info!(
            added = added.len(),
            "imported saved workspaces into herdr-app's layout"
        );
        Ok(added)
    }

    /// A new workspace with sharing on: its shell starts first, then a space with one tab and
    /// one block is written in one write. Returns the workspace's index.
    pub(crate) fn create_shared_workspace(
        &mut self,
        cwd: PathBuf,
        focus: bool,
        env: Vec<(String, String)>,
        name: Option<String>,
    ) -> std::io::Result<usize> {
        if let Some(reason) = self.shared_layout.read_only.clone() {
            return Err(std::io::Error::other(format!(
                "cannot create a workspace: {reason}"
            )));
        }
        let space = ops::fresh_id("sp");
        let tab = ops::fresh_id("tb");
        let pane = ops::fresh_id("p");
        let workspace_id = crate::workspace::generate_workspace_id();
        let reserved = &mut self.shared_layout.reserved;
        reserved.spaces.insert(space.clone(), workspace_id.clone());
        reserved.tabs.insert(tab.clone(), 1);
        reserved.panes.insert(
            pane.clone(),
            ReservedPane {
                pane_id: PaneId::alloc(),
                number: Some(1),
                terminal_id: None,
            },
        );
        let identity = PaneIdentity {
            tab_id: crate::workspace::public_tab_id_for_number(&workspace_id, 1),
            pane_id: crate::workspace::public_pane_id_for_number(&workspace_id, 1),
            workspace_id: workspace_id.clone(),
        };
        let size = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let spec = self.terminal_spec(cwd.clone(), env, size, &space, &tab, identity);
        let address = match self.run_shared_terminal(&spec) {
            Ok(address) => address,
            Err(err) => {
                self.shared_layout.reserved = Default::default();
                return Err(std::io::Error::other(err));
            }
        };
        self.shared_layout
            .announced_by_caller
            .insert(workspace_id.clone());
        let placed = self.write_placing(ops::Intent::NewSpace {
            space: space.clone(),
            name: name.unwrap_or_default(),
            folder: cwd.display().to_string(),
            tab,
            pane,
            address,
        });
        self.shared_layout.announced_by_caller.remove(&workspace_id);
        placed.map_err(std::io::Error::other)?;
        let idx = self
            .state
            .workspaces
            .iter()
            .position(|ws| ws.mirror.as_ref().is_some_and(|m| m.key == space))
            .ok_or_else(|| std::io::Error::other("the new space left herdr-app's layout"))?;
        crate::logging::workspace_created(
            &self.state.workspaces[idx].id,
            self.state.workspaces[idx].tabs[0].root_pane.raw(),
        );
        if focus || self.state.active.is_none() {
            self.state.switch_workspace(idx);
            self.state.mode = super::Mode::Terminal;
        }
        self.schedule_session_save();
        Ok(idx)
    }

    /// Names a workspace; a shared one is renamed in the document.
    pub(crate) fn set_workspace_label(&mut self, ws_idx: usize, label: String) {
        let space = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| Some(ws.mirror.as_ref()?.key.clone()));
        match space {
            Some(space) if self.layout_is_shared() => {
                let _ = self.write_shared(vec![ops::Intent::RenameSpace { space, name: label }]);
            }
            _ => {
                if let Some(ws) = self.state.workspaces.get_mut(ws_idx) {
                    ws.set_custom_name(label);
                    crate::logging::workspace_renamed(&ws.id);
                }
            }
        }
    }

    /// Writes a shared workspace's worktree grouping into its space.
    pub(crate) fn write_space_worktree(&mut self, ws_idx: usize) {
        if !self.layout_is_shared() {
            return;
        }
        let Some(ws) = self.state.workspaces.get(ws_idx) else {
            return;
        };
        let Some(space) = ws.mirror.as_ref().map(|mirror| mirror.key.clone()) else {
            return;
        };
        let worktree = ws.worktree_space.clone();
        let _ = self.write_shared(vec![ops::Intent::SetSpaceWorktree { space, worktree }]);
    }

    /// The private data saved for the pane on `address`, to put on it as it is attached.
    pub(crate) fn take_shared_pane_private(&mut self, address: &str) -> Option<SharedPaneSnapshot> {
        self.shared_layout.private.remove(address)
    }

    /// The private side of the shared layout for session.json, including data for panes
    /// not attached yet.
    pub(crate) fn capture_shared_private(
        &self,
        captured: &[WorkspaceSnapshot],
    ) -> SharedLayoutSnapshot {
        let mut shared = crate::persist::capture_shared(
            &self.state.workspaces,
            captured,
            &self.terminal_runtimes,
            self.state.active,
        );
        let in_document: HashSet<String> = self
            .shared_layout
            .applied
            .as_ref()
            .map(|doc| ops::all_terminals(doc).into_iter().collect())
            .unwrap_or_default();
        for (address, pane) in &self.shared_layout.private {
            if in_document.contains(address) {
                shared
                    .panes
                    .entry(address.clone())
                    .or_insert_with(|| pane.clone());
            }
        }
        shared.stopped = self.shared_layout.stopped.clone().map(Box::new);
        shared
    }
}

pub(super) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::*;
    use crate::app::session::SessionSaveJobView;
    use crate::config::Config;
    use crate::persist::{LayoutSnapshot, PaneSnapshot, TabSnapshot};
    use crate::shared_layout::write::fake::FakeStore;
    use crate::shared_layout::write::{DocStore, LiveTerminal, SharedBackend};

    #[derive(Default)]
    pub(crate) struct Shared {
        pub(crate) store: FakeStore,
        pub(crate) runs: Vec<TerminalSpec>,
        pub(crate) killed: Vec<String>,
        pub(crate) placed: Vec<(String, String, String)>,
        pub(crate) live: HashMap<String, LiveTerminal>,
        /// Addresses of running terminals; None makes listing them fail.
        pub(crate) alive: Option<std::collections::HashSet<String>>,
        pub(crate) next: usize,
    }

    #[derive(Clone, Default)]
    pub(crate) struct FakeBackend(pub(crate) Arc<Mutex<Shared>>);

    impl FakeBackend {
        pub(crate) fn with(value: Value, version: u64) -> Self {
            let backend = Self::default();
            {
                let mut shared = backend.0.lock().unwrap();
                shared.store = FakeStore::new(value);
                shared.store.version = version;
            }
            backend
        }

        pub(crate) fn doc(&self) -> (Value, u64, usize) {
            let shared = self.0.lock().unwrap();
            (
                shared.store.value.clone(),
                shared.store.version,
                shared.store.sets,
            )
        }
    }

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

        fn live_terminals(&mut self) -> Result<HashMap<String, LiveTerminal>, String> {
            Ok(self.0.lock().unwrap().live.clone())
        }

        fn live_addresses(&mut self) -> Result<std::collections::HashSet<String>, String> {
            self.0
                .lock()
                .unwrap()
                .alive
                .clone()
                .ok_or_else(|| "core is down".to_owned())
        }

        fn place_terminal(&mut self, address: &str, key: &str, space: &str, _tab: &str) {
            self.0.lock().unwrap().placed.push((
                address.to_owned(),
                key.to_owned(),
                space.to_owned(),
            ));
        }
    }

    pub(crate) fn app(backend: &FakeBackend) -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.shared_layout.backend = Some(Box::new(backend.clone()));
        app
    }

    fn pane(key: Option<&str>) -> PaneSnapshot {
        PaneSnapshot {
            cwd: std::env::temp_dir(),
            label: None,
            agent_name: None,
            managed_agent_kind: None,
            agent_session: key.map(|_| crate::persist::PaneAgentSessionSnapshot {
                source: "herdr:opencode".into(),
                agent: "opencode".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: "opencode-session".into(),
            }),
            agent_resume: None,
            launch_argv: None,
            core_terminal: key.map(str::to_owned),
            core_pid: key.map(|_| 777),
        }
    }

    /// Two panes side by side; the first ran in the kept terminal `key`, if given.
    fn saved(id: &str, key: Option<&str>, shared_space: Option<&str>) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            id: Some(id.into()),
            custom_name: Some(format!("ws-{id}")),
            identity_cwd: std::env::temp_dir(),
            worktree_space: None,
            public_pane_numbers: HashMap::from([(1, 1), (2, 4)]),
            next_public_pane_number: 5,
            public_tab_numbers: vec![2],
            next_public_tab_number: 3,
            tabs: vec![TabSnapshot {
                custom_name: None,
                layout: LayoutSnapshot::Split {
                    direction: crate::persist::DirectionSnapshot::Horizontal,
                    ratio: 0.5,
                    first: Box::new(LayoutSnapshot::Pane(1)),
                    second: Box::new(LayoutSnapshot::Pane(2)),
                },
                panes: HashMap::from([(1, pane(key)), (2, pane(None))]),
                zoomed: false,
                focused: Some(2),
                root_pane: Some(1),
            }],
            active_tab: 0,
            shared_space: shared_space.map(str::to_owned),
        }
    }

    fn one_space() -> Value {
        json!({"spaces": [{"id": "theirs", "name": "app", "folder": "/tmp", "tabs": [
            {"id": "tb1", "name": "", "root": {"id": "tb1", "type": "row", "children": [
                {"id": "pa", "type": "block", "content": {"terminal": "t1"}}]}}]}]})
    }

    fn call(app: &mut App, method: &str, params: Value) -> Value {
        let request =
            serde_json::from_value(json!({"id": "t", "method": method, "params": params})).unwrap();
        serde_json::from_str(&app.handle_api_request(request)).unwrap()
    }

    #[tokio::test]
    async fn an_empty_document_is_seeded_taking_back_kept_terminals() {
        let backend = FakeBackend::with(Value::Null, 0);
        backend.0.lock().unwrap().live.insert(
            "hk_kept".into(),
            LiveTerminal {
                address: "t50".into(),
                pid: Some(777),
            },
        );
        let mut app = app(&backend);
        app.start_shared_layout(vec![saved("w9", Some("hk_kept"), None)], Some(0), None);

        let (doc, version, sets) = backend.doc();
        assert_eq!((version, sets), (1, 1), "one write at version 0");
        let space = &doc["spaces"][0];
        assert_eq!(space["name"], "ws-w9");
        assert_eq!(space[source::SPACE_FIELD]["source"], "w9");
        let blocks = space["tabs"][0]["root"]["children"].as_array().unwrap();
        assert_eq!(blocks[0]["content"]["terminal"], "t50", "the kept terminal");
        assert_eq!(blocks[1]["content"]["terminal"], "t101", "a fresh shell");
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.runs.len(), 1);
        assert_eq!(shared.runs[0].identity.workspace_id, "w9");
        assert_eq!(shared.runs[0].identity.pane_id, "w9:p4");
        assert_eq!(
            shared.placed,
            vec![(
                "t50".into(),
                "hk_kept".into(),
                space["id"].as_str().unwrap().into()
            )]
        );
        drop(shared);

        assert_eq!(app.state.workspaces.len(), 1);
        let ws = &app.state.workspaces[0];
        assert!(ws.is_mirrored());
        assert_eq!(ws.id, "w9", "the saved workspace id is kept");
        assert_eq!(ws.tabs[0].number, 2);
        assert_eq!(app.state.active, Some(0));
        let focused = ws.tabs[0].layout.focused();
        assert_eq!(
            ws.public_pane_numbers.get(&focused),
            Some(&4),
            "saved focus"
        );
        // The kept pane's agent session reference is back on its terminal.
        let kept = ws.tabs[0].layout.pane_ids()[0];
        let terminal = &app.state.terminals[ws.tabs[0].terminal_id(kept).unwrap()];
        assert_eq!(
            terminal
                .persisted_agent_session
                .as_ref()
                .map(|session| session.session_ref.value.as_str()),
            Some("opencode-session")
        );
        assert!(app.shared_layout.pending_import.is_empty());
    }

    #[tokio::test]
    async fn a_lost_seeding_race_keeps_the_stored_document_and_sets_the_workspace_aside() {
        let backend = FakeBackend::with(Value::Null, 0);
        {
            let mut shared = backend.0.lock().unwrap();
            shared.store.conflicts = 1;
            shared.store.foreign = Some(Box::new(|value: &mut Value| *value = one_space()));
        }
        let mut app = app(&backend);
        app.start_shared_layout(vec![saved("w9", None, None)], None, None);

        let (doc, _, _) = backend.doc();
        assert_eq!(doc, one_space(), "the other writer's document wins");
        let shared = backend.0.lock().unwrap();
        let started: Vec<String> = (1..=shared.runs.len())
            .map(|n| format!("t{}", 100 + n))
            .collect();
        assert_eq!(shared.killed, started, "the shells started for seeding end");
        drop(shared);
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.workspaces[0].mirror.as_ref().unwrap().key,
            "theirs"
        );
        assert_eq!(app.shared_layout.pending_import.len(), 1);
        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.title.as_str()),
            Some(KEPT_ASIDE_TITLE)
        );
    }

    #[tokio::test]
    async fn saved_workspaces_beside_a_full_document_wait_for_one_import() {
        let backend = FakeBackend::with(one_space(), 3);
        let mut app = app(&backend);
        let saved_list = vec![
            saved("w1", None, None),
            // The copy of a shared space saved for when sharing is off: never imported.
            saved("w2", None, Some("gone-space")),
        ];
        app.start_shared_layout(saved_list, None, None);
        let (_, version, sets) = backend.doc();
        assert_eq!((version, sets), (3, 0), "nothing is written at start");
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.title.as_str()),
            Some(KEPT_ASIDE_TITLE)
        );
        assert_eq!(app.shared_layout.pending_import.len(), 1);
        // Saved again, the workspace waiting for import stays in session.json as it was.
        let SessionSaveJobView::Save(snapshot) = app.saved_view() else {
            panic!("expected a save");
        };
        assert_eq!(snapshot.workspaces.len(), 2);
        assert_eq!(
            snapshot.workspaces[0].shared_space.as_deref(),
            Some("theirs")
        );
        assert_eq!(snapshot.workspaces[1], saved("w1", None, None));

        let response = call(&mut app, "layout.import", json!({}));
        let added = response["result"]["workspaces"].as_array().unwrap();
        assert_eq!(added.len(), 1, "{response}");
        assert_eq!(added[0]["label"], "ws-w1");
        assert_eq!(added[0]["workspace_id"], "w1");
        let (doc, _, sets) = backend.doc();
        assert_eq!(sets, 1);
        assert_eq!(doc["spaces"].as_array().unwrap().len(), 2);
        assert_eq!(doc["spaces"][0]["id"], "theirs");
        assert_eq!(app.state.workspaces.len(), 2);
        assert!(app.shared_layout.pending_import.is_empty());

        let again = call(&mut app, "layout.import", json!({}));
        assert_eq!(again["result"]["workspaces"], json!([]), "{again}");
        assert_eq!(backend.doc().2, 1, "a second import writes nothing");
        // Even if the same workspace were set aside again, the document already holds it.
        app.shared_layout
            .pending_import
            .push(saved("w1", None, None));
        let third = call(&mut app, "layout.import", json!({}));
        assert_eq!(third["result"]["workspaces"], json!([]), "{third}");
        assert_eq!(backend.doc().2, 1);
        assert!(app.shared_layout.pending_import.is_empty());
    }

    #[tokio::test]
    async fn import_is_refused_when_sharing_is_off() {
        let backend = FakeBackend::default();
        let mut app = app(&backend);
        app.shared_layout.backend = None;
        let response = call(&mut app, "layout.import", json!({}));
        assert_eq!(response["error"]["code"], "layout_sharing_off");
    }

    #[tokio::test]
    async fn workspace_create_writes_a_space_with_one_tab_and_one_block() {
        let backend = FakeBackend::with(one_space(), 1);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, None);
        let cwd = std::env::temp_dir().display().to_string();
        let response = call(
            &mut app,
            "workspace.create",
            json!({"cwd": cwd, "label": "made here", "focus": true}),
        );
        assert!(response.get("error").is_none(), "{response}");
        let workspace = &response["result"]["workspace"];
        assert_eq!(workspace["label"], "made here");
        assert_eq!(workspace["mirrored"], true);
        let (doc, _, _) = backend.doc();
        let spaces = doc["spaces"].as_array().unwrap();
        assert_eq!(spaces.len(), 2);
        let space = &spaces[1];
        assert_eq!(space["name"], "made here");
        assert_eq!(space["folder"], cwd);
        let tabs = space["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(
            tabs[0]["root"]["children"][0]["content"]["terminal"],
            "t101"
        );
        let shared = backend.0.lock().unwrap();
        assert_eq!(
            shared.runs[0].identity.workspace_id,
            workspace["workspace_id"]
        );
        assert_eq!(shared.runs[0].space, space["id"].as_str().unwrap());
        drop(shared);
        assert_eq!(app.state.workspaces.len(), 2);
        assert_eq!(app.state.active, Some(1));
    }

    #[tokio::test]
    async fn a_worktree_grouping_is_kept_in_the_space() {
        let backend = FakeBackend::with(one_space(), 1);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, None);
        let membership = crate::workspace::WorktreeSpaceMembership {
            key: "repo".into(),
            label: "repo".into(),
            repo_root: PathBuf::from("/src/repo"),
            checkout_path: PathBuf::from("/src/repo-wt"),
            is_linked_worktree: true,
        };
        app.set_worktree_membership(0, membership.clone(), false);
        let (doc, _, _) = backend.doc();
        assert_eq!(
            doc["spaces"][0][source::SPACE_FIELD]["worktree"]["key"],
            "repo"
        );
        // herdr-app rewrites the document; the space field stays and so does the grouping.
        let mut rewritten = doc.clone();
        rewritten["spaces"][0]["tabs"][0]["root"]["children"][0]
            .as_object_mut()
            .unwrap()
            .insert("dropped".into(), json!(1));
        app.apply_shared_layout(SharedLayout::decode(rewritten, 9), false);
        assert_eq!(app.state.workspaces[0].worktree_space, Some(membership));
    }
}
