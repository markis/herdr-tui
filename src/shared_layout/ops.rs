//! Intent operations on the raw `herdr-app` document.
//!
//! Each operation patches only the nodes it names and carries everything else through
//! unchanged. The tree rules copy herdr-app's own (`app:src/layout.rs`, `app:src/model.rs`).

use std::hash::{BuildHasher, Hasher};

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Axis {
    /// Side by side.
    Row,
    /// Stacked.
    Column,
}

impl Axis {
    fn kind(self) -> &'static str {
        match self {
            Axis::Row => "row",
            Axis::Column => "column",
        }
    }
}

/// Where a moved pane lands beside its target (herdr's moves go right or down).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Right,
    Bottom,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Intent {
    /// A new terminal block beside `target`; `ratio` is the target's share (default half).
    SplitPane {
        target: String,
        axis: Axis,
        pane: String,
        container: String,
        address: String,
        ratio: Option<f32>,
    },
    /// A running terminal no block shows yet, placed as a split of `target`.
    PlaceTerminal {
        target: String,
        axis: Axis,
        pane: String,
        container: String,
        address: String,
    },
    ClosePane {
        pane: String,
    },
    RenamePane {
        pane: String,
        title: String,
    },
    SwapPanes {
        pane: String,
        target: String,
    },
    /// Within a tab or across tabs of the document.
    MovePane {
        pane: String,
        target: String,
        edge: Edge,
        container: String,
    },
    MovePaneToNewTab {
        pane: String,
        space: String,
        tab: String,
        name: String,
        after: Option<String>,
    },
    MovePaneToNewSpace {
        pane: String,
        space: String,
        name: String,
        folder: String,
        tab: String,
    },
    /// New weights for some children of one row or column.
    Resize {
        container: String,
        weights: Vec<(String, f32)>,
    },
    NewTab {
        space: String,
        tab: String,
        name: String,
        pane: String,
        address: String,
        after: Option<String>,
    },
    RenameTab {
        tab: String,
        name: String,
    },
    /// `index` is the tab's position afterwards, from 0.
    MoveTab {
        tab: String,
        index: usize,
    },
    CloseTab {
        tab: String,
    },
    NewSpace {
        space: String,
        name: String,
        folder: String,
        tab: String,
        pane: String,
        address: String,
    },
    RenameSpace {
        space: String,
        name: String,
    },
    MoveSpace {
        space: String,
        index: usize,
    },
    CloseSpace {
        space: String,
    },
    /// herdr's worktree grouping, kept in the space's own fields.
    SetSpaceWorktree {
        space: String,
        worktree: Option<crate::workspace::WorktreeSpaceMembership>,
    },
    /// Spaces built from saved workspaces, each added only if its source is not in yet.
    AppendSpaces {
        spaces: Vec<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpError {
    /// A node the intent names is no longer in the document.
    Gone(String),
    /// The document holds the node, but not in a form this intent can change.
    Refused(String),
}

/// A fresh document id as herdr-app mints them (`app:src/model.rs:173-177`): prefix plus
/// 32 hex digits from the OS-seeded hasher keys.
pub(crate) fn fresh_id(prefix: &str) -> String {
    let random = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("{prefix}{:016x}{:016x}", random(), random())
}

/// An f32 weight widened the way herdr-app encodes its `f32` sizes, so its decode and
/// re-encode give back the same number.
pub(crate) fn weight_value(weight: f32) -> Value {
    serde_json::Number::from_f64(f64::from(weight)).map_or(Value::Null, Value::Number)
}

fn weight_size(weight: f32) -> Value {
    json!({"weight": weight_value(weight)})
}

impl Intent {
    /// Applies the intent to `doc`. On error `doc` may be partly changed; callers apply to a copy.
    pub(crate) fn apply(&self, doc: &mut Value) -> Result<(), OpError> {
        match self {
            Intent::SplitPane {
                target,
                axis,
                pane,
                container,
                address,
                ratio,
            } => {
                let place = find_node(doc, target)?;
                if !is_block(node_at(doc, &place)?) {
                    return Err(refused(format!("{target} is not a pane")));
                }
                let block = json!({"id": pane, "type": "block", "content": {"terminal": address}});
                split(doc, &place, *axis, block, container, *ratio)
            }
            Intent::PlaceTerminal {
                target,
                axis,
                pane,
                container,
                address,
            } => {
                if all_terminals(doc).iter().any(|placed| placed == address) {
                    return Err(refused(format!("terminal {address} is already placed")));
                }
                let place = find_node(doc, target)?;
                if !is_block(node_at(doc, &place)?) {
                    return Err(refused(format!("{target} is not a pane")));
                }
                let block = json!({"id": pane, "type": "block", "content": {"terminal": address}});
                split(doc, &place, *axis, block, container, None)
            }
            Intent::ClosePane { pane } => {
                let place = find_node(doc, pane)?;
                if !is_block(node_at(doc, &place)?) {
                    return Err(refused(format!("{pane} is not a pane")));
                }
                remove_node(doc, &place)?;
                close_tab_without_panes(doc, place.space, place.tab)
            }
            Intent::RenamePane { pane, title } => {
                let place = find_node(doc, pane)?;
                let node = object_mut(node_at_mut(doc, &place)?)?;
                if node.get("type").and_then(Value::as_str) != Some("block") {
                    return Err(refused(format!("{pane} is not a pane")));
                }
                let title = title.trim();
                if title.is_empty() {
                    node.remove("title");
                } else {
                    node.insert("title".into(), Value::String(title.to_owned()));
                }
                Ok(())
            }
            Intent::SwapPanes { pane, target } => swap_panes(doc, pane, target),
            Intent::MovePane {
                pane,
                target,
                edge,
                container,
            } => move_pane(doc, pane, target, *edge, container),
            Intent::MovePaneToNewTab {
                pane,
                space,
                tab,
                name,
                after,
            } => {
                space_index(doc, space)?;
                let place = find_node(doc, pane)?;
                if !is_block(node_at(doc, &place)?) {
                    return Err(refused(format!("{pane} is not a pane")));
                }
                let mut node = remove_node(doc, &place)?;
                if let Some(node) = node.as_object_mut() {
                    node.remove("size");
                }
                close_tab_without_panes(doc, place.space, place.tab)?;
                let space_idx = space_index(doc, space)?;
                insert_tab(doc, space_idx, new_tab(tab, name, node), after.as_deref())
            }
            Intent::MovePaneToNewSpace {
                pane,
                space,
                name,
                folder,
                tab,
            } => {
                let place = find_node(doc, pane)?;
                if !is_block(node_at(doc, &place)?) {
                    return Err(refused(format!("{pane} is not a pane")));
                }
                let mut node = remove_node(doc, &place)?;
                if let Some(node) = node.as_object_mut() {
                    node.remove("size");
                }
                close_tab_without_panes(doc, place.space, place.tab)?;
                spaces_mut(doc)?.push(json!({
                    "id": space,
                    "name": name.trim(),
                    "folder": folder,
                    "tabs": [new_tab(tab, "", node)],
                }));
                Ok(())
            }
            Intent::Resize { container, weights } => {
                let place = find_node(doc, container)?;
                let node = object_mut(node_at_mut(doc, &place)?)?;
                if !matches!(
                    node.get("type").and_then(Value::as_str),
                    Some("row" | "column")
                ) {
                    return Err(refused(format!("{container} is not a row or column")));
                }
                let children = node
                    .get_mut("children")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| refused(format!("{container} has no children")))?;
                for (id, _) in weights {
                    let child = children
                        .iter()
                        .find(|child| node_id(child) == Some(id.as_str()))
                        .ok_or_else(|| gone(format!("pane {id} left {container}")))?;
                    if size_kind(child) == SizeKind::Px {
                        return Err(refused(format!("{id} has a fixed size")));
                    }
                }
                for (id, weight) in weights {
                    if let Some(child) = children
                        .iter_mut()
                        .find(|child| node_id(child) == Some(id.as_str()))
                        .and_then(Value::as_object_mut)
                    {
                        child.insert("size".into(), weight_size(*weight));
                    }
                }
                Ok(())
            }
            Intent::NewTab {
                space,
                tab,
                name,
                pane,
                address,
                after,
            } => {
                let space_idx = space_index(doc, space)?;
                let block = json!({"id": pane, "type": "block", "content": {"terminal": address}});
                insert_tab(doc, space_idx, new_tab(tab, name, block), after.as_deref())
            }
            Intent::RenameTab { tab, name } => {
                let (space_idx, tab_idx) = tab_index(doc, tab)?;
                let tab = object_mut(&mut tabs_mut(doc, space_idx)?[tab_idx])?;
                tab.insert("name".into(), Value::String(name.trim().to_owned()));
                Ok(())
            }
            Intent::MoveTab { tab, index } => {
                // `app:src/model.rs:202-208`: remove, then insert at the clamped index.
                let (space_idx, tab_idx) = tab_index(doc, tab)?;
                let tabs = tabs_mut(doc, space_idx)?;
                let moved = tabs.remove(tab_idx);
                let index = (*index).min(tabs.len());
                tabs.insert(index, moved);
                Ok(())
            }
            Intent::CloseTab { tab } => {
                let (space_idx, tab_idx) = tab_index(doc, tab)?;
                remove_tab(doc, space_idx, tab_idx)
            }
            Intent::NewSpace {
                space,
                name,
                folder,
                tab,
                pane,
                address,
            } => {
                if doc.is_null() {
                    *doc = json!({"spaces": []});
                }
                let top = object_mut(doc)?;
                let spaces = top
                    .entry("spaces")
                    .or_insert_with(|| Value::Array(Vec::new()));
                if spaces.is_null() {
                    *spaces = Value::Array(Vec::new());
                }
                let spaces = spaces
                    .as_array_mut()
                    .ok_or_else(|| refused("\"spaces\" is not a list".into()))?;
                let block = json!({"id": pane, "type": "block", "content": {"terminal": address}});
                // `app:src/model.rs:299-307`: a new space goes last.
                spaces.push(json!({
                    "id": space,
                    "name": name.trim(),
                    "folder": folder,
                    "tabs": [new_tab(tab, "", block)],
                }));
                Ok(())
            }
            Intent::RenameSpace { space, name } => {
                let space_idx = space_index(doc, space)?;
                let space = object_mut(&mut spaces_mut(doc)?[space_idx])?;
                space.insert("name".into(), Value::String(name.trim().to_owned()));
                Ok(())
            }
            Intent::MoveSpace { space, index } => {
                // `app:src/model.rs:188-198`: one machine's spaces, clamped to their block.
                let from = space_index(doc, space)?;
                let spaces = spaces_mut(doc)?;
                let moved = spaces.remove(from);
                let index = (*index).min(spaces.len());
                spaces.insert(index, moved);
                Ok(())
            }
            Intent::CloseSpace { space } => {
                let space_idx = space_index(doc, space)?;
                spaces_mut(doc)?.remove(space_idx);
                Ok(())
            }
            Intent::SetSpaceWorktree { space, worktree } => {
                let space_idx = space_index(doc, space)?;
                let space = object_mut(&mut spaces_mut(doc)?[space_idx])?;
                super::source::set_space_worktree(space, worktree.as_ref());
                Ok(())
            }
            Intent::AppendSpaces { spaces } => {
                super::source::append_spaces(doc, spaces).map_err(refused)
            }
        }
    }

    /// Whether the intent removes what it names, so a target already gone means it is done.
    pub(crate) fn is_close(&self) -> bool {
        matches!(
            self,
            Intent::ClosePane { .. } | Intent::CloseTab { .. } | Intent::CloseSpace { .. }
        )
    }

    /// The terminal address this intent places in the document, if it starts one.
    pub(crate) fn new_terminal(&self) -> Option<&str> {
        match self {
            Intent::SplitPane { address, .. }
            | Intent::NewTab { address, .. }
            | Intent::NewSpace { address, .. } => Some(address),
            _ => None,
        }
    }
}

fn gone(reason: String) -> OpError {
    OpError::Gone(reason)
}

fn refused(reason: String) -> OpError {
    OpError::Refused(reason)
}

fn object_mut(value: &mut Value) -> Result<&mut Map<String, Value>, OpError> {
    value
        .as_object_mut()
        .ok_or_else(|| refused("not a JSON object".into()))
}

fn node_id(node: &Value) -> Option<&str> {
    node.get("id").and_then(Value::as_str)
}

fn is_block(node: &Value) -> bool {
    node.get("type").and_then(Value::as_str) == Some("block")
}

fn is_line(node: &Value) -> bool {
    matches!(
        node.get("type").and_then(Value::as_str),
        Some("row" | "column")
    )
}

fn children(node: &Value) -> &[Value] {
    node.get("children")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn children_mut(node: &mut Value) -> Result<&mut Vec<Value>, OpError> {
    node.get_mut("children")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| refused("a container has no children list".into()))
}

fn spaces_mut(doc: &mut Value) -> Result<&mut Vec<Value>, OpError> {
    doc.get_mut("spaces")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| gone("the document has no spaces".into()))
}

fn tabs_mut(doc: &mut Value, space_idx: usize) -> Result<&mut Vec<Value>, OpError> {
    spaces_mut(doc)?
        .get_mut(space_idx)
        .and_then(|space| space.get_mut("tabs"))
        .and_then(Value::as_array_mut)
        .ok_or_else(|| gone("the space has no tabs".into()))
}

fn spaces(doc: &Value) -> &[Value] {
    doc.get("spaces")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn tabs(space: &Value) -> &[Value] {
    space
        .get("tabs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn space_index(doc: &Value, space: &str) -> Result<usize, OpError> {
    spaces(doc)
        .iter()
        .position(|candidate| node_id(candidate) == Some(space))
        .ok_or_else(|| gone(format!("space {space} is gone")))
}

fn tab_index(doc: &Value, tab: &str) -> Result<(usize, usize), OpError> {
    spaces(doc)
        .iter()
        .enumerate()
        .find_map(|(space_idx, space)| {
            tabs(space)
                .iter()
                .position(|candidate| node_id(candidate) == Some(tab))
                .map(|tab_idx| (space_idx, tab_idx))
        })
        .ok_or_else(|| gone(format!("tab {tab} is gone")))
}

/// A node's place: its tab and the child indices from the tab's root down to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    space: usize,
    tab: usize,
    path: Vec<usize>,
}

fn find_node(doc: &Value, id: &str) -> Result<Place, OpError> {
    fn walk(node: &Value, id: &str, path: &mut Vec<usize>) -> bool {
        if node_id(node) == Some(id) {
            return true;
        }
        for (index, child) in children(node).iter().enumerate() {
            path.push(index);
            if walk(child, id, path) {
                return true;
            }
            path.pop();
        }
        false
    }
    for (space_idx, space) in spaces(doc).iter().enumerate() {
        for (tab_idx, tab) in tabs(space).iter().enumerate() {
            let Some(root) = tab.get("root") else {
                continue;
            };
            let mut path = Vec::new();
            if walk(root, id, &mut path) {
                return Ok(Place {
                    space: space_idx,
                    tab: tab_idx,
                    path,
                });
            }
        }
    }
    Err(gone(format!("pane {id} is gone")))
}

fn root_mut(doc: &mut Value, space: usize, tab: usize) -> Result<&mut Value, OpError> {
    tabs_mut(doc, space)?
        .get_mut(tab)
        .and_then(|tab| tab.get_mut("root"))
        .ok_or_else(|| gone("the tab has no root".into()))
}

fn node_at<'a>(doc: &'a Value, place: &Place) -> Result<&'a Value, OpError> {
    let mut node = tabs(spaces(doc).get(place.space).unwrap_or(&Value::Null))
        .get(place.tab)
        .and_then(|tab| tab.get("root"))
        .ok_or_else(|| gone("the tab has no root".into()))?;
    for index in &place.path {
        node = children(node)
            .get(*index)
            .ok_or_else(|| gone("the node moved".into()))?;
    }
    Ok(node)
}

fn descend<'a>(mut node: &'a mut Value, path: &[usize]) -> Result<&'a mut Value, OpError> {
    for index in path {
        node = children_mut(node)?
            .get_mut(*index)
            .ok_or_else(|| gone("the node moved".into()))?;
    }
    Ok(node)
}

fn node_at_mut<'a>(doc: &'a mut Value, place: &Place) -> Result<&'a mut Value, OpError> {
    descend(root_mut(doc, place.space, place.tab)?, &place.path)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SizeKind {
    Weight(f32),
    Px,
    Missing,
}

fn size_kind(node: &Value) -> SizeKind {
    let Some(size) = node.get("size").filter(|size| !size.is_null()) else {
        return SizeKind::Missing;
    };
    // herdr-app's untagged `Size` tries `px` first (`app:src/layout.rs:84-88`).
    if size.get("px").is_some_and(Value::is_number) {
        return SizeKind::Px;
    }
    size.get("weight")
        .and_then(Value::as_f64)
        .map_or(SizeKind::Missing, |weight| SizeKind::Weight(weight as f32))
}

/// A weight-like share: a missing size counts 1, a fixed px size none
/// (`app:src/layout.rs:935-939`).
fn share(node: &Value) -> Option<f32> {
    match size_kind(node) {
        SizeKind::Weight(weight) => Some(weight),
        SizeKind::Missing => Some(1.0),
        SizeKind::Px => None,
    }
}

/// `app:src/layout.rs:851-880`: in a parent on the same axis the new node goes after the
/// target and takes half its share; otherwise the target is wrapped in a new container that
/// takes over the target's slot size.
fn split(
    doc: &mut Value,
    place: &Place,
    axis: Axis,
    mut new: Value,
    container: &str,
    ratio: Option<f32>,
) -> Result<(), OpError> {
    let Some((index, parent_path)) = place.path.split_last() else {
        return Err(refused("the tab's root cannot be split".into()));
    };
    let root = root_mut(doc, place.space, place.tab)?;
    let parent = descend(root, parent_path)?;
    if parent.get("type").and_then(Value::as_str) == Some(axis.kind()) {
        let siblings = children_mut(parent)?;
        let target = siblings
            .get_mut(*index)
            .ok_or_else(|| gone("the node moved".into()))?;
        let fixed = size_kind(target) == SizeKind::Px;
        let total = share(target).unwrap_or(1.0);
        let kept = ratio.map_or(0.5, |ratio| ratio.clamp(0.0, 1.0));
        if !fixed {
            object_mut(target)?.insert("size".into(), weight_size(total * kept));
        }
        object_mut(&mut new)?.insert("size".into(), weight_size(total * (1.0 - kept)));
        siblings.insert(index + 1, new);
        return Ok(());
    }
    let siblings = children_mut(parent)?;
    let target = siblings
        .get_mut(*index)
        .ok_or_else(|| gone("the node moved".into()))?;
    let mut old = std::mem::take(target);
    let slot_size = object_mut(&mut old)?.remove("size");
    if let Some(ratio) = ratio {
        let kept = ratio.clamp(0.0, 1.0);
        object_mut(&mut old)?.insert("size".into(), weight_size(kept));
        object_mut(&mut new)?.insert("size".into(), weight_size(1.0 - kept));
    }
    let mut wrapper = json!({"id": container, "type": axis.kind(), "children": [old, new]});
    if let Some(size) = slot_size {
        object_mut(&mut wrapper)?.insert("size".into(), size);
    }
    *target = wrapper;
    Ok(())
}

/// Removes the node at `place` the way herdr-app's `Node::remove` does
/// (`app:src/layout.rs:828-834,928-981`): its share goes to the neighbour before it (else the
/// next), then emptied and single-child rows and columns on its path collapse. Only the
/// removed node's ancestors are collapsed, so foreign subtrees stay as they are.
fn remove_node(doc: &mut Value, place: &Place) -> Result<Value, OpError> {
    let Some((index, parent_path)) = place.path.split_last() else {
        return Err(refused("the tab's root cannot be removed".into()));
    };
    let root = root_mut(doc, place.space, place.tab)?;
    let parent = descend(root, parent_path)?;
    let line = is_line(parent);
    let removed_id = {
        let siblings = children_mut(parent)?;
        if *index >= siblings.len() {
            return Err(gone("the node moved".into()));
        }
        let removed = siblings.remove(*index);
        if line {
            let neighbour = siblings.get_mut(index.saturating_sub(1));
            if let (Some(given), Some(neighbour)) = (share(&removed), neighbour) {
                if let Some(kept) = share(neighbour) {
                    object_mut(neighbour)?.insert("size".into(), weight_size(kept + given));
                }
            }
        }
        removed
    };
    if parent.get("type").and_then(Value::as_str) == Some("stack")
        && parent.get("active").and_then(Value::as_str) == node_id(&removed_id)
    {
        // The neighbour that slides into its place, or the last one, becomes active.
        let next = {
            let siblings = children(parent);
            siblings
                .get(*index)
                .or(siblings.last())
                .and_then(node_id)
                .map(str::to_owned)
        };
        let parent = object_mut(parent)?;
        match next {
            Some(next) => parent.insert("active".into(), Value::String(next)),
            None => parent.remove("active"),
        };
    }
    collapse_path(root_mut(doc, place.space, place.tab)?, parent_path)?;
    Ok(removed_id)
}

/// herdr-app's `collapse` restricted to one path: from the deepest ancestor up, an emptied
/// row or column disappears and one left with a single child gives way to it, which takes
/// the slot's size. Stacks keep their children; the root itself is never replaced.
fn collapse_path(root: &mut Value, path: &[usize]) -> Result<(), OpError> {
    for depth in (0..path.len()).rev() {
        let holder = descend(root, &path[..depth])?;
        if holder.get("type").and_then(Value::as_str) == Some("stack") {
            continue;
        }
        let index = path[depth];
        let siblings = children_mut(holder)?;
        let Some(child) = siblings.get_mut(index) else {
            continue;
        };
        if !is_line(child) {
            continue;
        }
        match children(child).len() {
            0 => {
                siblings.remove(index);
            }
            1 => {
                let size = object_mut(child)?.remove("size");
                let mut only = children_mut(child)?.remove(0);
                let only_object = object_mut(&mut only)?;
                match size {
                    Some(size) => only_object.insert("size".into(), size),
                    None => only_object.remove("size"),
                };
                *child = only;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Pane blocks (terminals and mods) anywhere under `node` (`app:src/layout.rs:733-735`).
fn has_pane(node: &Value) -> bool {
    let content = node.get("content");
    let pane = is_block(node)
        && content.is_some_and(|content| {
            content.get("terminal").is_some_and(Value::is_string)
                || content.get("mod").is_some_and(Value::is_string)
        });
    pane || children(node).iter().any(has_pane)
}

/// `app:src/model.rs:413-433`: a tab left without panes closes, and so does its space.
fn close_tab_without_panes(doc: &mut Value, space: usize, tab: usize) -> Result<(), OpError> {
    let empty = tabs_mut(doc, space)?
        .get(tab)
        .and_then(|tab| tab.get("root"))
        .is_some_and(|root| !has_pane(root));
    if empty {
        remove_tab(doc, space, tab)?;
    }
    Ok(())
}

/// `app:src/model.rs:436-451`: removing a space's last tab removes the space.
fn remove_tab(doc: &mut Value, space: usize, tab: usize) -> Result<(), OpError> {
    let tabs = tabs_mut(doc, space)?;
    if tab >= tabs.len() {
        return Err(gone("the tab moved".into()));
    }
    tabs.remove(tab);
    if tabs.is_empty() {
        spaces_mut(doc)?.remove(space);
    }
    Ok(())
}

/// A tab as herdr-app makes one (`app:src/model.rs:110-126`): a row root with the tab's id.
fn new_tab(tab: &str, name: &str, pane: Value) -> Value {
    json!({
        "id": tab,
        "name": name.trim(),
        "root": {"id": tab, "type": "row", "children": [pane]},
    })
}

/// `app:src/model.rs:319-329`: after the given tab (the selected one there), else last.
fn insert_tab(
    doc: &mut Value,
    space_idx: usize,
    tab: Value,
    after: Option<&str>,
) -> Result<(), OpError> {
    let space = object_mut(
        spaces_mut(doc)?
            .get_mut(space_idx)
            .ok_or_else(|| gone("the space moved".into()))?,
    )?;
    let tabs = space
        .entry("tabs")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| refused("the space's tabs are not a list".into()))?;
    let at = after
        .and_then(|after| tabs.iter().position(|tab| node_id(tab) == Some(after)))
        .map_or(tabs.len(), |index| index + 1);
    tabs.insert(at, tab);
    Ok(())
}

/// `app:src/model.rs:393-410`: both panes in one tab; they trade places, sizes stay with the
/// places (`app:src/layout.rs:902-920`).
fn swap_panes(doc: &mut Value, pane: &str, target: &str) -> Result<(), OpError> {
    if pane == target {
        return Err(refused("a pane cannot swap with itself".into()));
    }
    let a = find_node(doc, pane)?;
    let b = find_node(doc, target)?;
    if (a.space, a.tab) != (b.space, b.tab) {
        return Err(refused(format!("{target} is in another tab")));
    }
    if !is_block(node_at(doc, &a)?) || !is_block(node_at(doc, &b)?) {
        return Err(refused("only panes swap".into()));
    }
    let root = root_mut(doc, a.space, a.tab)?;
    swap_in(root, &a.path, &b.path)
}

fn swap_in(root: &mut Value, a: &[usize], b: &[usize]) -> Result<(), OpError> {
    let mut first = descend(root, a)?.clone();
    let mut second = descend(root, b)?.clone();
    let first_size = object_mut(&mut first)?.remove("size");
    let second_size = object_mut(&mut second)?.remove("size");
    for (node, size) in [(&mut second, first_size), (&mut first, second_size)] {
        if let Some(size) = size {
            object_mut(node)?.insert("size".into(), size);
        }
    }
    *descend(root, a)? = second;
    *descend(root, b)? = first;
    Ok(())
}

/// `app:src/model.rs:362-391`: the source leaves its slot (which collapses), loses its size and
/// splits the target along the edge's axis.
/// Across tabs the source's old tab closes when no pane is left in it.
fn move_pane(
    doc: &mut Value,
    pane: &str,
    target: &str,
    edge: Edge,
    container: &str,
) -> Result<(), OpError> {
    if pane == target {
        return Err(refused("a pane cannot move beside itself".into()));
    }
    let source = find_node(doc, pane)?;
    let destination = find_node(doc, target)?;
    if !is_block(node_at(doc, &source)?) || !is_block(node_at(doc, &destination)?) {
        return Err(refused("only panes move".into()));
    }
    let mut moved = remove_node(doc, &source)?;
    object_mut(&mut moved)?.remove("size");
    if (source.space, source.tab) != (destination.space, destination.tab) {
        close_tab_without_panes(doc, source.space, source.tab)?;
    }
    // Removals shift indices; find the target again.
    let destination = find_node(doc, target)?;
    let axis = match edge {
        Edge::Right => Axis::Row,
        Edge::Bottom => Axis::Column,
    };
    split(doc, &destination, axis, moved, container, None)
}

/// The node with this id anywhere in the document's tab trees.
/// The space with this id, if the document has it.
pub(crate) fn find_space_value<'a>(doc: &'a Value, id: &str) -> Option<&'a Value> {
    spaces(doc).iter().find(|space| node_id(space) == Some(id))
}

pub(crate) fn find_node_value<'a>(doc: &'a Value, id: &str) -> Option<&'a Value> {
    let place = find_node(doc, id).ok()?;
    node_at(doc, &place).ok()
}

/// Every terminal address under a node, floating blocks included.
pub(crate) fn terminal_addresses(node: &Value, out: &mut Vec<String>) {
    if let Some(address) = node
        .get("content")
        .and_then(|content| content.get("terminal"))
        .and_then(Value::as_str)
    {
        out.push(address.to_owned());
    }
    for float in node
        .get("floating")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        if let Some(address) = float
            .get("content")
            .and_then(|content| content.get("terminal"))
            .and_then(Value::as_str)
        {
            out.push(address.to_owned());
        }
    }
    for child in children(node) {
        terminal_addresses(child, out);
    }
}

/// The terminals a closing pane, tab or space ends, as herdr-app's close does.
pub(crate) fn terminals_closed_by(doc: &Value, intent: &Intent) -> Vec<String> {
    let mut out = Vec::new();
    match intent {
        Intent::ClosePane { pane } => {
            if let Ok(node) = find_node(doc, pane).and_then(|place| node_at(doc, &place)) {
                terminal_addresses(node, &mut out);
            }
        }
        Intent::CloseTab { tab } => {
            if let Ok((space, tab)) = tab_index(doc, tab) {
                if let Some(root) = tabs(&spaces(doc)[space])
                    .get(tab)
                    .and_then(|tab| tab.get("root"))
                {
                    terminal_addresses(root, &mut out);
                }
            }
        }
        Intent::CloseSpace { space } => {
            if let Ok(space) = space_index(doc, space) {
                for tab in tabs(&spaces(doc)[space]) {
                    if let Some(root) = tab.get("root") {
                        terminal_addresses(root, &mut out);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Every terminal address in the document.
pub(crate) fn all_terminals(doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for space in spaces(doc) {
        for tab in tabs(space) {
            if let Some(root) = tab.get("root") {
                terminal_addresses(root, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_layout::validate::validate;
    use std::collections::HashSet;

    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/herdr-app-layout-round-trip.json"
        ))
        .unwrap()
    }

    fn applied(intent: Intent) -> Value {
        let mut doc = fixture();
        intent.apply(&mut doc).unwrap();
        dump(&intent, &doc);
        doc
    }

    /// Saves each result for a check with herdr-app's own decoder.
    fn dump(intent: &Intent, doc: &Value) {
        let Some(dir) = std::env::var_os("HERDR_TEST_DUMP_LAYOUTS") else {
            return;
        };
        let name = format!("{intent:?}")
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(60)
            .collect::<String>();
        let path = std::path::Path::new(&dir).join(format!("{name}.json"));
        std::fs::write(path, serde_json::to_vec_pretty(doc).unwrap()).unwrap();
    }

    fn node<'a>(doc: &'a Value, id: &str) -> &'a Value {
        find_node_value(doc, id).unwrap_or_else(|| panic!("no node {id}"))
    }

    fn ids_under(node: &Value, out: &mut HashSet<String>) {
        if let Some(id) = node_id(node) {
            out.insert(id.to_owned());
        }
        for child in children(node) {
            ids_under(child, out);
        }
    }

    /// Every node whose subtree holds no touched id is unchanged, as are the document's,
    /// spaces' and tabs' own fields outside `spaces`, `tabs` and `root`; unknown keys at
    /// every level survive; the validator accepts the result.
    fn assert_only_touched(before: &Value, after: &Value, touched: &[&str]) {
        assert_eq!(validate(after), Ok(()), "{after:#}");
        let touched: HashSet<&str> = touched.iter().copied().collect();
        let without = |value: &Value, key: &str| {
            let mut value = value.clone();
            if let Some(object) = value.as_object_mut() {
                object.remove(key);
            }
            value
        };
        assert_eq!(without(before, "spaces"), without(after, "spaces"));
        for space in spaces(before) {
            let Some(id) = node_id(space) else { continue };
            if let Some(after_space) = spaces(after).iter().find(|s| node_id(s) == Some(id)) {
                if !touched.contains(id) {
                    assert_eq!(
                        without(space, "tabs"),
                        without(after_space, "tabs"),
                        "space {id}"
                    );
                }
            }
            for tab in tabs(space) {
                let Some(tab_id) = node_id(tab) else { continue };
                let Some((s, t)) = tab_index(after, tab_id).ok() else {
                    continue;
                };
                let after_tab = &tabs(&spaces(after)[s])[t];
                if !touched.contains(tab_id) {
                    assert_eq!(
                        without(tab, "root"),
                        without(after_tab, "root"),
                        "tab {tab_id}"
                    );
                }
                let mut stack = vec![tab.get("root").cloned().unwrap_or(Value::Null)];
                while let Some(current) = stack.pop() {
                    let mut ids = HashSet::new();
                    ids_under(&current, &mut ids);
                    if ids.iter().any(|id| touched.contains(id.as_str())) {
                        stack.extend(children(&current).iter().cloned());
                        continue;
                    }
                    if let Some(id) = node_id(&current) {
                        if let Some(found) = find_node_value(after, id) {
                            assert_eq!(&current, found, "node {id} changed");
                        }
                    }
                }
            }
        }
    }

    fn weight_of(node: &Value) -> Option<f64> {
        node.get("size")?.get("weight")?.as_f64()
    }

    fn child_ids(node: &Value) -> Vec<&str> {
        children(node).iter().filter_map(node_id).collect()
    }

    fn split(target: &str, axis: Axis) -> Intent {
        Intent::SplitPane {
            target: target.into(),
            axis,
            pane: "pn".into(),
            container: "sn".into(),
            address: "t9".into(),
            ratio: None,
        }
    }

    #[test]
    fn a_split_along_the_parent_axis_inserts_after_the_target_and_halves_its_share() {
        let before = fixture();
        let after = applied(split("p1", Axis::Row));
        assert_eq!(child_ids(node(&after, "tb1")), vec!["p1", "pn", "c1"]);
        assert_eq!(weight_of(node(&after, "p1")), Some(0.25));
        assert_eq!(weight_of(node(&after, "pn")), Some(0.25));
        assert_eq!(node(&after, "pn")["content"]["terminal"], "t9");
        let mut p1 = node(&before, "p1").clone();
        p1["size"] = json!({"weight": 0.25});
        assert_eq!(node(&after, "p1"), &p1, "only the size changed");
        assert_only_touched(&before, &after, &["tb1", "p1", "pn"]);
    }

    #[test]
    fn a_split_across_the_parent_axis_wraps_the_target_with_its_slot_size() {
        let before = fixture();
        let after = applied(split("p1", Axis::Column));
        assert_eq!(child_ids(node(&after, "tb1")), vec!["sn", "c1"]);
        let wrapper = node(&after, "sn");
        assert_eq!(wrapper["type"], "column");
        assert_eq!(weight_of(wrapper), Some(0.5));
        assert_eq!(child_ids(wrapper), vec!["p1", "pn"]);
        assert!(node(&after, "p1").get("size").is_none());
        assert!(node(&after, "pn").get("size").is_none());
        assert_eq!(node(&after, "p1")["future_node_key"], json!({"x": 1}));
        assert_only_touched(&before, &after, &["tb1", "p1", "pn", "sn"]);
    }

    #[test]
    fn a_fixed_size_target_keeps_its_px_size_when_split() {
        let before = fixture();
        let after = applied(split("p2", Axis::Column));
        assert_eq!(node(&after, "p2")["size"], json!({"px": 240}));
        assert_eq!(weight_of(node(&after, "pn")), Some(0.5));
        assert_eq!(child_ids(node(&after, "c1"))[..2], ["p2", "pn"]);
        assert_only_touched(&before, &after, &["c1", "p2", "pn"]);
    }

    fn place(target: &str, address: &str) -> Intent {
        Intent::PlaceTerminal {
            target: target.into(),
            axis: Axis::Row,
            pane: "pn".into(),
            container: "sn".into(),
            address: address.into(),
        }
    }

    #[test]
    fn placing_a_terminal_splits_the_target_and_keeps_everything_else() {
        let before = fixture();
        let after = applied(place("p1", "t9"));
        assert_eq!(child_ids(node(&after, "tb1")), vec!["p1", "pn", "c1"]);
        assert_eq!(node(&after, "pn")["content"], json!({"terminal": "t9"}));
        assert_eq!(weight_of(node(&after, "pn")), Some(0.25));
        assert_eq!(node(&after, "p1")["future_node_key"], json!({"x": 1}));
        assert_eq!(after["future_top_level"], before["future_top_level"]);
        assert_only_touched(&before, &after, &["tb1", "p1", "pn"]);
    }

    #[test]
    fn placing_a_terminal_already_in_the_layout_is_refused() {
        let mut doc = fixture();
        let placed = all_terminals(&doc);
        let address = placed.first().cloned().unwrap();
        let before = doc.clone();
        let result = place("p1", &address).apply(&mut doc);
        assert!(matches!(result, Err(OpError::Refused(_))), "{result:?}");
        assert_eq!(doc, before);
        assert!(
            place("p1", "t9").new_terminal().is_none(),
            "never killed on failure"
        );
        assert!(matches!(
            place("gone", "t9").apply(&mut fixture()),
            Err(OpError::Gone(_))
        ));
    }

    #[test]
    fn a_split_with_a_ratio_shares_the_slot_that_way() {
        let mut doc = fixture();
        let mut intent = split("p1", Axis::Row);
        if let Intent::SplitPane { ratio, .. } = &mut intent {
            *ratio = Some(0.75);
        }
        intent.apply(&mut doc).unwrap();
        assert_eq!(weight_of(node(&doc, "p1")), Some(0.375));
        assert_eq!(weight_of(node(&doc, "pn")), Some(0.125));
    }

    #[test]
    fn closing_gives_the_share_to_the_neighbour_before_else_after() {
        let before = fixture();
        let after = applied(Intent::ClosePane { pane: "p1".into() });
        assert_eq!(child_ids(node(&after, "tb1")), vec!["c1"]);
        assert_eq!(weight_of(node(&after, "c1")), Some(1.0));
        assert_only_touched(&before, &after, &["tb1", "p1", "c1"]);

        let after = applied(Intent::ClosePane { pane: "p3".into() });
        assert_eq!(
            node(&after, "p2"),
            node(&before, "p2"),
            "a px neighbour takes no share"
        );
        assert_eq!(child_ids(node(&after, "c1")), vec!["p2", "st1", "p6", "p7"]);
        assert_only_touched(&before, &after, &["c1", "p3"]);
    }

    #[test]
    fn closing_collapses_single_child_containers_on_its_path_only() {
        let mut doc = json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [
                {"id": "a", "type": "block", "content": {"terminal": "t1"}},
                {"id": "c", "type": "column", "size": {"weight": 2}, "children": [
                    {"id": "b", "type": "block", "content": {"terminal": "t2"}, "size": {"weight": 1}},
                    {"id": "d", "type": "block", "content": {"terminal": "t3"}}]},
                {"id": "lone", "type": "column", "children": [
                    {"id": "e", "type": "block", "content": {"terminal": "t4"}}]}]}}]}]});
        Intent::ClosePane { pane: "d".into() }
            .apply(&mut doc)
            .unwrap();
        let root = &doc["spaces"][0]["tabs"][0]["root"];
        assert_eq!(child_ids(root), vec!["a", "b", "lone"]);
        assert_eq!(
            root["children"][1]["size"],
            json!({"weight": 2}),
            "b takes c's slot size"
        );
        assert_eq!(
            child_ids(&root["children"][2]),
            vec!["e"],
            "foreign containers stay"
        );
        assert_eq!(validate(&doc), Ok(()));
    }

    #[test]
    fn closing_the_last_pane_closes_the_tab_then_the_space() {
        let before = fixture();
        let after = applied(Intent::ClosePane { pane: "p8".into() });
        assert!(tab_index(&after, "tb2").is_err());
        assert_eq!(tabs(&spaces(&after)[0]).len(), 1);
        assert_only_touched(&before, &after, &["tb2", "p8"]);

        let mut doc = json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [
                {"id": "a", "type": "block", "content": {"terminal": "t1"}}]}}]}, {"id": "s2"}]});
        Intent::ClosePane { pane: "a".into() }
            .apply(&mut doc)
            .unwrap();
        assert_eq!(doc, json!({"spaces": [{"id": "s2"}]}));
    }

    #[test]
    fn renaming_trims_and_an_empty_name_removes_the_title() {
        let before = fixture();
        let rename = |title: &str| Intent::RenamePane {
            pane: "p1".into(),
            title: title.into(),
        };
        let after = applied(rename("  web  "));
        assert_eq!(node(&after, "p1")["title"], "web");
        assert_only_touched(&before, &after, &["p1"]);
        let after = applied(rename(" "));
        assert!(node(&after, "p1").get("title").is_none());
        let mut doc = fixture();
        assert!(matches!(
            Intent::RenamePane {
                pane: "c1".into(),
                title: "x".into()
            }
            .apply(&mut doc),
            Err(OpError::Refused(_))
        ));
    }

    #[test]
    fn swapping_trades_places_and_sizes_stay_with_the_places() {
        let before = fixture();
        let after = applied(Intent::SwapPanes {
            pane: "p2".into(),
            target: "p3".into(),
        });
        let column = node(&after, "c1");
        assert_eq!(child_ids(column)[..2], ["p3", "p2"]);
        assert_eq!(column["children"][0]["size"], json!({"px": 240}));
        assert!(column["children"][1].get("size").is_none());
        assert_eq!(column["children"][1]["content"]["future"], 1);
        assert_only_touched(&before, &after, &["c1", "p2", "p3"]);

        let mut doc = fixture();
        let cross = Intent::SwapPanes {
            pane: "p1".into(),
            target: "p8".into(),
        };
        assert!(matches!(cross.apply(&mut doc), Err(OpError::Refused(_))));
    }

    #[test]
    fn moving_within_a_tab_leaves_the_old_slot_and_splits_the_target() {
        let before = fixture();
        let after = applied(Intent::MovePane {
            pane: "p1".into(),
            target: "p3".into(),
            edge: Edge::Bottom,
            container: "sn".into(),
        });
        assert_eq!(child_ids(node(&after, "tb1")), vec!["c1"]);
        assert_eq!(
            child_ids(node(&after, "c1")),
            vec!["p2", "p3", "p1", "st1", "p6", "p7"]
        );
        assert_eq!(weight_of(node(&after, "p3")), Some(0.5));
        assert_eq!(weight_of(node(&after, "p1")), Some(0.5));
        assert_eq!(node(&after, "p1")["future_node_key"], json!({"x": 1}));
        assert_only_touched(&before, &after, &["tb1", "c1", "p1", "p3"]);
    }

    #[test]
    fn moving_across_tabs_closes_the_emptied_tab() {
        let before = fixture();
        let after = applied(Intent::MovePane {
            pane: "p8".into(),
            target: "p1".into(),
            edge: Edge::Right,
            container: "sn".into(),
        });
        assert!(tab_index(&after, "tb2").is_err());
        assert_eq!(child_ids(node(&after, "tb1")), vec!["p1", "p8", "c1"]);
        assert_only_touched(&before, &after, &["tb1", "tb2", "p1", "p8"]);
    }

    #[test]
    fn moving_to_a_new_tab_or_space_carries_the_node() {
        let before = fixture();
        let after = applied(Intent::MovePaneToNewTab {
            pane: "p2".into(),
            space: "s1".into(),
            tab: "tbn".into(),
            name: "moved".into(),
            after: Some("tb1".into()),
        });
        let names: Vec<_> = tabs(&spaces(&after)[0])
            .iter()
            .filter_map(node_id)
            .collect();
        assert_eq!(names, vec!["tb1", "tbn", "tb2"]);
        let moved = node(&after, "p2");
        assert!(moved.get("size").is_none());
        assert_eq!(moved["content"], json!({"terminal": "t6", "future": 1}));
        assert_only_touched(&before, &after, &["c1", "p2", "tbn"]);

        let after = applied(Intent::MovePaneToNewSpace {
            pane: "p8".into(),
            space: "spn".into(),
            name: "new".into(),
            folder: "/tmp".into(),
            tab: "tbn".into(),
        });
        let ids: Vec<_> = spaces(&after).iter().filter_map(node_id).collect();
        assert_eq!(ids, vec!["s1", "s2", "spn"]);
        assert_eq!(child_ids(node(&after, "tbn")), vec!["p8"]);
        assert_only_touched(&before, &after, &["tb2", "p8", "spn", "tbn"]);
    }

    #[test]
    fn a_resize_sets_only_the_named_weights() {
        let before = fixture();
        let after = applied(Intent::Resize {
            container: "tb1".into(),
            weights: vec![("p1".into(), 0.75), ("c1".into(), 0.25)],
        });
        assert_eq!(weight_of(node(&after, "p1")), Some(0.75));
        assert_eq!(weight_of(node(&after, "c1")), Some(0.25));
        assert_only_touched(&before, &after, &["tb1", "p1", "c1"]);

        let mut doc = fixture();
        let fixed = Intent::Resize {
            container: "c1".into(),
            weights: vec![("p2".into(), 0.5)],
        };
        assert!(matches!(fixed.apply(&mut doc), Err(OpError::Refused(_))));
    }

    #[test]
    fn tab_intents_add_rename_move_and_close() {
        let before = fixture();
        let after = applied(Intent::NewTab {
            space: "s1".into(),
            tab: "tbn".into(),
            name: " new ".into(),
            pane: "pn".into(),
            address: "t9".into(),
            after: Some("tb1".into()),
        });
        let tab = &tabs(&spaces(&after)[0])[1];
        assert_eq!(
            tab,
            &json!({"id": "tbn", "name": "new", "root": {"id": "tbn", "type": "row",
                "children": [{"id": "pn", "type": "block", "content": {"terminal": "t9"}}]}})
        );
        assert_only_touched(&before, &after, &["tbn"]);

        let after = applied(Intent::RenameTab {
            tab: "tb1".into(),
            name: "main".into(),
        });
        assert_eq!(tabs(&spaces(&after)[0])[0]["name"], "main");
        assert_eq!(tabs(&spaces(&after)[0])[0]["pinned"], true);
        assert_only_touched(&before, &after, &["tb1"]);

        let after = applied(Intent::MoveTab {
            tab: "tb1".into(),
            index: 9,
        });
        let ids: Vec<_> = tabs(&spaces(&after)[0])
            .iter()
            .filter_map(node_id)
            .collect();
        assert_eq!(ids, vec!["tb2", "tb1"]);
        assert_only_touched(&before, &after, &[]);

        let after = applied(Intent::CloseTab { tab: "tb2".into() });
        assert_eq!(tabs(&spaces(&after)[0]).len(), 1);
        assert_only_touched(&before, &after, &["tb2"]);
        let after = applied(Intent::CloseTab { tab: "tb1".into() });
        let mut once = after.clone();
        Intent::CloseTab { tab: "tb2".into() }
            .apply(&mut once)
            .unwrap();
        assert_eq!(spaces(&once).len(), 1, "the space closes with its last tab");
    }

    #[test]
    fn space_intents_add_rename_move_and_close() {
        let before = fixture();
        let after = applied(Intent::RenameSpace {
            space: "s1".into(),
            name: "work".into(),
        });
        assert_eq!(spaces(&after)[0]["name"], "work");
        assert_eq!(
            spaces(&after)[0]["herdr_tui"],
            json!({"worktree": {"key": "k"}})
        );
        assert_only_touched(&before, &after, &["s1"]);

        let after = applied(Intent::MoveSpace {
            space: "s2".into(),
            index: 0,
        });
        let ids: Vec<_> = spaces(&after).iter().filter_map(node_id).collect();
        assert_eq!(ids, vec!["s2", "s1"]);
        assert_only_touched(&before, &after, &[]);

        let after = applied(Intent::CloseSpace { space: "s1".into() });
        assert_eq!(spaces(&after).len(), 1);
        assert_eq!(after["future_top_level"], json!({"anything": [1, 2, 3]}));

        let after = applied(Intent::NewSpace {
            space: "spn".into(),
            name: "n".into(),
            folder: "/tmp".into(),
            tab: "tbn".into(),
            pane: "pn".into(),
            address: "t9".into(),
        });
        assert_eq!(spaces(&after).len(), 3);
        assert_only_touched(&before, &after, &["spn"]);

        let mut empty = Value::Null;
        Intent::NewSpace {
            space: "spn".into(),
            name: String::new(),
            folder: String::new(),
            tab: "tbn".into(),
            pane: "pn".into(),
            address: "t1".into(),
        }
        .apply(&mut empty)
        .unwrap();
        assert_eq!(validate(&empty), Ok(()));
        assert_eq!(spaces(&empty).len(), 1);
    }

    #[test]
    fn intents_on_missing_targets_are_gone_and_change_nothing_they_name() {
        let gone = [
            split("nope", Axis::Row),
            Intent::ClosePane {
                pane: "nope".into(),
            },
            Intent::RenameTab {
                tab: "nope".into(),
                name: String::new(),
            },
            Intent::CloseSpace {
                space: "nope".into(),
            },
            Intent::Resize {
                container: "tb1".into(),
                weights: vec![("nope".into(), 1.0)],
            },
        ];
        for intent in gone {
            let mut doc = fixture();
            assert!(
                matches!(intent.apply(&mut doc), Err(OpError::Gone(_))),
                "{intent:?}"
            );
        }
    }

    #[test]
    fn closes_name_every_terminal_they_end() {
        let doc = fixture();
        let mut tab = terminals_closed_by(&doc, &Intent::CloseTab { tab: "tb1".into() });
        tab.sort();
        assert_eq!(tab, vec!["t5", "t6", "t7", "t8"]);
        assert_eq!(
            terminals_closed_by(&doc, &Intent::ClosePane { pane: "p2".into() }),
            vec!["t6"]
        );
        assert_eq!(all_terminals(&doc).len(), 4);
    }

    #[test]
    fn fresh_ids_follow_herdr_app_and_weights_round_trip_through_f32() {
        let id = fresh_id("p");
        assert_eq!(id.len(), 33);
        assert!(id[1..].chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(fresh_id("p"), fresh_id("p"));
        let value = weight_value(0.1);
        assert_eq!(value.as_f64().map(|weight| weight as f32), Some(0.1));
    }
}
