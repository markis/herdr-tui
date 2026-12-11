//! Reads herdr-app's `herdr-app` core document into an index the TUI can show.
//!
//! The checks mirror herdr-app's own decoding (`mirror::Document`, `layout::Node`): unknown keys
//! are ignored everywhere, while a value herdr-app could not parse turns only the affected
//! space, tab or node into an "unsupported" placeholder here.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// A document read from core: the value as stored plus what the TUI understood of it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SharedLayout {
    pub raw: Value,
    pub version: u64,
    /// `Err` when the document as a whole cannot be read (not an object, `spaces` not a list).
    pub index: Result<Vec<SpaceView>, String>,
}

impl SharedLayout {
    pub(crate) fn decode(raw: Value, version: u64) -> Self {
        let index = decode_spaces(&raw);
        Self {
            raw,
            version,
            index,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpaceView {
    /// Unique among spaces: the document id, or a position key when the id is empty or repeated.
    pub key: String,
    pub name: String,
    pub folder: String,
    /// Never empty: a space without tabs gets one placeholder tab.
    pub tabs: Vec<TabView>,
    /// herdr's own fields stored in the space.
    pub fields: super::source::SpaceFields,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TabView {
    /// Unique within its space.
    pub key: String,
    pub name: String,
    pub root: Tree,
}

/// herdr's binary split tree, projected from herdr-app's n-ary rows and columns.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tree {
    Leaf(Leaf),
    Split {
        /// A `row`: children side by side.
        horizontal: bool,
        /// Share of the first child.
        ratio: f32,
        first: Box<Tree>,
        second: Box<Tree>,
        /// The row or column this split stands for.
        origin: SplitOrigin,
    },
}

/// Where a binary split comes from: one row or column and the shown children it divides.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct SplitOrigin {
    pub container: String,
    /// Ids of the shown children from the split's first child on, in order.
    pub children: Vec<String>,
}

impl Tree {
    pub(crate) fn leaves(&self) -> Vec<&Leaf> {
        let mut leaves = Vec::new();
        self.collect_leaves(&mut leaves);
        leaves
    }

    fn collect_leaves<'a>(&'a self, leaves: &mut Vec<&'a Leaf>) {
        match self {
            Tree::Leaf(leaf) => leaves.push(leaf),
            Tree::Split { first, second, .. } => {
                first.collect_leaves(leaves);
                second.collect_leaves(leaves);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Leaf {
    /// Unique within its tab: the node id, or a path key when the id is empty or repeated.
    pub key: String,
    pub title: Option<String>,
    pub kind: LeafKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum LeafKind {
    /// A terminal block: the core address, relative to the core holding the document.
    Terminal { address: String },
    /// A block the TUI shows read-only: a mod, agent, context or stack, or an empty tab.
    Placeholder { text: String },
    /// A node herdr-app itself could not parse.
    Unsupported { reason: String },
}

impl LeafKind {
    /// What a pane without a terminal shows.
    pub(crate) fn placeholder_text(&self) -> Option<String> {
        match self {
            LeafKind::Terminal { .. } => None,
            LeafKind::Placeholder { text } => Some(format!("{text}\n\nShown read-only from herdr-app.")),
            LeafKind::Unsupported { reason } => Some(format!(
                "Unsupported herdr-app layout: {reason}\n\nThis part of the layout uses a format herdr cannot read."
            )),
        }
    }
}

const NODE_TYPES: [&str; 4] = ["block", "row", "column", "stack"];
/// Bounds that keep every projected pane visible.
const MIN_RATIO: f32 = 0.05;
const MAX_RATIO: f32 = 0.95;

fn decode_spaces(raw: &Value) -> Result<Vec<SpaceView>, String> {
    let top = match raw {
        // An unwritten document reads as null: no spaces yet.
        Value::Null => return Ok(Vec::new()),
        Value::Object(top) => top,
        _ => return Err("the document is not a JSON object".into()),
    };
    let spaces = match top.get("spaces") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(spaces)) => spaces,
        Some(_) => return Err("\"spaces\" is not a list".into()),
    };
    let mut keys = UniqueKeys::default();
    Ok(spaces
        .iter()
        .enumerate()
        .map(|(index, space)| decode_space(space, index, &mut keys))
        .collect())
}

#[derive(Default)]
struct UniqueKeys(HashSet<String>);

impl UniqueKeys {
    /// The id when it is new and not empty, else a fallback that cannot clash with an id.
    fn claim(&mut self, id: &str, fallback: impl FnOnce() -> String) -> String {
        let key = if id.is_empty() || self.0.contains(id) {
            fallback()
        } else {
            id.to_owned()
        };
        self.0.insert(key.clone());
        key
    }
}

fn decode_space(space: &Value, index: usize, keys: &mut UniqueKeys) -> SpaceView {
    let fallback = || format!("#space{index}");
    let Some(object) = space.as_object() else {
        return SpaceView {
            key: keys.claim("", fallback),
            name: String::new(),
            folder: String::new(),
            tabs: vec![placeholder_tab(unsupported("a space is not a JSON object"))],
            fields: Default::default(),
        };
    };
    let fields = (
        string_field(object, "id"),
        string_field(object, "name"),
        string_field(object, "folder"),
    );
    let (id, name, folder) = match fields {
        (Ok(id), Ok(name), Ok(folder)) => (id, name, folder),
        (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
            let id = string_field(object, "id").unwrap_or_default();
            return SpaceView {
                key: keys.claim(&id, fallback),
                name: String::new(),
                folder: String::new(),
                tabs: vec![placeholder_tab(unsupported(&format!("space {err}")))],
                fields: Default::default(),
            };
        }
    };
    let key = keys.claim(&id, fallback);
    let tabs = match object.get("tabs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(tabs)) => {
            let mut tab_keys = UniqueKeys::default();
            tabs.iter()
                .enumerate()
                .map(|(index, tab)| decode_tab(tab, index, &mut tab_keys))
                .collect()
        }
        Some(_) => vec![placeholder_tab(unsupported(
            "the space's \"tabs\" is not a list",
        ))],
    };
    let tabs = if tabs.is_empty() {
        vec![placeholder_tab(LeafKind::Placeholder {
            text: "This herdr-app space has no tabs.".into(),
        })]
    } else {
        tabs
    };
    SpaceView {
        key,
        name,
        folder,
        tabs,
        fields: super::source::space_fields(object),
    }
}

/// What the TUI shows for a document it cannot read at all, until a readable version arrives.
pub(crate) fn unreadable_document(reason: &str) -> Vec<SpaceView> {
    vec![SpaceView {
        key: "#unreadable".into(),
        name: "herdr-app".into(),
        folder: String::new(),
        tabs: vec![placeholder_tab(unsupported(reason))],
        fields: Default::default(),
    }]
}

fn placeholder_tab(kind: LeafKind) -> TabView {
    TabView {
        key: "#placeholder".into(),
        name: String::new(),
        root: Tree::Leaf(Leaf {
            key: "#placeholder".into(),
            title: None,
            kind,
        }),
    }
}

fn unsupported(reason: &str) -> LeafKind {
    LeafKind::Unsupported {
        reason: reason.to_owned(),
    }
}

fn decode_tab(tab: &Value, index: usize, keys: &mut UniqueKeys) -> TabView {
    let fallback = || format!("#tab{index}");
    let Some(object) = tab.as_object() else {
        let mut view = placeholder_tab(unsupported("a tab is not a JSON object"));
        view.key = keys.claim("", fallback);
        return view;
    };
    let (id, name) = match (string_field(object, "id"), string_field(object, "name")) {
        (Ok(id), Ok(name)) => (id, name),
        (Err(err), _) | (_, Err(err)) => {
            let mut view = placeholder_tab(unsupported(&format!("tab {err}")));
            view.key = keys.claim(&string_field(object, "id").unwrap_or_default(), fallback);
            return view;
        }
    };
    let key = keys.claim(&id, fallback);
    let mut leaf_keys = UniqueKeys::default();
    let root = match object.get("root") {
        // herdr-app's default root is an empty row.
        None => None,
        Some(root) => project_node(root, "#0", true, &mut leaf_keys),
    };
    let root = root.unwrap_or_else(|| {
        Tree::Leaf(Leaf {
            key: leaf_keys.claim("", || "#empty".into()),
            title: None,
            kind: LeafKind::Placeholder {
                text: "This herdr-app tab is empty.".into(),
            },
        })
    });
    TabView { key, name, root }
}

/// A missing or null field is its default; any other non-string is an error, as in serde.
fn string_field(object: &Map<String, Value>, key: &str) -> Result<String, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("\"{key}\" is not a string")),
    }
}

/// Projects one node. `None` for a container with nothing to show, which herdr-app draws empty.
fn project_node(node: &Value, path: &str, is_root: bool, keys: &mut UniqueKeys) -> Option<Tree> {
    let id = node
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let title = node.get("title").and_then(Value::as_str).map(str::to_owned);
    let leaf = |keys: &mut UniqueKeys, kind: LeafKind| {
        Some(Tree::Leaf(Leaf {
            key: keys.claim(&id, || path.to_owned()),
            title: title.clone(),
            kind,
        }))
    };
    if let Err(reason) = check_node(node, is_root) {
        return leaf(keys, LeafKind::Unsupported { reason });
    }
    let object = node.as_object()?;
    let children = || {
        object
            .get("children")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    match object.get("type").and_then(Value::as_str) {
        Some("block") => leaf(keys, block_kind(object.get("content")?)),
        Some("stack") => {
            let count = children().len();
            let noun = if count == 1 { "pane" } else { "panes" };
            leaf(
                keys,
                LeafKind::Placeholder {
                    text: format!("herdr-app stack of {count} {noun}"),
                },
            )
        }
        Some(kind @ ("row" | "column")) => {
            let shown = children()
                .iter()
                .enumerate()
                .filter(|(_, child)| child.get("hidden").and_then(Value::as_bool) != Some(true))
                .filter_map(|(index, child)| {
                    let child_path = format!("{path}.{index}");
                    let child_id = child
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    project_node(child, &child_path, false, keys)
                        .map(|tree| (weight(child), child_id, tree))
                })
                .collect::<Vec<_>>();
            chain(kind == "row", &id, shown)
        }
        _ => leaf(keys, unsupported("unknown node type")),
    }
}

/// herdr-app's share for a child: its weight; `px` and missing sizes count as 1 here.
pub(crate) fn weight(node: &Value) -> f32 {
    let weight = node
        .get("size")
        .and_then(|size| size.get("weight"))
        .and_then(Value::as_f64)
        .map(|weight| weight as f32);
    match weight {
        Some(weight) if weight.is_finite() && weight >= 0.0 => weight,
        _ if node.get("size").and_then(|size| size.get("px")).is_some() => 1.0,
        Some(_) => 0.0,
        None => 1.0,
    }
}

/// Turns n weighted children into a right-leaning chain: ratio_i = w_i / Σ_{j≥i} w_j.
pub(crate) fn chain(
    horizontal: bool,
    container: &str,
    children: Vec<(f32, String, Tree)>,
) -> Option<Tree> {
    let ids = children
        .iter()
        .map(|(_, id, _)| id.clone())
        .collect::<Vec<_>>();
    let mut children = children.into_iter().enumerate().rev();
    let (_, (mut rest_weight, _, mut tree)) = children.next()?;
    for (index, (weight, _, first)) in children {
        let total = weight + rest_weight;
        let ratio = if total > 0.0 && total.is_finite() {
            weight / total
        } else {
            0.5
        };
        tree = Tree::Split {
            horizontal,
            ratio: ratio.clamp(MIN_RATIO, MAX_RATIO),
            first: Box::new(first),
            second: Box::new(tree),
            origin: SplitOrigin {
                container: container.to_owned(),
                children: ids[index..].to_vec(),
            },
        };
        rest_weight = total;
    }
    Some(tree)
}

fn block_kind(content: &Value) -> LeafKind {
    match content_form(content) {
        Ok(ContentForm::Terminal(address)) => LeafKind::Terminal {
            address: address.to_owned(),
        },
        Ok(ContentForm::Mod(name)) => LeafKind::Placeholder {
            text: format!("herdr-app mod \"{name}\""),
        },
        Ok(ContentForm::Context(tab)) => LeafKind::Placeholder {
            text: format!("herdr-app tab view \"{tab}\""),
        },
        Ok(ContentForm::Agent(agent)) => LeafKind::Placeholder {
            text: format!("herdr-app agent view \"{agent}\""),
        },
        Err(reason) => LeafKind::Unsupported { reason },
    }
}

enum ContentForm<'a> {
    Terminal(&'a str),
    Mod(&'a str),
    Context(&'a str),
    Agent(&'a str),
}

/// herdr-app's untagged `Content`: the first form whose required fields fit wins.
fn content_form(content: &Value) -> Result<ContentForm<'_>, String> {
    let Some(object) = content.as_object() else {
        return Err("a block's content is not a JSON object".into());
    };
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    if let Some(address) = text("terminal") {
        return Ok(ContentForm::Terminal(address));
    }
    if let Some(name) = text("mod") {
        return Ok(ContentForm::Mod(name));
    }
    let pane_ok = matches!(
        object.get("pane"),
        None | Some(Value::Null | Value::Object(_))
    );
    if let Some(tab) = text("tab").or_else(|| text("context")).filter(|_| pane_ok) {
        return Ok(ContentForm::Context(tab));
    }
    if let Some(agent) = text("agent") {
        return Ok(ContentForm::Agent(agent));
    }
    Err("unknown block content".into())
}

/// The node-level rules herdr-app enforces when it decodes a node (children are checked
/// when they are projected). Look fields are not checked.
pub(crate) fn check_node(node: &Value, is_root: bool) -> Result<(), String> {
    let Some(object) = node.as_object() else {
        return Err("a node is not a JSON object".into());
    };
    let present = |key: &str| object.get(key).filter(|value| !value.is_null());
    let kind = match object.get("type") {
        Some(Value::String(kind)) if NODE_TYPES.contains(&kind.as_str()) => kind.as_str(),
        Some(Value::String(kind)) => return Err(format!("unknown node type \"{kind}\"")),
        _ => return Err("a node has no type".into()),
    };
    if !matches!(object.get("id"), None | Some(Value::String(_))) {
        return Err("a node's \"id\" is not a string".into());
    }
    if !matches!(
        object.get("title"),
        None | Some(Value::Null | Value::String(_))
    ) {
        return Err("a node's \"title\" is not a string".into());
    }
    if !matches!(object.get("hidden"), None | Some(Value::Bool(_))) {
        return Err("a node's \"hidden\" is not a boolean".into());
    }
    for key in ["min", "max"] {
        if present(key).is_some_and(|value| !value.is_number()) {
            return Err(format!("a node's \"{key}\" is not a number"));
        }
    }
    if let Some(size) = present("size") {
        let number = |key: &str| size.get(key).is_some_and(Value::is_number);
        if !size.is_object() || !(number("px") || number("weight")) {
            return Err("a node's \"size\" is neither {\"px\": n} nor {\"weight\": n}".into());
        }
    }
    if kind == "block" && present("corners").is_some() {
        return Err("corners require a row, column or stack".into());
    }
    match present("options") {
        Some(_) if !is_root => {
            return Err("options are only allowed on the root layout node".into());
        }
        Some(options) if !options.is_object() => {
            return Err("the root's \"options\" is not a JSON object".into());
        }
        _ => {}
    }
    if let Some(floating) = present("floating") {
        let Some(floating) = floating.as_array() else {
            return Err("a node's \"floating\" is not a list".into());
        };
        for float in floating {
            if !float.get("id").is_some_and(Value::is_string) {
                return Err("a floating block has no id".into());
            }
            content_form(float.get("content").unwrap_or(&Value::Null))
                .map_err(|reason| format!("a floating block: {reason}"))?;
        }
    }
    match kind {
        "block" => {
            content_form(object.get("content").unwrap_or(&Value::Null))?;
        }
        _ => {
            if !object.get("children").is_some_and(Value::is_array) {
                return Err(format!("a {kind} has no children list"));
            }
        }
    }
    if kind == "stack" {
        if !matches!(
            object.get("active"),
            None | Some(Value::Null | Value::String(_))
        ) {
            return Err("a stack's \"active\" is not a string".into());
        }
        if let Some(header) = present("header") {
            let content = header.get("content");
            let builtin = content.is_some_and(Value::is_string);
            let header_mod = content
                .and_then(|content| content.get("mod"))
                .is_some_and(Value::is_string);
            if !builtin && !header_mod {
                return Err("a stack header has no content".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every herdr-app feature the document can hold, plus unknown keys at each level.
    fn round_trip_fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/herdr-app-layout-round-trip.json"
        ))
        .unwrap()
    }

    fn spaces(raw: Value) -> Vec<SpaceView> {
        SharedLayout::decode(raw, 1).index.unwrap()
    }

    fn leaf_kinds(tree: &Tree) -> Vec<(String, LeafKind)> {
        tree.leaves()
            .into_iter()
            .map(|leaf| (leaf.key.clone(), leaf.kind.clone()))
            .collect()
    }

    fn terminal(address: &str) -> LeafKind {
        LeafKind::Terminal {
            address: address.into(),
        }
    }

    fn placeholder(text: &str) -> LeafKind {
        LeafKind::Placeholder { text: text.into() }
    }

    #[test]
    fn the_round_trip_fixture_decodes_every_feature_and_ignores_unknown_keys() {
        let raw = round_trip_fixture();
        let layout = SharedLayout::decode(raw.clone(), 7);
        assert_eq!(layout.raw, raw, "the raw value is kept as stored");
        assert_eq!(layout.version, 7);
        let spaces = layout.index.unwrap();
        assert_eq!(spaces.len(), 2);

        let space = &spaces[0];
        assert_eq!((space.key.as_str(), space.name.as_str()), ("s1", ""));
        assert_eq!(space.folder, "/tmp/project");
        assert_eq!(space.tabs.len(), 2);
        let tab = &space.tabs[0];
        assert_eq!((tab.key.as_str(), tab.name.as_str()), ("tb1", ""));
        assert_eq!(
            leaf_kinds(&tab.root),
            vec![
                ("p1".into(), terminal("t5")),
                ("p2".into(), terminal("t6")),
                ("p3".into(), placeholder("herdr-app mod \"files\"")),
                ("st1".into(), placeholder("herdr-app stack of 2 panes")),
                ("p6".into(), placeholder("herdr-app tab view \"active\"")),
            ],
            "hidden p7 is not shown"
        );
        assert_eq!(tab.root.leaves()[0].title.as_deref(), Some("server"));
        let Tree::Split {
            horizontal, second, ..
        } = &tab.root
        else {
            panic!("root is a split");
        };
        assert!(*horizontal, "a row is side by side");
        let Tree::Split { horizontal, .. } = second.as_ref() else {
            panic!("the column is a split");
        };
        assert!(!*horizontal, "a column is stacked");

        assert_eq!(
            leaf_kinds(&space.tabs[1].root),
            vec![("p8".into(), placeholder("herdr-app tab view \"active\""))],
            "the 0.1.0 `context` alias"
        );
        assert_eq!(space.tabs[1].name, "logs");

        let empty = &spaces[1];
        assert_eq!(empty.name, "notes");
        assert_eq!(
            empty.tabs.len(),
            1,
            "a space without tabs gets a placeholder tab"
        );
        assert!(matches!(
            empty.tabs[0].root,
            Tree::Leaf(Leaf {
                kind: LeafKind::Placeholder { .. },
                ..
            })
        ));
    }

    #[test]
    fn agent_blocks_are_placeholders() {
        let spaces = spaces(json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [
                {"id": "a", "type": "block", "content": {"agent": "focused"}}]}}]}]}));
        assert_eq!(
            leaf_kinds(&spaces[0].tabs[0].root),
            vec![("a".into(), placeholder("herdr-app agent view \"focused\""))]
        );
    }

    #[test]
    fn an_unwritten_document_has_no_spaces_and_a_broken_top_level_is_unsupported() {
        assert_eq!(spaces(Value::Null), Vec::new());
        assert_eq!(spaces(json!({"other": 1})), Vec::new());
        assert!(SharedLayout::decode(json!([1]), 1).index.is_err());
        assert!(SharedLayout::decode(json!({"spaces": {}}), 1)
            .index
            .is_err());
    }

    fn only_leaf(raw: Value) -> LeafKind {
        let spaces = spaces(raw);
        let leaves = spaces[0].tabs[0].root.leaves();
        assert_eq!(leaves.len(), 1, "{leaves:?}");
        leaves[0].kind.clone()
    }

    fn with_child(child: Value) -> Value {
        json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [child]}}]}]})
    }

    #[test]
    fn nodes_herdr_app_rejects_become_unsupported_placeholders() {
        let cases = [
            json!({"id": "x", "type": "grid", "children": []}),
            json!({"id": "x", "type": "block", "content": {"web": "https://x"}}),
            json!({"id": "x", "type": "block", "content": "t1"}),
            json!({"id": "x", "type": "block"}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "corners": {}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "options": {}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "size": {"em": 3}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "hidden": "no"}),
            json!({"id": 5, "type": "block", "content": {"terminal": "t1"}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"},
                   "floating": [{"id": "f", "content": {"web": 1}}]}),
            json!({"id": "x", "type": "stack", "children": [], "header": {"reveal": "hover"}}),
            json!({"id": "x", "type": "column"}),
            json!("not a node"),
        ];
        for case in cases {
            assert!(
                matches!(
                    only_leaf(with_child(case.clone())),
                    LeafKind::Unsupported { .. }
                ),
                "{case}"
            );
        }
    }

    #[test]
    fn an_unsupported_subtree_leaves_its_siblings_intact() {
        let spaces = spaces(json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [
                {"id": "a", "type": "block", "content": {"terminal": "t1"}},
                {"id": "b", "type": "sidebar", "children": []}]}}]}]}));
        let kinds = leaf_kinds(&spaces[0].tabs[0].root);
        assert_eq!(kinds[0], ("a".into(), terminal("t1")));
        assert!(matches!(kinds[1].1, LeafKind::Unsupported { .. }));
    }

    #[test]
    fn bad_spaces_and_tabs_show_as_placeholder_tabs() {
        let spaces = spaces(json!({"spaces": [
            "nope",
            {"id": "s", "name": 3},
            {"id": "s2", "tabs": {"a": 1}},
            {"id": "s3", "tabs": [{"id": "t", "name": ["x"]}, 7]}
        ]}));
        assert_eq!(spaces.len(), 4);
        for space in &spaces[..3] {
            assert_eq!(space.tabs.len(), 1);
            assert!(matches!(
                space.tabs[0].root,
                Tree::Leaf(Leaf {
                    kind: LeafKind::Unsupported { .. },
                    ..
                })
            ));
        }
        assert_eq!(spaces[3].tabs.len(), 2);
    }

    #[test]
    fn empty_and_repeated_ids_get_distinct_keys() {
        let spaces = spaces(json!({"spaces": [
            {"id": "", "tabs": [{"id": "t", "root": {"type": "row", "children": [
                {"type": "block", "content": {"terminal": "t1"}},
                {"id": "p", "type": "block", "content": {"terminal": "t2"}},
                {"id": "p", "type": "block", "content": {"terminal": "t3"}}]}}]},
            {"id": "", "tabs": []},
            {"id": "#space0", "tabs": []}
        ]}));
        let keys = spaces
            .iter()
            .map(|space| space.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(keys[0], "#space0");
        assert_eq!(keys[1], "#space1");
        assert_ne!(keys[2], keys[0]);
        let leaves = spaces[0].tabs[0].root.leaves();
        let leaf_keys = leaves
            .iter()
            .map(|leaf| leaf.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(leaf_keys, vec!["#0.0", "p", "#0.2"]);
    }

    #[test]
    fn a_missing_or_empty_root_is_an_empty_tab_placeholder() {
        for root in [
            None,
            Some(json!({"id": "t", "type": "row", "children": []})),
        ] {
            let mut tab = json!({"id": "t"});
            if let Some(root) = root {
                tab["root"] = root;
            }
            let kind = only_leaf(json!({"spaces": [{"id": "s", "tabs": [tab]}]}));
            assert_eq!(kind, placeholder("This herdr-app tab is empty."));
        }
    }

    fn ratios(tree: &Tree) -> Vec<f32> {
        match tree {
            Tree::Leaf(_) => Vec::new(),
            Tree::Split { ratio, second, .. } => {
                let mut ratios = vec![*ratio];
                ratios.extend(ratios_of_rest(second));
                ratios
            }
        }
    }

    fn ratios_of_rest(tree: &Tree) -> Vec<f32> {
        ratios(tree)
    }

    fn sized_row(sizes: &[Value]) -> Tree {
        let children = sizes
            .iter()
            .enumerate()
            .map(|(index, size)| {
                let mut child = json!({"id": format!("p{index}"), "type": "block",
                                       "content": {"terminal": format!("t{index}")}});
                if !size.is_null() {
                    child["size"] = size.clone();
                }
                child
            })
            .collect::<Vec<_>>();
        spaces(json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": children}}]}]}))[0]
            .tabs[0]
            .root
            .clone()
    }

    fn assert_ratios(sizes: &[Value], expected: &[f32]) {
        let actual = ratios(&sized_row(sizes));
        assert_eq!(actual.len(), expected.len(), "{sizes:?}");
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (actual - expected).abs() < 1e-5,
                "{sizes:?}: {actual} != {expected}"
            );
        }
    }

    /// Each pane's share of the row after multiplying out the chain.
    fn shares(tree: &Tree) -> Vec<f32> {
        match tree {
            Tree::Leaf(_) => vec![1.0],
            Tree::Split {
                ratio,
                first,
                second,
                ..
            } => shares(first)
                .into_iter()
                .map(|share| share * ratio)
                .chain(
                    shares(second)
                        .into_iter()
                        .map(|share| share * (1.0 - ratio)),
                )
                .collect(),
        }
    }

    #[test]
    fn weights_become_chain_ratios_for_two_three_and_four_children() {
        let w = |weight: f32| json!({"weight": weight});
        assert_ratios(&[w(0.5), w(0.5)], &[0.5]);
        assert_ratios(&[w(3.0), w(1.0)], &[0.75]);
        assert_ratios(&[w(1.0), w(1.0), w(2.0)], &[0.25, 1.0 / 3.0]);
        assert_ratios(
            &[w(0.25), w(0.25), w(0.25), w(0.25)],
            &[0.25, 1.0 / 3.0, 0.5],
        );
        assert_ratios(&[w(4.0), w(3.0), w(2.0), w(1.0)], &[0.4, 0.5, 2.0 / 3.0]);
        let tree = sized_row(&[w(4.0), w(3.0), w(2.0), w(1.0)]);
        let expected = [0.4, 0.3, 0.2, 0.1];
        for (share, expected) in shares(&tree).iter().zip(expected) {
            assert!((share - expected).abs() < 1e-5, "{share} != {expected}");
        }
    }

    #[test]
    fn px_and_missing_sizes_count_as_weight_one() {
        let w = |weight: f32| json!({"weight": weight});
        let px = |px: f32| json!({"px": px});
        assert_ratios(&[px(240.0), w(1.0)], &[0.5]);
        assert_ratios(&[Value::Null, w(3.0)], &[0.25]);
        assert_ratios(&[px(100.0), Value::Null, w(2.0)], &[0.25, 1.0 / 3.0]);
        assert_ratios(
            &[w(2.0), px(30.0), px(30.0), Value::Null],
            &[0.4, 1.0 / 3.0, 0.5],
        );
    }

    #[test]
    fn degenerate_weights_keep_every_pane_visible() {
        let w = |weight: f32| json!({"weight": weight});
        assert_ratios(&[w(0.0), w(0.0)], &[0.5]);
        assert_ratios(&[w(0.0), w(1.0)], &[MIN_RATIO]);
        assert_ratios(&[w(99.0), w(1.0)], &[MAX_RATIO]);
        assert_ratios(&[w(-1.0), w(1.0)], &[MIN_RATIO]);
    }

    #[test]
    fn single_children_and_nested_containers_flatten() {
        let tree = &spaces(json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [
                {"id": "c", "type": "column", "children": [
                    {"id": "a", "type": "block", "content": {"terminal": "t1"}}]},
                {"id": "e", "type": "row", "children": []}]}}]}]}))[0]
            .tabs[0]
            .root;
        assert_eq!(
            leaf_kinds(tree),
            vec![("a".into(), terminal("t1"))],
            "a one-child column is its child and an empty row disappears"
        );
    }
}
