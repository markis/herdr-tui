//! After a stop that ended every pane, brings back the layout herdr had then: blocks still
//! in the document get a fresh shell in place, and spaces, tabs and blocks herdr-app pruned
//! meanwhile are recreated from the copy saved at the stop.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::ops::fresh_id;

/// A saved terminal block that needs a fresh shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviveBlock {
    pub space: String,
    pub tab: String,
    pub node: String,
    /// The address the block held when herdr stopped.
    pub saved_address: String,
    /// The block was gone from the document and is recreated.
    pub recreated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RevivePlan {
    /// The current document with pruned nodes recreated; revived blocks still hold their
    /// saved addresses until `set_addresses` replaces them.
    pub doc: Value,
    pub blocks: Vec<ReviveBlock>,
    pub recreated_spaces: Vec<String>,
    pub recreated_tabs: Vec<String>,
}

struct Ctx {
    /// Every id in the current document: such a node survives and is never recreated.
    present: HashSet<String>,
    used: HashSet<String>,
    /// Saved id → the id a recreated node got because its own was taken.
    renamed: HashMap<String, String>,
}

impl Ctx {
    fn claim(&mut self, id: &str, prefix: &str) -> String {
        if self.used.insert(id.to_owned()) {
            return id.to_owned();
        }
        let fresh = fresh_id(prefix);
        self.used.insert(fresh.clone());
        self.renamed.insert(id.to_owned(), fresh.clone());
        fresh
    }

    fn current_id<'a>(&'a self, saved: &'a str) -> &'a str {
        self.renamed.get(saved).map_or(saved, String::as_str)
    }
}

/// Plans the revival of `saved` (the document as applied when herdr stopped) into `current`.
/// Terminals in `live` still run and are left as they are.
pub(crate) fn plan(saved: &Value, current: &Value, live: &HashSet<String>) -> RevivePlan {
    let mut doc = match current {
        Value::Object(_) => current.clone(),
        _ => json!({}),
    };
    if !doc.get("spaces").is_some_and(Value::is_array) {
        doc["spaces"] = json!([]);
    }
    let mut present = HashSet::new();
    collect_ids(&doc, &mut present);
    let mut ctx = Ctx {
        used: present.clone(),
        present,
        renamed: HashMap::new(),
    };
    let mut recreated_spaces = Vec::new();
    let mut recreated_tabs = Vec::new();
    let saved_spaces = list(saved, "spaces");
    for (index, saved_space) in saved_spaces.iter().enumerate() {
        let Some(space_id) = id(saved_space) else {
            continue;
        };
        let Some(spaces) = doc.get_mut("spaces").and_then(Value::as_array_mut) else {
            break;
        };
        if let Some(pos) = position(spaces, space_id) {
            restore_tabs(saved_space, &mut spaces[pos], &mut ctx, &mut recreated_tabs);
            continue;
        }
        if ctx.present.contains(space_id) {
            continue;
        }
        if let Some(space) = materialize_space(saved_space, &mut ctx, &mut recreated_tabs) {
            let at = insert_position(spaces, saved_spaces, index, &ctx);
            recreated_spaces.push(id(&space).unwrap_or_default().to_owned());
            spaces.insert(at, space);
        }
    }
    let blocks = blocks_to_revive(saved, &doc, &ctx, live);
    RevivePlan {
        doc,
        blocks,
        recreated_spaces,
        recreated_tabs,
    }
}

/// Puts the new addresses on the blocks named in `addresses` (node id → address).
pub(crate) fn set_addresses(doc: &mut Value, addresses: &HashMap<String, String>) {
    fn walk(node: &mut Value, addresses: &HashMap<String, String>) {
        if let Some(address) = id(node).and_then(|id| addresses.get(id)).cloned() {
            if let Some(content) = node
                .get_mut("content")
                .filter(|c| c.get("terminal").is_some())
            {
                content["terminal"] = Value::String(address);
            }
        }
        for key in ["children", "floating"] {
            if let Some(nodes) = node.get_mut(key).and_then(Value::as_array_mut) {
                for child in nodes {
                    walk(child, addresses);
                }
            }
        }
    }
    for space in doc
        .get_mut("spaces")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        for tab in space
            .get_mut("tabs")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(root) = tab.get_mut("root") {
                walk(root, addresses);
            }
        }
    }
}

/// Terminal blocks (by node id) whose address is in `known` but not in `live`: panes herdr
/// had whose program is gone.
pub(crate) fn dead_blocks(
    doc: &Value,
    known: &HashSet<String>,
    live: &HashSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for_each_terminal(doc, &mut |_, _, node, address| {
        if known.contains(address) && !live.contains(address) {
            if let Some(id) = id(node) {
                out.push(id.to_owned());
            }
        }
    });
    out
}

fn restore_tabs(saved: &Value, current: &mut Value, ctx: &mut Ctx, recreated: &mut Vec<String>) {
    let saved_tabs = list(saved, "tabs");
    if !current.get("tabs").is_some_and(Value::is_array) {
        current["tabs"] = json!([]);
    }
    for (index, saved_tab) in saved_tabs.iter().enumerate() {
        let Some(tab_id) = id(saved_tab) else {
            continue;
        };
        let Some(tabs) = current.get_mut("tabs").and_then(Value::as_array_mut) else {
            return;
        };
        if let Some(pos) = position(tabs, tab_id) {
            if let (Some(saved_root), Some(root)) =
                (saved_tab.get("root"), tabs[pos].get_mut("root"))
            {
                restore_children(saved_root, root, ctx);
            }
            continue;
        }
        if ctx.present.contains(tab_id) {
            continue;
        }
        if let Some(tab) = materialize_tab(saved_tab, ctx) {
            let at = insert_position(tabs, saved_tabs, index, ctx);
            recreated.push(id(&tab).unwrap_or_default().to_owned());
            tabs.insert(at, tab);
        }
    }
}

/// Recreates the saved children missing from `current` (same id as `saved`), in saved order
/// next to the children that survive.
fn restore_children(saved: &Value, current: &mut Value, ctx: &mut Ctx) {
    let saved_children = list(saved, "children");
    let mut changed = false;
    for (index, saved_child) in saved_children.iter().enumerate() {
        let Some(child_id) = id(saved_child) else {
            continue;
        };
        let Some(kids) = current.get_mut("children").and_then(Value::as_array_mut) else {
            return;
        };
        if let Some(pos) = position(kids, child_id) {
            if is_container(saved_child) && is_container(&kids[pos]) {
                restore_children(saved_child, &mut kids[pos], ctx);
            }
            continue;
        }
        if ctx.present.contains(child_id) {
            continue;
        }
        if let Some(node) = materialize(saved_child, kids, ctx) {
            let at = insert_position(kids, saved_children, index, ctx);
            kids.insert(at, node);
            changed = true;
        }
    }
    if !changed {
        return;
    }
    // With only saved children left, the saved weights apply again.
    let sizes: HashMap<&str, Option<&Value>> = saved_children
        .iter()
        .filter_map(|child| Some((ctx.current_id(id(child)?), child.get("size"))))
        .collect();
    if let Some(kids) = current.get_mut("children").and_then(Value::as_array_mut) {
        if !kids.is_empty()
            && kids
                .iter()
                .all(|kid| id(kid).is_some_and(|id| sizes.contains_key(id)))
        {
            for kid in kids.iter_mut() {
                let size = id(kid).and_then(|id| sizes.get(id).copied().flatten().cloned());
                set_size(kid, size);
            }
        }
    }
}

/// Builds a node missing from the document. Survivors that herdr-app's collapse moved up into
/// the nearest surviving container (`pull`) are taken back into it.
fn materialize(saved: &Value, pull: &mut Vec<Value>, ctx: &mut Ctx) -> Option<Value> {
    let saved_id = id(saved)?;
    if let Some(pos) = position(pull, saved_id) {
        let mut node = pull.remove(pos);
        set_size(&mut node, saved.get("size").cloned());
        if is_container(saved) && is_container(&node) {
            restore_children(saved, &mut node, ctx);
        }
        return Some(node);
    }
    if ctx.present.contains(saved_id) {
        return None;
    }
    if !is_container(saved) {
        // Only terminal blocks are pruned by herdr-app; another missing block was closed.
        saved.get("content")?.get("terminal")?;
        let mut node = saved.clone();
        node["id"] = Value::String(ctx.claim(saved_id, "p"));
        return Some(node);
    }
    let mut kids: Vec<Value> = list(saved, "children")
        .iter()
        .filter_map(|child| materialize(child, pull, ctx))
        .collect();
    let is_stack = saved.get("type").and_then(Value::as_str) == Some("stack");
    match kids.len() {
        0 => None,
        1 if !is_stack => {
            let mut only = kids.pop()?;
            set_size(&mut only, saved.get("size").cloned());
            Some(only)
        }
        _ => {
            let mut node = saved.clone();
            node["id"] = Value::String(ctx.claim(saved_id, "s"));
            node["children"] = Value::Array(kids);
            Some(node)
        }
    }
}

fn materialize_tab(saved: &Value, ctx: &mut Ctx) -> Option<Value> {
    let saved_id = id(saved)?;
    let saved_root = saved.get("root")?;
    let mut none = Vec::new();
    let kids: Vec<Value> = list(saved_root, "children")
        .iter()
        .filter_map(|child| materialize(child, &mut none, ctx))
        .collect();
    if kids.is_empty() {
        return None;
    }
    // herdr-app's tab root is a row whose id is the tab id.
    let tab_id = ctx.claim(saved_id, "tb");
    let mut root = saved_root.clone();
    root["id"] = Value::String(tab_id.clone());
    root["children"] = Value::Array(kids);
    let mut tab = saved.clone();
    tab["id"] = Value::String(tab_id);
    tab["root"] = root;
    Some(tab)
}

fn materialize_space(saved: &Value, ctx: &mut Ctx, recreated: &mut Vec<String>) -> Option<Value> {
    let saved_id = id(saved)?;
    let mut tabs = Vec::new();
    for saved_tab in list(saved, "tabs") {
        if id(saved_tab).is_some_and(|id| ctx.present.contains(id)) {
            continue;
        }
        if let Some(tab) = materialize_tab(saved_tab, ctx) {
            recreated.push(id(&tab).unwrap_or_default().to_owned());
            tabs.push(tab);
        }
    }
    if tabs.is_empty() {
        return None;
    }
    let mut space = saved.clone();
    space["id"] = Value::String(ctx.claim(saved_id, "sp"));
    space["tabs"] = Value::Array(tabs);
    Some(space)
}

/// Where the saved node at `index` goes among `current`: after the nearest earlier saved
/// sibling still there, else before the nearest later one, else last.
fn insert_position(current: &[Value], saved: &[Value], index: usize, ctx: &Ctx) -> usize {
    let at = |sibling: &Value| {
        let sibling = ctx.current_id(id(sibling)?);
        position(current, sibling)
    };
    if let Some(pos) = saved[..index].iter().rev().find_map(at) {
        return pos + 1;
    }
    saved
        .get(index + 1..)
        .unwrap_or_default()
        .iter()
        .find_map(at)
        .unwrap_or(current.len())
}

fn blocks_to_revive(
    saved: &Value,
    doc: &Value,
    ctx: &Ctx,
    live: &HashSet<String>,
) -> Vec<ReviveBlock> {
    let mut wanted: HashMap<String, (String, bool)> = HashMap::new();
    for_each_terminal(saved, &mut |_, _, node, address| {
        if live.contains(address) {
            return;
        }
        if let Some(saved_id) = id(node) {
            let recreated = !ctx.present.contains(saved_id);
            wanted.insert(
                ctx.current_id(saved_id).to_owned(),
                (address.to_owned(), recreated),
            );
        }
    });
    let mut out = Vec::new();
    for_each_terminal(doc, &mut |space, tab, node, address| {
        let Some(node_id) = id(node) else {
            return;
        };
        if let Some((saved_address, recreated)) = wanted.get(node_id) {
            // A block another client pointed at a different terminal is left as it is.
            if saved_address == address {
                out.push(ReviveBlock {
                    space: space.to_owned(),
                    tab: tab.to_owned(),
                    node: node_id.to_owned(),
                    saved_address: saved_address.clone(),
                    recreated: *recreated,
                });
            }
        }
    });
    out
}

/// Calls `visit(space, tab, node, address)` for every terminal block, floating ones included.
fn for_each_terminal(doc: &Value, visit: &mut dyn FnMut(&str, &str, &Value, &str)) {
    fn walk(node: &Value, space: &str, tab: &str, visit: &mut dyn FnMut(&str, &str, &Value, &str)) {
        if let Some(address) = node
            .get("content")
            .and_then(|content| content.get("terminal"))
            .and_then(Value::as_str)
        {
            visit(space, tab, node, address);
        }
        for key in ["children", "floating"] {
            for child in list(node, key) {
                walk(child, space, tab, visit);
            }
        }
    }
    for space in list(doc, "spaces") {
        let space_id = id(space).unwrap_or_default();
        for tab in list(space, "tabs") {
            let tab_id = id(tab).unwrap_or_default();
            if let Some(root) = tab.get("root") {
                walk(root, space_id, tab_id, visit);
            }
        }
    }
}

fn collect_ids(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Object(object) => {
            if let Some(id) = object.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    out.insert(id.to_owned());
                }
            }
            for key in ["spaces", "tabs", "root", "children", "floating"] {
                if let Some(child) = object.get(key) {
                    collect_ids(child, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_ids(item, out);
            }
        }
        _ => {}
    }
}

fn set_size(node: &mut Value, size: Option<Value>) {
    let Some(object) = node.as_object_mut() else {
        return;
    };
    match size {
        Some(size) => {
            object.insert("size".into(), size);
        }
        None => {
            object.remove("size");
        }
    }
}

fn is_container(node: &Value) -> bool {
    node.get("children").is_some_and(Value::is_array)
}

fn id(node: &Value) -> Option<&str> {
    node.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn position(nodes: &[Value], wanted: &str) -> Option<usize> {
    nodes.iter().position(|node| id(node) == Some(wanted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_layout::validate::validate;

    fn block(id: &str, address: &str, weight: Option<f64>) -> Value {
        let mut node = json!({"id": id, "type": "block", "content": {"terminal": address}});
        if let Some(weight) = weight {
            node["size"] = json!({"weight": weight});
        }
        node
    }

    fn tab(id: &str, children: Vec<Value>) -> Value {
        json!({"id": id, "name": "", "root": {"id": id, "type": "row", "children": children}})
    }

    fn space(id: &str, tabs: Vec<Value>) -> Value {
        json!({"id": id, "name": id, "folder": "/tmp", "tabs": tabs,
            "herdr_tui": {"worktree": {"key": "repo"}}})
    }

    /// Space `sa`: tab `ta` = row[pa, column sc[pb, pc]], tab `tb` = [pd]; space `sb`: tab `tc` = [pe].
    fn saved() -> Value {
        json!({"spaces": [
            space("sa", vec![
                tab("ta", vec![
                    block("pa", "t1", Some(0.25)),
                    json!({"id": "sc", "type": "column", "size": {"weight": 0.75}, "children": [
                        block("pb", "t2", Some(0.5)), block("pc", "t3", Some(0.5))]}),
                ]),
                tab("tb", vec![block("pd", "t4", None)]),
            ]),
            space("sb", vec![tab("tc", vec![block("pe", "t5", None)])]),
        ]})
    }

    fn revived_nodes(plan: &RevivePlan) -> Vec<(&str, bool)> {
        let mut nodes: Vec<_> = plan
            .blocks
            .iter()
            .map(|block| (block.node.as_str(), block.recreated))
            .collect();
        nodes.sort();
        nodes
    }

    #[test]
    fn every_dead_block_still_in_the_document_is_revived_in_place() {
        let plan = plan(&saved(), &saved(), &HashSet::new());
        assert_eq!(plan.doc, saved(), "nothing is recreated or moved");
        assert_eq!(
            revived_nodes(&plan),
            vec![
                ("pa", false),
                ("pb", false),
                ("pc", false),
                ("pd", false),
                ("pe", false)
            ]
        );
        let pe = plan.blocks.iter().find(|block| block.node == "pe").unwrap();
        assert_eq!((pe.space.as_str(), pe.tab.as_str()), ("sb", "tc"));
        assert_eq!(pe.saved_address, "t5");
    }

    #[test]
    fn a_live_terminal_is_left_running() {
        let live = HashSet::from(["t2".to_owned()]);
        let plan = plan(&saved(), &saved(), &live);
        assert!(!plan.blocks.iter().any(|block| block.node == "pb"));
        assert_eq!(plan.blocks.len(), 4);
    }

    #[test]
    fn a_pruned_block_comes_back_inside_its_collapsed_container() {
        // herdr-app closed pc: the column gave way to pb, which took the column's size.
        let mut current = saved();
        current["spaces"][0]["tabs"][0]["root"]["children"][1] = block("pb", "t2", Some(0.75));
        let mut plan = plan(&saved(), &current, &HashSet::new());
        assert_eq!(plan.doc, saved(), "structure, ids and weights as saved");
        assert!(plan.recreated_spaces.is_empty() && plan.recreated_tabs.is_empty());
        assert!(plan.blocks.contains(&ReviveBlock {
            space: "sa".into(),
            tab: "ta".into(),
            node: "pc".into(),
            saved_address: "t3".into(),
            recreated: true,
        }));
        set_addresses(
            &mut plan.doc,
            &HashMap::from([("pc".to_owned(), "t30".to_owned())]),
        );
        assert_eq!(
            plan.doc["spaces"][0]["tabs"][0]["root"]["children"][1]["children"][1]["content"]
                ["terminal"],
            "t30"
        );
        validate(&plan.doc).unwrap();
    }

    #[test]
    fn a_pruned_first_child_goes_back_before_its_surviving_sibling() {
        let mut current = saved();
        current["spaces"][0]["tabs"][0]["root"]["children"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        let plan = plan(&saved(), &current, &HashSet::new());
        assert_eq!(plan.doc, saved());
    }

    #[test]
    fn a_pruned_tab_is_recreated_in_its_place_with_its_id() {
        let mut current = saved();
        current["spaces"][0]["tabs"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        let plan = plan(&saved(), &current, &HashSet::new());
        assert_eq!(plan.doc, saved());
        assert_eq!(plan.recreated_tabs, vec!["tb".to_owned()]);
        assert!(plan.blocks.iter().any(|b| b.node == "pd" && b.recreated));
    }

    #[test]
    fn a_pruned_space_is_recreated_and_a_foreign_one_left_alone() {
        let foreign = space("sf", vec![tab("tf", vec![block("pf", "t9", None)])]);
        let mut current = saved();
        let spaces = current["spaces"].as_array_mut().unwrap();
        spaces.remove(1);
        spaces.push(foreign.clone());
        let plan = plan(&saved(), &current, &HashSet::new());
        let spaces = plan.doc["spaces"].as_array().unwrap();
        assert_eq!(spaces.len(), 3);
        assert_eq!(
            spaces[1],
            saved()["spaces"][1],
            "same ids, fields and worktree"
        );
        assert_eq!(spaces[2], foreign, "the foreign space is untouched");
        assert_eq!(plan.recreated_spaces, vec!["sb".to_owned()]);
        assert!(
            !plan.blocks.iter().any(|block| block.space == "sf"),
            "a foreign pane is never revived, even with its terminal gone"
        );
    }

    #[test]
    fn everything_pruned_with_a_foreign_space_left_keeps_saved_order_after_it() {
        let foreign = space("sf", vec![tab("tf", vec![block("pf", "t9", None)])]);
        let current = json!({"spaces": [foreign.clone()]});
        let plan = plan(&saved(), &current, &HashSet::new());
        let ids: Vec<_> = plan.doc["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|space| space["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["sf", "sa", "sb"]);
        assert_eq!(plan.blocks.len(), 5);
        validate(&plan.doc).unwrap();
    }

    #[test]
    fn a_foreign_block_in_a_surviving_tab_keeps_its_place() {
        // herdr-app pruned pd and the user added pz; the tab survived through pz.
        let mut current = saved();
        current["spaces"][0]["tabs"][1]["root"]["children"] = json!([block("pz", "t8", None)]);
        let plan = plan(&saved(), &current, &HashSet::from(["t8".to_owned()]));
        let children = plan.doc["spaces"][0]["tabs"][1]["root"]["children"]
            .as_array()
            .unwrap();
        let ids: Vec<_> = children.iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["pz", "pd"]);
    }

    #[test]
    fn a_taken_id_gets_a_fresh_one() {
        // A foreign space now holds a block with the pruned block's id.
        let mut current = saved();
        current["spaces"][1]["tabs"][0]["root"]["children"][0]["id"] = json!("pd");
        current["spaces"][0]["tabs"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        let plan = plan(&saved(), &current, &HashSet::new());
        assert!(
            !plan.recreated_tabs.contains(&"tb".to_owned()),
            "pd survives elsewhere, so its tab has nothing to bring back"
        );
        validate(&plan.doc).unwrap();
    }

    #[test]
    fn dead_blocks_are_the_known_ones_whose_terminal_is_gone() {
        let known: HashSet<String> = ["t1", "t2", "t5"].map(str::to_owned).into();
        let live: HashSet<String> = ["t1"].map(str::to_owned).into();
        let mut dead = dead_blocks(&saved(), &known, &live);
        dead.sort();
        assert_eq!(dead, vec!["pb".to_owned(), "pe".to_owned()]);
    }
}
