//! The document as the source of every workspace: seeding it from session.json, importing
//! saved workspaces into it later, and herdr's own fields kept inside a space.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::ops::{fresh_id, weight_value};
use crate::persist::{
    DirectionSnapshot, LayoutSnapshot, PaneSnapshot, SharedSpaceSnapshot, SharedTabSnapshot,
    WorkspaceSnapshot,
};
use crate::workspace::WorktreeSpaceMembership;

/// herdr's key among a space's fields; herdr-app keeps unknown space fields when it writes.
pub(crate) const SPACE_FIELD: &str = "herdr_tui";

/// herdr's fields in one space.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct SpaceFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSpaceMembership>,
    /// The session.json workspace the space was made from, so it is imported only once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl SpaceFields {
    fn is_empty(&self) -> bool {
        self.worktree.is_none() && self.source.is_none()
    }
}

/// herdr's fields of a space; anything unreadable counts as absent.
pub(crate) fn space_fields(space: &Map<String, Value>) -> SpaceFields {
    space
        .get(SPACE_FIELD)
        .cloned()
        .and_then(|fields| serde_json::from_value(fields).ok())
        .unwrap_or_default()
}

/// Replaces herdr's worktree field of a space, keeping its other fields under the key.
pub(crate) fn set_space_worktree(
    space: &mut Map<String, Value>,
    worktree: Option<&WorktreeSpaceMembership>,
) {
    let mut fields = match space.get(SPACE_FIELD) {
        Some(Value::Object(fields)) => fields.clone(),
        _ => Map::new(),
    };
    match worktree.and_then(|worktree| serde_json::to_value(worktree).ok()) {
        Some(value) => {
            fields.insert("worktree".into(), value);
        }
        None => {
            fields.remove("worktree");
        }
    }
    if fields.is_empty() {
        space.remove(SPACE_FIELD);
    } else {
        space.insert(SPACE_FIELD.into(), Value::Object(fields));
    }
}

fn spaces(doc: &Value) -> &[Value] {
    doc.get("spaces")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The session.json workspaces the document's spaces were made from.
pub(crate) fn imported_sources(doc: &Value) -> HashSet<String> {
    spaces(doc)
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|space| space_fields(space).source)
        .collect()
}

/// Whether the document holds no space: never written, or written without spaces.
pub(crate) fn is_empty(doc: &Value) -> bool {
    match doc {
        Value::Null => true,
        Value::Object(top) => match top.get("spaces") {
            None | Some(Value::Null) => true,
            Some(Value::Array(spaces)) => spaces.is_empty(),
            Some(_) => false,
        },
        _ => false,
    }
}

/// What a starting server does with the workspaces session.json holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Startup {
    /// Write these workspaces (indices into the saved list) into the empty document.
    Seed(Vec<usize>),
    /// The document has spaces: leave these saved workspaces aside for `herdr layout import`.
    KeepAside(Vec<usize>),
    /// Nothing to seed or import.
    Plain,
}

/// Decides between seeding, keeping aside and nothing. A saved workspace that copies a shared
/// space (`shared_space`) is the layout for when sharing is off, never one to import; it seeds
/// only a document that was never written (version 0), as after core lost its state.
pub(crate) fn startup(
    doc: &Value,
    version: u64,
    readable: bool,
    saved: &[WorkspaceSnapshot],
) -> Startup {
    let unimported: Vec<usize> = saved
        .iter()
        .enumerate()
        .filter(|(_, ws)| ws.shared_space.is_none())
        .map(|(index, _)| index)
        .collect();
    if readable && is_empty(doc) {
        let seed: Vec<usize> = if version == 0 {
            (0..saved.len()).collect()
        } else {
            unimported
        };
        return if seed.is_empty() {
            Startup::Plain
        } else {
            Startup::Seed(seed)
        };
    }
    if unimported.is_empty() {
        Startup::Plain
    } else {
        Startup::KeepAside(unimported)
    }
}

/// A saved pane about to become a block: the callback starts or takes back its terminal.
pub(crate) struct PanePlacement<'a> {
    pub saved: &'a PaneSnapshot,
    pub space: &'a str,
    pub tab: &'a str,
    pub tab_number: usize,
    /// The pane's saved public number, if it had one.
    pub pane_number: Option<usize>,
}

/// A space built from a saved workspace, with what the app needs to keep its identity.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BuiltSpace {
    pub id: String,
    pub value: Value,
    pub workspace_id: Option<String>,
    pub view: SharedSpaceSnapshot,
    /// Tab id and its saved view, in order.
    pub tabs: Vec<(String, SharedTabSnapshot)>,
    pub panes: Vec<BuiltPane>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltPane {
    pub node: String,
    pub address: String,
    pub number: Option<usize>,
    /// The pane's raw id in the saved tab.
    pub saved_id: u32,
    pub tab: String,
}

/// Builds a space from a saved workspace. Panes whose terminal could not be had are left
/// out; a workspace left with no pane gives None.
pub(crate) fn build_space(
    saved: &WorkspaceSnapshot,
    terminal: &mut dyn FnMut(PanePlacement<'_>) -> Option<String>,
) -> Option<BuiltSpace> {
    let space_id = fresh_id("sp");
    let mut tabs = Vec::new();
    let mut tab_views = Vec::new();
    let mut panes = Vec::new();
    let mut active_tab = None;
    for (index, tab) in saved.tabs.iter().enumerate() {
        let tab_id = fresh_id("tb");
        let tab_number = saved
            .public_tab_numbers
            .get(index)
            .copied()
            .unwrap_or(index + 1);
        let mut focus = None;
        let mut place = |raw: u32| {
            let pane = tab.panes.get(&raw)?;
            let node = fresh_id("p");
            let address = terminal(PanePlacement {
                saved: pane,
                space: &space_id,
                tab: &tab_id,
                tab_number,
                pane_number: saved.public_pane_numbers.get(&raw).copied(),
            })?;
            if tab.focused == Some(raw) {
                focus = Some(node.clone());
            }
            panes.push(BuiltPane {
                node: node.clone(),
                address: address.clone(),
                number: saved.public_pane_numbers.get(&raw).copied(),
                saved_id: raw,
                tab: tab_id.clone(),
            });
            let mut block = json!({"id": node, "type": "block", "content": {"terminal": address}});
            if let Some(label) = pane.label.as_deref().map(str::trim) {
                if !label.is_empty() {
                    block["title"] = Value::String(label.to_owned());
                }
            }
            Some(block)
        };
        let Some(top) = build_node(&tab.layout, &mut place) else {
            continue;
        };
        if index == saved.active_tab {
            active_tab = Some(tab_id.clone());
        }
        tab_views.push((
            tab_id.clone(),
            SharedTabSnapshot {
                number: Some(tab_number),
                focus,
                zoomed: tab.zoomed,
            },
        ));
        tabs.push(json!({
            "id": tab_id,
            "name": tab.custom_name.as_deref().map(str::trim).unwrap_or_default(),
            "root": tab_root(&tab_id, top),
        }));
    }
    if tabs.is_empty() {
        return None;
    }
    let fields = SpaceFields {
        worktree: saved.worktree_space.clone(),
        source: saved.id.clone(),
    };
    let mut value = json!({
        "id": space_id,
        "name": saved.custom_name.as_deref().map(str::trim).unwrap_or_default(),
        "folder": saved.identity_cwd.display().to_string(),
        "tabs": tabs,
    });
    if !fields.is_empty() {
        if let (Some(space), Ok(fields)) = (value.as_object_mut(), serde_json::to_value(&fields)) {
            space.insert(SPACE_FIELD.into(), fields);
        }
    }
    Some(BuiltSpace {
        id: space_id,
        value,
        workspace_id: saved.id.clone(),
        view: SharedSpaceSnapshot {
            workspace_id: saved.id.clone(),
            active_tab: active_tab.or_else(|| tab_views.first().map(|(id, _)| id.clone())),
        },
        tabs: tab_views,
        panes,
    })
}

fn build_node(
    layout: &LayoutSnapshot,
    place: &mut dyn FnMut(u32) -> Option<Value>,
) -> Option<Value> {
    match layout {
        LayoutSnapshot::Pane(raw) => place(*raw),
        LayoutSnapshot::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first = build_node(first, place);
            let second = build_node(second, place);
            match (first, second) {
                (Some(mut first), Some(mut second)) => {
                    let ratio = if ratio.is_finite() {
                        ratio.clamp(0.05, 0.95)
                    } else {
                        0.5
                    };
                    first["size"] = json!({"weight": weight_value(ratio)});
                    second["size"] = json!({"weight": weight_value(1.0 - ratio)});
                    let kind = match direction {
                        DirectionSnapshot::Horizontal => "row",
                        DirectionSnapshot::Vertical => "column",
                    };
                    Some(json!({
                        "id": fresh_id("s"),
                        "type": kind,
                        "children": [first, second],
                    }))
                }
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
    }
}

/// herdr-app's tab root is a row whose id is the tab id (`app:src/model.rs:115-125`).
fn tab_root(tab_id: &str, mut top: Value) -> Value {
    if let Some(node) = top.as_object_mut() {
        node.remove("size");
        if node.get("type").and_then(Value::as_str) == Some("row") {
            node.insert("id".into(), Value::String(tab_id.to_owned()));
            return top;
        }
    }
    json!({"id": tab_id, "type": "row", "children": [top]})
}

/// Adds `spaces` at the end of the document, skipping any whose source workspace is already
/// in it, so a retried or repeated import adds each workspace once.
pub(crate) fn append_spaces(doc: &mut Value, spaces: &[Value]) -> Result<(), String> {
    if doc.is_null() {
        *doc = json!({"spaces": []});
    }
    let present = imported_sources(doc);
    let top = doc
        .as_object_mut()
        .ok_or_else(|| "the document is not a JSON object".to_owned())?;
    let list = top
        .entry("spaces")
        .or_insert_with(|| Value::Array(Vec::new()));
    if list.is_null() {
        *list = Value::Array(Vec::new());
    }
    let list = list
        .as_array_mut()
        .ok_or_else(|| "\"spaces\" is not a list".to_owned())?;
    for space in spaces {
        let source = space
            .as_object()
            .and_then(|space| space_fields(space).source);
        if source.is_some_and(|source| present.contains(&source)) {
            continue;
        }
        list.push(space.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::*;
    use crate::persist::TabSnapshot;

    fn pane(cwd: &str, label: Option<&str>, key: Option<&str>) -> PaneSnapshot {
        PaneSnapshot {
            cwd: PathBuf::from(cwd),
            label: label.map(str::to_owned),
            agent_name: None,
            managed_agent_kind: None,
            agent_session: None,
            agent_resume: None,
            launch_argv: None,
            core_terminal: key.map(str::to_owned),
            core_pid: None,
        }
    }

    fn workspace(id: &str, shared: Option<&str>) -> WorkspaceSnapshot {
        let layout = LayoutSnapshot::Split {
            direction: DirectionSnapshot::Horizontal,
            ratio: 0.25,
            first: Box::new(LayoutSnapshot::Pane(1)),
            second: Box::new(LayoutSnapshot::Split {
                direction: DirectionSnapshot::Vertical,
                ratio: 0.5,
                first: Box::new(LayoutSnapshot::Pane(2)),
                second: Box::new(LayoutSnapshot::Pane(3)),
            }),
        };
        WorkspaceSnapshot {
            id: Some(id.into()),
            custom_name: Some("api".into()),
            identity_cwd: PathBuf::from("/src/api"),
            worktree_space: Some(WorktreeSpaceMembership {
                key: "repo-key".into(),
                label: "api".into(),
                repo_root: PathBuf::from("/src/api"),
                checkout_path: PathBuf::from("/src/api-wt"),
                is_linked_worktree: true,
            }),
            public_pane_numbers: HashMap::from([(1, 1), (2, 2), (3, 5)]),
            next_public_pane_number: 6,
            public_tab_numbers: vec![1, 3],
            next_public_tab_number: 4,
            tabs: vec![
                TabSnapshot {
                    custom_name: None,
                    layout,
                    panes: HashMap::from([
                        (1, pane("/src/api", Some("server"), Some("hk_1"))),
                        (2, pane("/src/api", None, None)),
                        (3, pane("/tmp", None, None)),
                    ]),
                    zoomed: false,
                    focused: Some(2),
                    root_pane: Some(1),
                },
                TabSnapshot {
                    custom_name: Some("logs".into()),
                    layout: LayoutSnapshot::Pane(7),
                    panes: HashMap::from([(7, pane("/var/log", None, None))]),
                    zoomed: false,
                    focused: Some(7),
                    root_pane: Some(7),
                },
            ],
            active_tab: 1,
            shared_space: shared.map(str::to_owned),
        }
    }

    fn addresses() -> impl FnMut(PanePlacement<'_>) -> Option<String> {
        let mut next = 0;
        move |placement: PanePlacement<'_>| {
            next += 1;
            Some(match placement.saved.core_terminal.as_deref() {
                Some(key) => format!("kept-{key}"),
                None => format!("t{next}"),
            })
        }
    }

    #[test]
    fn a_saved_workspace_becomes_a_space_herdr_app_can_read() {
        let built = build_space(&workspace("w1", None), &mut addresses()).unwrap();
        let doc = json!({"spaces": [built.value.clone()]});
        crate::shared_layout::validate::validate(&doc).unwrap();
        let space = &built.value;
        assert_eq!(space["name"], "api");
        assert_eq!(space["folder"], "/src/api");
        assert_eq!(space[SPACE_FIELD]["source"], "w1");
        assert_eq!(space[SPACE_FIELD]["worktree"]["key"], "repo-key");
        let tabs = space["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[1]["name"], "logs");
        // A side-by-side split becomes the tab's root row; the nested split a column.
        let root = &tabs[0]["root"];
        assert_eq!(root["id"], tabs[0]["id"]);
        assert_eq!(root["type"], "row");
        assert!(root.get("size").is_none());
        let children = root["children"].as_array().unwrap();
        assert_eq!(children[0]["content"]["terminal"], "kept-hk_1");
        assert_eq!(children[0]["title"], "server");
        assert_eq!(children[0]["size"]["weight"], json!(0.25));
        assert_eq!(children[1]["type"], "column");
        assert_eq!(children[1]["size"]["weight"], json!(0.75));
        // A single pane is wrapped in a root row.
        let single = &tabs[1]["root"];
        assert_eq!(single["type"], "row");
        assert_eq!(single["children"][0]["type"], "block");
        // The projection gives back the saved split.
        let layout = crate::shared_layout::SharedLayout::decode(doc, 1);
        let view = &layout.index.unwrap()[0];
        assert_eq!(view.fields.worktree, workspace("w1", None).worktree_space);
        match &view.tabs[0].root {
            crate::shared_layout::doc::Tree::Split {
                horizontal, ratio, ..
            } => {
                assert!(horizontal);
                assert!((ratio - 0.25).abs() < 1e-6);
            }
            other => panic!("expected a split, got {other:?}"),
        }
        assert_eq!(built.panes.len(), 4);
        assert_eq!(built.panes[2].number, Some(5));
        assert_eq!(built.tabs[1].1.number, Some(3));
        assert_eq!(
            built.view.active_tab.as_deref(),
            Some(built.tabs[1].0.as_str())
        );
        assert_eq!(
            built.tabs[0].1.focus.as_deref(),
            Some(built.panes[1].node.as_str())
        );
    }

    #[test]
    fn panes_without_a_terminal_are_left_out_and_an_empty_workspace_gives_none() {
        let saved = workspace("w1", None);
        let mut refuse_untitled =
            |placement: PanePlacement<'_>| placement.saved.label.as_ref().map(|_| "t9".to_owned());
        let built = build_space(&saved, &mut refuse_untitled).unwrap();
        let tabs = built.value["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1, "the tab with no pane left is dropped");
        assert_eq!(tabs[0]["root"]["children"][0]["content"]["terminal"], "t9");
        assert_eq!(tabs[0]["root"]["children"].as_array().unwrap().len(), 1);
        assert!(build_space(&saved, &mut |_| None).is_none());
    }

    #[test]
    fn an_empty_document_is_seeded_and_a_full_one_never_merged() {
        let saved = vec![workspace("w1", None), workspace("w2", Some("sp-old"))];
        // Written but empty: only workspaces that are not copies of shared spaces.
        assert_eq!(
            startup(&json!({"spaces": []}), 4, true, &saved),
            Startup::Seed(vec![0])
        );
        // Never written: core lost it, so the copies come back too.
        assert_eq!(
            startup(&Value::Null, 0, true, &saved),
            Startup::Seed(vec![0, 1])
        );
        // A document with spaces is never merged into.
        let full = json!({"spaces": [{"id": "s", "name": "", "folder": "", "tabs": []}]});
        assert_eq!(startup(&full, 3, true, &saved), Startup::KeepAside(vec![0]));
        // The copies of shared spaces are not workspaces to import.
        assert_eq!(startup(&full, 3, true, &saved[1..]), Startup::Plain);
        // Unreadable: never written over.
        assert_eq!(
            startup(&json!({"spaces": 3}), 3, false, &saved),
            Startup::KeepAside(vec![0])
        );
        assert_eq!(startup(&Value::Null, 0, true, &[]), Startup::Plain);
    }

    #[test]
    fn appending_adds_each_saved_workspace_once() {
        let first = build_space(&workspace("w1", None), &mut addresses()).unwrap();
        let second = build_space(&workspace("w2", None), &mut addresses()).unwrap();
        let mut doc = json!({"spaces": [{"id": "theirs", "name": "", "folder": "", "tabs": []}],
            "top": true});
        append_spaces(&mut doc, &[first.value.clone(), second.value.clone()]).unwrap();
        assert_eq!(doc["spaces"].as_array().unwrap().len(), 3);
        assert_eq!(doc["top"], true);
        // The same workspaces built again (fresh ids) add nothing.
        let again = build_space(&workspace("w1", None), &mut addresses()).unwrap();
        let before = doc.clone();
        append_spaces(&mut doc, &[again.value]).unwrap();
        assert_eq!(doc, before);
        assert_eq!(
            imported_sources(&doc),
            HashSet::from(["w1".to_owned(), "w2".to_owned()])
        );
        let mut empty = Value::Null;
        append_spaces(&mut empty, &[first.value]).unwrap();
        assert_eq!(empty["spaces"].as_array().unwrap().len(), 1);
    }

    /// herdr-app's document types (`app:src/mirror.rs:9-43`, `app:src/layout.rs:516-597`):
    /// unknown space and tab fields are kept, unknown node and top-level fields are not.
    mod herdr_app {
        use serde::{Deserialize, Serialize};
        use serde_json::{Map, Value};

        #[derive(Serialize, Deserialize)]
        pub(super) struct Document {
            #[serde(default)]
            pub spaces: Vec<Space>,
        }

        #[derive(Serialize, Deserialize)]
        pub(super) struct Space {
            #[serde(default)]
            pub id: String,
            #[serde(default)]
            pub name: String,
            #[serde(default)]
            pub folder: String,
            #[serde(default)]
            pub tabs: Vec<Tab>,
            #[serde(flatten)]
            pub rest: Map<String, Value>,
        }

        #[derive(Serialize, Deserialize)]
        pub(super) struct Tab {
            #[serde(default)]
            pub id: String,
            #[serde(default)]
            pub name: String,
            pub root: Node,
            #[serde(flatten)]
            pub rest: Map<String, Value>,
        }

        #[derive(Serialize, Deserialize)]
        pub(super) struct Node {
            #[serde(default)]
            pub id: String,
            #[serde(rename = "type")]
            pub kind: String,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pub children: Vec<Node>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub content: Option<Value>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub size: Option<Value>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub title: Option<String>,
        }
    }

    #[test]
    fn the_worktree_field_survives_herdr_app_rewriting_the_document() {
        let built = build_space(&workspace("w1", None), &mut addresses()).unwrap();
        let doc = json!({"spaces": [built.value], "dropped_by_herdr_app": 1});
        let parsed: herdr_app::Document = serde_json::from_value(doc).unwrap();
        let rewritten = serde_json::to_value(parsed).unwrap();
        assert!(rewritten.get("dropped_by_herdr_app").is_none());
        let space = rewritten["spaces"][0].as_object().unwrap();
        let fields = space_fields(space);
        assert_eq!(fields.worktree, workspace("w1", None).worktree_space);
        assert_eq!(fields.source.as_deref(), Some("w1"));
        assert_eq!(
            imported_sources(&rewritten),
            HashSet::from(["w1".to_owned()])
        );
        crate::shared_layout::validate::validate(&rewritten).unwrap();
    }

    #[test]
    fn setting_the_worktree_keeps_other_herdr_fields() {
        let mut space = Map::new();
        space.insert(SPACE_FIELD.into(), json!({"source": "w1", "future": 2}));
        let worktree = workspace("w1", None).worktree_space;
        set_space_worktree(&mut space, worktree.as_ref());
        assert_eq!(space_fields(&space).worktree, worktree);
        assert_eq!(space[SPACE_FIELD]["future"], 2);
        set_space_worktree(&mut space, None);
        assert_eq!(space[SPACE_FIELD], json!({"source": "w1", "future": 2}));
        let mut bare = Map::new();
        set_space_worktree(&mut bare, None);
        assert!(bare.is_empty());
    }
}
