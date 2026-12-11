//! Applies a decoded `herdr-app` document to the mirrored workspaces of an `AppState`.
//!
//! Spaces, tabs and panes are matched by document key. A pane keeps its id and terminal while
//! its key and kind stay the same; anything that leaves the document is detached, never killed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use ratatui::layout::Direction;
use tokio::sync::{mpsc, Notify};

use super::doc::{LeafKind, SpaceView, TabView, Tree};
use super::{MirrorPane, MirrorSpace, MirrorTab};
use crate::app::AppState;
use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::PaneState;
use crate::render_signal::RenderSignal;
use crate::terminal::{TerminalId, TerminalState};
use crate::workspace::{Tab, Workspace};

/// What a new tab needs from the app.
#[derive(Clone)]
pub(crate) struct MirrorHooks {
    pub events: mpsc::Sender<AppEvent>,
    pub render_notify: Arc<Notify>,
    pub render_dirty: Arc<RenderSignal>,
}

/// A terminal pane to attach to its core terminal by address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachRequest {
    pub pane_id: PaneId,
    pub terminal_id: TerminalId,
    pub address: String,
}

#[derive(Debug, Default)]
pub(crate) struct ReconcileOutcome {
    pub attach: Vec<AttachRequest>,
    /// Ids of workspaces created for new spaces.
    pub created: Vec<String>,
    /// Ids of workspaces whose space left the document.
    pub removed: Vec<String>,
}

fn folder_path(folder: &str) -> PathBuf {
    if folder.is_empty() {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    } else {
        PathBuf::from(folder)
    }
}

fn new_workspace(key: &str, cwd: PathBuf) -> Workspace {
    Workspace {
        id: crate::workspace::generate_workspace_id(),
        custom_name: None,
        cached_identity_cwd: cwd.clone(),
        cached_auto_label: crate::workspace::fallback_label_from_cwd(&cwd),
        cached_git_status_key: cwd.clone(),
        identity_cwd: cwd,
        cached_git_branch: None,
        cached_git_ahead_behind: None,
        cached_git_space: None,
        worktree_space: None,
        mirror: Some(MirrorSpace {
            key: key.to_owned(),
            tabs: Vec::new(),
        }),
        metadata_tokens: crate::metadata_tokens::MetadataTokens::default(),
        metadata_token_sequences: HashMap::new(),
        public_pane_numbers: HashMap::new(),
        next_public_pane_number: 1,
        next_public_tab_number: 1,
        tabs: Vec::new(),
        active_tab: 0,
        #[cfg(test)]
        test_runtimes: HashMap::new(),
    }
}

fn new_tab(key: &str, hooks: &MirrorHooks) -> (Tab, MirrorTab) {
    // A placeholder tree; the first sync replaces it.
    let (layout, root_pane) = TileLayout::new();
    let tab = Tab {
        custom_name: None,
        number: 1,
        root_pane,
        layout,
        panes: HashMap::new(),
        #[cfg(test)]
        runtimes: HashMap::new(),
        zoomed: false,
        events: hooks.events.clone(),
        render_notify: hooks.render_notify.clone(),
        render_dirty: hooks.render_dirty.clone(),
    };
    let mirror = MirrorTab {
        key: key.to_owned(),
        panes: Vec::new(),
    };
    (tab, mirror)
}

fn to_node(tree: &Tree, ids: &HashMap<String, PaneId>) -> Option<Node> {
    Some(match tree {
        Tree::Leaf(leaf) => Node::Pane(*ids.get(&leaf.key)?),
        Tree::Split {
            horizontal,
            ratio,
            first,
            second,
        } => Node::Split {
            direction: if *horizontal {
                Direction::Horizontal
            } else {
                Direction::Vertical
            },
            ratio: *ratio,
            first: Box::new(to_node(first, ids)?),
            second: Box::new(to_node(second, ids)?),
        },
    })
}

/// Panes and terminals a sync took out of the model.
#[derive(Default)]
struct Removed {
    panes: Vec<PaneId>,
    terminals: Vec<TerminalId>,
}

impl Removed {
    fn tab(&mut self, tab: &Tab) {
        for (pane_id, pane) in &tab.panes {
            self.panes.push(*pane_id);
            self.terminals.push(pane.attached_terminal_id.clone());
        }
    }
}

struct TabSync<'a> {
    terminals: &'a mut HashMap<TerminalId, TerminalState>,
    cwd: &'a PathBuf,
    needs_attach: &'a dyn Fn(&TerminalId) -> bool,
    attach: &'a mut Vec<AttachRequest>,
    removed: &'a mut Removed,
}

impl TabSync<'_> {
    fn sync(&mut self, tab: &mut Tab, mirror: &mut MirrorTab, view: &TabView) {
        let focused = tab.layout.focused();
        let focus_key = mirror
            .panes
            .iter()
            .find(|pane| pane.pane_id == focused)
            .map(|pane| pane.key.clone());
        let mut old: HashMap<String, MirrorPane> = mirror
            .panes
            .drain(..)
            .map(|pane| (pane.key.clone(), pane))
            .collect();
        let mut ids = HashMap::new();
        let mut panes = Vec::new();
        for leaf in view.root.leaves() {
            let reused = match old.remove(&leaf.key) {
                Some(pane) if pane.kind == leaf.kind => Some(pane.pane_id),
                Some(stale) => {
                    self.remove_pane(tab, stale.pane_id);
                    None
                }
                None => None,
            };
            let (pane_id, terminal_id) = match reused.and_then(|pane_id| {
                Some((
                    pane_id,
                    tab.panes.get(&pane_id)?.attached_terminal_id.clone(),
                ))
            }) {
                Some((pane_id, terminal_id)) => {
                    if matches!(leaf.kind, LeafKind::Terminal { .. })
                        && (self.needs_attach)(&terminal_id)
                    {
                        self.request_attach(pane_id, &terminal_id, &leaf.kind);
                    }
                    (pane_id, terminal_id)
                }
                None => self.add_pane(tab, &leaf.kind),
            };
            if let Some(terminal) = self.terminals.get_mut(&terminal_id) {
                terminal.manual_label = leaf
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned);
            }
            ids.insert(leaf.key.clone(), pane_id);
            panes.push(MirrorPane {
                key: leaf.key.clone(),
                pane_id,
                kind: leaf.kind.clone(),
            });
        }
        for (_, pane) in old {
            self.remove_pane(tab, pane.pane_id);
        }
        let Some(first) = panes.first().map(|pane| pane.pane_id) else {
            return;
        };
        let Some(root) = to_node(&view.root, &ids) else {
            return;
        };
        let focus = focus_key
            .and_then(|key| ids.get(&key).copied())
            .unwrap_or(first);
        if focus != focused {
            tab.zoomed = false;
        }
        tab.layout = TileLayout::from_saved(root, focus);
        if !tab.panes.contains_key(&tab.root_pane) {
            tab.root_pane = first;
        }
        tab.zoomed &= tab.panes.len() > 1;
        mirror.panes = panes;
    }

    fn add_pane(&mut self, tab: &mut Tab, kind: &LeafKind) -> (PaneId, TerminalId) {
        let pane_id = PaneId::alloc();
        let terminal_id = TerminalId::alloc();
        let mut terminal = TerminalState::new(terminal_id.clone(), self.cwd.clone());
        terminal.restore_error = kind.placeholder_text();
        self.terminals.insert(terminal_id.clone(), terminal);
        tab.panes
            .insert(pane_id, PaneState::new(terminal_id.clone()));
        self.request_attach(pane_id, &terminal_id, kind);
        (pane_id, terminal_id)
    }

    fn request_attach(&mut self, pane_id: PaneId, terminal_id: &TerminalId, kind: &LeafKind) {
        if let LeafKind::Terminal { address } = kind {
            self.attach.push(AttachRequest {
                pane_id,
                terminal_id: terminal_id.clone(),
                address: address.clone(),
            });
        }
    }

    fn remove_pane(&mut self, tab: &mut Tab, pane_id: PaneId) {
        if let Some(pane) = tab.panes.remove(&pane_id) {
            self.removed.panes.push(pane_id);
            self.removed.terminals.push(pane.attached_terminal_id);
        }
    }
}

impl AppState {
    /// Makes the mirrored workspaces match `spaces`, in document order after the native ones.
    /// `needs_attach` says whether an existing terminal pane should be attached again.
    pub(crate) fn reconcile_shared_layout(
        &mut self,
        spaces: &[SpaceView],
        hooks: &MirrorHooks,
        needs_attach: &dyn Fn(&TerminalId) -> bool,
    ) -> ReconcileOutcome {
        let mut outcome = ReconcileOutcome::default();
        let positions: HashMap<&str, usize> = spaces
            .iter()
            .enumerate()
            .map(|(position, space)| (space.key.as_str(), position))
            .collect();
        let gone = self
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, ws)| {
                ws.mirror
                    .as_ref()
                    .is_some_and(|mirror| !positions.contains_key(mirror.key.as_str()))
            })
            .map(|(index, ws)| (index, ws.id.clone()))
            .collect::<Vec<_>>();
        if !gone.is_empty() {
            let (indices, ids): (Vec<_>, Vec<_>) = gone.into_iter().unzip();
            // Closing detaches: mirrored panes' runtimes never kill their terminals.
            self.close_workspaces(indices);
            outcome.removed = ids;
        }

        let mut removed = Removed::default();
        for space in spaces {
            let existing = self.workspaces.iter().position(|ws| {
                ws.mirror
                    .as_ref()
                    .is_some_and(|mirror| mirror.key == space.key)
            });
            let ws_idx = existing.unwrap_or_else(|| {
                let ws = new_workspace(&space.key, folder_path(&space.folder));
                outcome.created.push(ws.id.clone());
                self.workspaces.push(ws);
                self.workspaces.len() - 1
            });
            self.sync_space(
                ws_idx,
                space,
                hooks,
                needs_attach,
                &mut outcome.attach,
                &mut removed,
            );
        }

        self.pane_id_aliases
            .retain(|_, alias| !removed.panes.contains(alias));
        self.public_pane_id_aliases
            .retain(|_, alias| !removed.panes.contains(alias));
        for pane_id in &removed.panes {
            self.pending_agent_notifications.remove(pane_id);
        }
        self.remove_plugin_pane_records(removed.panes.iter().copied());
        self.remove_unattached_terminal_ids(removed.terminals);
        self.order_mirrored_workspaces(&positions);
        if self.active.is_none() && !self.workspaces.is_empty() {
            self.switch_workspace(0);
        }
        outcome
    }

    fn sync_space(
        &mut self,
        ws_idx: usize,
        space: &SpaceView,
        hooks: &MirrorHooks,
        needs_attach: &dyn Fn(&TerminalId) -> bool,
        attach: &mut Vec<AttachRequest>,
        removed: &mut Removed,
    ) {
        let terminals = &mut self.terminals;
        let ws = &mut self.workspaces[ws_idx];
        ws.custom_name = (!space.name.is_empty()).then(|| space.name.clone());
        let cwd = folder_path(&space.folder);
        if ws.identity_cwd != cwd {
            ws.cached_auto_label = crate::workspace::fallback_label_from_cwd(&cwd);
            ws.cached_identity_cwd = cwd.clone();
            ws.cached_git_status_key = cwd.clone();
            ws.identity_cwd = cwd.clone();
        }
        let mut mirror = ws.mirror.take().unwrap_or_else(|| MirrorSpace {
            key: space.key.clone(),
            tabs: Vec::new(),
        });
        let active_key = mirror.tabs.get(ws.active_tab).map(|tab| tab.key.clone());
        let mut old: HashMap<String, (Tab, MirrorTab)> = ws
            .tabs
            .drain(..)
            .zip(mirror.tabs.drain(..))
            .map(|(tab, mirror_tab)| (mirror_tab.key.clone(), (tab, mirror_tab)))
            .collect();
        let mut sync = TabSync {
            terminals,
            cwd: &cwd,
            needs_attach,
            attach,
            removed,
        };
        for (index, view) in space.tabs.iter().enumerate() {
            let (mut tab, mut mirror_tab) = old
                .remove(&view.key)
                .unwrap_or_else(|| new_tab(&view.key, hooks));
            sync.sync(&mut tab, &mut mirror_tab, view);
            tab.custom_name = (!view.name.is_empty()).then(|| view.name.clone());
            tab.number = index + 1;
            ws.tabs.push(tab);
            mirror.tabs.push(mirror_tab);
        }
        for (tab, _) in old.into_values() {
            sync.removed.tab(&tab);
        }
        ws.active_tab = active_key
            .and_then(|key| mirror.tabs.iter().position(|tab| tab.key == key))
            .unwrap_or(ws.active_tab)
            .min(ws.tabs.len().saturating_sub(1));
        ws.next_public_tab_number = ws.tabs.len() + 1;
        let mut numbers = HashMap::new();
        for pane in mirror.tabs.iter().flat_map(|tab| &tab.panes) {
            let number = ws
                .public_pane_numbers
                .get(&pane.pane_id)
                .copied()
                .unwrap_or_else(|| {
                    let number = ws.next_public_pane_number;
                    ws.next_public_pane_number += 1;
                    number
                });
            numbers.insert(pane.pane_id, number);
        }
        ws.public_pane_numbers = numbers;
        ws.mirror = Some(mirror);
    }

    /// Native workspaces keep their order; mirrored ones follow in document order.
    fn order_mirrored_workspaces(&mut self, positions: &HashMap<&str, usize>) {
        let rank = |ws: &Workspace| match &ws.mirror {
            None => (0, 0),
            Some(mirror) => (
                1,
                positions
                    .get(mirror.key.as_str())
                    .copied()
                    .unwrap_or(usize::MAX),
            ),
        };
        if self
            .workspaces
            .windows(2)
            .all(|pair| rank(&pair[0]) <= rank(&pair[1]))
        {
            return;
        }
        let active_id = self
            .active
            .and_then(|index| self.workspaces.get(index))
            .map(|ws| ws.id.clone());
        let selected_id = self.workspaces.get(self.selected).map(|ws| ws.id.clone());
        self.workspaces.sort_by_key(rank);
        let index_of = |id: Option<String>, workspaces: &[Workspace]| {
            id.and_then(|id| workspaces.iter().position(|ws| ws.id == id))
        };
        self.active = index_of(active_id, &self.workspaces).or(self.active);
        if let Some(selected) = index_of(selected_id, &self.workspaces) {
            self.selected = selected;
        }
    }

    /// The structural change `action` refused when `ws_idx` is mirrored, as its notice.
    pub(crate) fn refuse_if_mirrored(&mut self, ws_idx: usize, action: &str) -> Option<String> {
        if !self.workspaces.get(ws_idx)?.is_mirrored() {
            return None;
        }
        let message = super::refusal_message(action);
        self.toast = Some(crate::app::state::ToastNotification {
            kind: crate::app::ToastKind::NeedsAttention,
            title: super::READ_ONLY_TITLE.to_owned(),
            context: message.clone(),
            position: None,
            target: None,
        });
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_layout::doc::SharedLayout;
    use serde_json::{json, Value};

    fn hooks() -> MirrorHooks {
        let (events, _) = mpsc::channel(64);
        MirrorHooks {
            events,
            render_notify: Arc::new(Notify::new()),
            render_dirty: Arc::new(RenderSignal::new()),
        }
    }

    fn apply(state: &mut AppState, doc: Value) -> ReconcileOutcome {
        let spaces = SharedLayout::decode(doc, 1).index.unwrap();
        let outcome = state.reconcile_shared_layout(&spaces, &hooks(), &|_| false);
        state.assert_invariants_for_test();
        outcome
    }

    fn term(id: &str, address: &str) -> Value {
        json!({"id": id, "type": "block", "content": {"terminal": address}})
    }

    fn space(id: &str, name: &str, tabs: Vec<Value>) -> Value {
        json!({"id": id, "name": name, "folder": "/tmp", "tabs": tabs})
    }

    fn tab(id: &str, name: &str, children: Vec<Value>) -> Value {
        json!({"id": id, "name": name, "root": {"id": id, "type": "row", "children": children}})
    }

    fn doc(spaces: Vec<Value>) -> Value {
        json!({ "spaces": spaces })
    }

    fn mirrored(state: &AppState) -> Vec<&Workspace> {
        state
            .workspaces
            .iter()
            .filter(|ws| ws.is_mirrored())
            .collect()
    }

    fn names(state: &AppState) -> Vec<String> {
        state
            .workspaces
            .iter()
            .map(|ws| ws.custom_name.clone().unwrap_or_default())
            .collect()
    }

    fn pane_for(ws: &Workspace, key: &str) -> PaneId {
        ws.mirror
            .as_ref()
            .unwrap()
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .find(|pane| pane.key == key)
            .unwrap()
            .pane_id
    }

    #[test]
    fn spaces_tabs_and_panes_are_added_after_native_workspaces() {
        let mut state = AppState::test_new();
        state.workspaces = vec![Workspace::test_new("native")];
        state.ensure_test_terminals();
        state.active = Some(0);
        let outcome = apply(
            &mut state,
            doc(vec![space(
                "s1",
                "app",
                vec![
                    tab("t1", "", vec![term("p1", "t5"), term("p2", "t6")]),
                    tab(
                        "t2",
                        "logs",
                        vec![json!({"id": "m", "type": "block", "content": {"mod": "files"}})],
                    ),
                ],
            )]),
        );
        assert_eq!(names(&state), vec!["native", "app"]);
        assert_eq!(outcome.created.len(), 1);
        let addresses = outcome
            .attach
            .iter()
            .map(|request| request.address.as_str())
            .collect::<Vec<_>>();
        assert_eq!(addresses, vec!["t5", "t6"]);
        let ws = &state.workspaces[1];
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tabs[1].custom_name.as_deref(), Some("logs"));
        assert_eq!(ws.tabs[0].custom_name, None);
        assert_eq!(ws.tabs[0].layout.pane_ids().len(), 2);
        let placeholder = ws.tabs[1].panes.values().next().unwrap();
        let text = state.terminals[&placeholder.attached_terminal_id]
            .restore_error
            .clone()
            .unwrap();
        assert!(text.contains("herdr-app mod \"files\""), "{text}");
        assert_eq!(state.active, Some(0), "the native workspace keeps focus");
    }

    #[test]
    fn renames_and_titles_follow_the_document_and_keep_pane_identity() {
        let mut state = AppState::test_new();
        apply(
            &mut state,
            doc(vec![space(
                "s1",
                "one",
                vec![tab("t1", "", vec![term("p1", "t5")])],
            )]),
        );
        let before = pane_for(&state.workspaces[0], "p1");
        let mut renamed = term("p1", "t5");
        renamed["title"] = json!("server");
        let outcome = apply(
            &mut state,
            doc(vec![space(
                "s1",
                "two",
                vec![tab("t1", "main", vec![renamed])],
            )]),
        );
        assert!(
            outcome.attach.is_empty(),
            "an unchanged pane is not attached again"
        );
        let ws = &state.workspaces[0];
        assert_eq!(ws.custom_name.as_deref(), Some("two"));
        assert_eq!(ws.tabs[0].custom_name.as_deref(), Some("main"));
        assert_eq!(pane_for(ws, "p1"), before);
        let terminal = &ws.tabs[0].panes[&before].attached_terminal_id;
        assert_eq!(
            state.terminals[terminal].manual_label.as_deref(),
            Some("server")
        );
    }

    #[test]
    fn reordered_spaces_tabs_and_panes_follow_the_document() {
        let mut state = AppState::test_new();
        let a = space(
            "a",
            "A",
            vec![
                tab("t1", "x", vec![term("p1", "t1"), term("p2", "t2")]),
                tab("t2", "y", vec![term("p3", "t3")]),
            ],
        );
        let b = space("b", "B", vec![tab("t3", "z", vec![term("p4", "t4")])]);
        apply(&mut state, doc(vec![a, b]));
        state.switch_workspace(0);
        assert_eq!(names(&state), vec!["A", "B"]);
        let p1 = pane_for(&state.workspaces[0], "p1");

        let a = space(
            "a",
            "A",
            vec![
                tab("t2", "y", vec![term("p3", "t3")]),
                tab("t1", "x", vec![term("p2", "t2"), term("p1", "t1")]),
            ],
        );
        let b = space("b", "B", vec![tab("t3", "z", vec![term("p4", "t4")])]);
        let outcome = apply(&mut state, doc(vec![b, a]));
        assert!(outcome.attach.is_empty());
        assert_eq!(names(&state), vec!["B", "A"]);
        assert_eq!(state.active, Some(1), "focus follows the moved workspace");
        let ws = &state.workspaces[1];
        let tab_names = ws
            .tabs
            .iter()
            .map(|tab| tab.custom_name.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(tab_names, vec!["y", "x"]);
        assert_eq!(ws.tabs[1].layout.pane_ids()[1], p1, "p1 is now second");
        assert_eq!(pane_for(ws, "p1"), p1);
    }

    #[test]
    fn removed_panes_tabs_and_spaces_are_detached_not_killed() {
        let mut state = AppState::test_new();
        apply(
            &mut state,
            doc(vec![
                space(
                    "a",
                    "A",
                    vec![
                        tab("t1", "", vec![term("p1", "t1"), term("p2", "t2")]),
                        tab("t2", "", vec![term("p3", "t3")]),
                    ],
                ),
                space("b", "B", vec![tab("t3", "", vec![term("p4", "t4")])]),
            ]),
        );
        state.terminal_runtime_shutdowns.clear();
        let p2_terminal = {
            let ws = &state.workspaces[0];
            ws.tabs[0].panes[&pane_for(ws, "p2")]
                .attached_terminal_id
                .clone()
        };
        let outcome = apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1")])],
            )]),
        );
        assert_eq!(outcome.removed.len(), 1);
        assert_eq!(names(&state), vec!["A"]);
        let ws = &state.workspaces[0];
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].layout.pane_ids().len(), 1);
        assert!(!state.terminals.contains_key(&p2_terminal));
        // p2, p3 and p4 go to the runtime layer, whose mirrored runtimes only detach.
        assert_eq!(state.terminal_runtime_shutdowns.len(), 3);
        assert!(state.terminal_runtime_shutdowns.contains(&p2_terminal));

        apply(&mut state, doc(Vec::new()));
        assert!(mirrored(&state).is_empty());
    }

    #[test]
    fn a_pane_whose_content_changes_is_replaced() {
        let mut state = AppState::test_new();
        apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1")])],
            )]),
        );
        let before = pane_for(&state.workspaces[0], "p1");
        let outcome = apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t9")])],
            )]),
        );
        assert_eq!(outcome.attach.len(), 1);
        assert_eq!(outcome.attach[0].address, "t9");
        assert_ne!(pane_for(&state.workspaces[0], "p1"), before);
    }

    #[test]
    fn focus_and_zoom_survive_while_their_pane_does() {
        let mut state = AppState::test_new();
        let two = || {
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1"), term("p2", "t2")])],
            )])
        };
        apply(&mut state, two());
        let p2 = pane_for(&state.workspaces[0], "p2");
        state.workspaces[0].tabs[0].layout.focus_pane(p2);
        state.workspaces[0].tabs[0].zoomed = true;
        apply(&mut state, two());
        assert_eq!(state.workspaces[0].tabs[0].layout.focused(), p2);
        assert!(state.workspaces[0].tabs[0].zoomed);

        apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1"), term("p3", "t3")])],
            )]),
        );
        let tab = &state.workspaces[0].tabs[0];
        assert_eq!(tab.layout.focused(), pane_for(&state.workspaces[0], "p1"));
        assert!(!tab.zoomed);
    }

    #[test]
    fn native_workspaces_are_untouched() {
        let mut state = AppState::test_new();
        state.workspaces = vec![Workspace::test_new("one"), Workspace::test_new("two")];
        state.ensure_test_terminals();
        state.active = Some(1);
        state.selected = 1;
        let before = state
            .workspaces
            .iter()
            .map(|ws| (ws.id.clone(), ws.tabs[0].layout.pane_ids()))
            .collect::<Vec<_>>();
        apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1")])],
            )]),
        );
        apply(&mut state, doc(Vec::new()));
        let after = state
            .workspaces
            .iter()
            .map(|ws| (ws.id.clone(), ws.tabs[0].layout.pane_ids()))
            .collect::<Vec<_>>();
        assert_eq!(after, before);
        assert_eq!((state.active, state.selected), (Some(1), 1));
    }

    #[test]
    fn refusals_apply_only_to_mirrored_workspaces() {
        let mut state = AppState::test_new();
        state.workspaces = vec![Workspace::test_new("native")];
        state.ensure_test_terminals();
        apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1")])],
            )]),
        );
        assert_eq!(state.refuse_if_mirrored(0, "split this pane"), None);
        assert!(state.toast.is_none());
        let message = state.refuse_if_mirrored(1, "split this pane").unwrap();
        assert!(message.contains("herdr-app"), "{message}");
        assert_eq!(
            state.toast.as_ref().unwrap().title,
            crate::shared_layout::READ_ONLY_TITLE
        );
    }

    #[test]
    fn mirrored_workspaces_are_not_saved_with_the_session() {
        let mut state = AppState::test_new();
        state.workspaces = vec![Workspace::test_new("native")];
        state.ensure_test_terminals();
        apply(
            &mut state,
            doc(vec![space(
                "a",
                "A",
                vec![tab("t1", "", vec![term("p1", "t1")])],
            )]),
        );
        state.switch_workspace(1);
        let runtimes = crate::terminal::TerminalRuntimeRegistry::new();
        let snapshot = crate::persist::capture(
            &state.workspaces,
            &state.terminals,
            &runtimes,
            state.active,
            state.selected,
        );
        assert_eq!(snapshot.workspaces.len(), 1);
        assert_eq!(
            snapshot.workspaces[0].custom_name.as_deref(),
            Some("native")
        );
        assert_eq!((snapshot.active, snapshot.selected), (Some(0), 0));
    }
}
