//! Decides whether a `herdr-app` document is safe to edit and to write.
//!
//! The rules mirror what herdr-app's decoder accepts (`app:src/mirror.rs:9-43`,
//! `app:src/layout.rs:515-616`), plus what the TUI needs to address nodes: every space, tab and
//! node has a unique, non-empty id, and each tab's root carries the tab's id
//! (`app:src/model.rs:115-125`). A value that fails is never written.

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::doc::check_node;

/// Core's limit on one document's serialized JSON (`core:schema/README.md`, Documents).
const MAX_BYTES: usize = 1024 * 1024;

pub(crate) fn validate(doc: &Value) -> Result<(), String> {
    let top = match doc {
        // An unwritten document.
        Value::Null => return Ok(()),
        Value::Object(top) => top,
        _ => return Err("the document is not a JSON object".into()),
    };
    let size = serde_json::to_vec(doc)
        .map_err(|err| err.to_string())?
        .len();
    if size > MAX_BYTES {
        return Err(format!("the document is {size} bytes, over core's 1 MiB"));
    }
    let spaces = match top.get("spaces") {
        None => return Ok(()),
        Some(Value::Array(spaces)) => spaces,
        Some(_) => return Err("\"spaces\" is not a list".into()),
    };
    let mut ids = Ids::default();
    for space in spaces {
        validate_space(space, &mut ids)?;
    }
    Ok(())
}

#[derive(Default)]
struct Ids {
    spaces: HashSet<String>,
    nodes: HashSet<String>,
}

impl Ids {
    fn claim(set: &mut HashSet<String>, id: &str, what: &str) -> Result<(), String> {
        if id.is_empty() {
            return Err(format!("a {what} has no id"));
        }
        if !set.insert(id.to_owned()) {
            return Err(format!("the id \"{id}\" is used twice"));
        }
        Ok(())
    }
}

/// serde's `String` with a default: missing is fine, anything but a string (null too) is not.
fn text<'a>(object: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a str, String> {
    match object.get(key) {
        None => Ok(""),
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(format!("a {what}'s \"{key}\" is not a string")),
    }
}

fn validate_space(space: &Value, ids: &mut Ids) -> Result<(), String> {
    let space = space.as_object().ok_or("a space is not a JSON object")?;
    let id = text(space, "id", "space")?;
    text(space, "name", "space")?;
    text(space, "folder", "space")?;
    Ids::claim(&mut ids.spaces, id, "space")?;
    let tabs = match space.get("tabs") {
        None => return Ok(()),
        Some(Value::Array(tabs)) => tabs,
        Some(_) => return Err(format!("space \"{id}\" has \"tabs\" that is not a list")),
    };
    for tab in tabs {
        validate_tab(tab, ids)?;
    }
    Ok(())
}

fn validate_tab(tab: &Value, ids: &mut Ids) -> Result<(), String> {
    let tab = tab.as_object().ok_or("a tab is not a JSON object")?;
    let id = text(tab, "id", "tab")?;
    text(tab, "name", "tab")?;
    Ids::claim(&mut ids.nodes, id, "tab")?;
    let Some(root) = tab.get("root") else {
        return Ok(());
    };
    if root.get("id").and_then(Value::as_str) != Some(id) {
        return Err(format!("tab \"{id}\"'s root does not carry the tab's id"));
    }
    validate_node(root, true, ids)
}

fn validate_node(node: &Value, is_root: bool, ids: &mut Ids) -> Result<(), String> {
    check_node(node, is_root)?;
    if !is_root {
        let id = node.get("id").and_then(Value::as_str).unwrap_or_default();
        Ids::claim(&mut ids.nodes, id, "node")?;
    }
    if node.get("type").and_then(Value::as_str) == Some("block") {
        return Ok(());
    }
    for child in node
        .get("children")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        validate_node(child, false, ids)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with_child(child: Value) -> Value {
        json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [child]}}]}]})
    }

    #[test]
    fn the_round_trip_fixture_and_an_unwritten_document_are_editable() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/herdr-app-layout-round-trip.json"
        ))
        .unwrap();
        assert_eq!(validate(&fixture), Ok(()));
        assert_eq!(validate(&Value::Null), Ok(()));
        assert_eq!(validate(&json!({})), Ok(()));
    }

    #[test]
    fn every_herdr_app_rejection_is_refused() {
        let nodes = [
            json!({"id": "x", "type": "grid", "children": []}),
            json!({"id": "x", "type": "block", "content": {"web": "https://x"}}),
            json!({"id": "x", "type": "block", "content": "t1"}),
            json!({"id": "x", "type": "block"}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "corners": {}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "options": {}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "size": {"em": 3}}),
            json!({"id": "x", "type": "block", "content": {"terminal": "t1"}, "hidden": "no"}),
            json!({"id": 5, "type": "block", "content": {"terminal": "t1"}}),
            json!({"id": "x", "type": "stack", "children": [], "header": {"reveal": "hover"}}),
            json!({"id": "x", "type": "column"}),
            json!({"id": "x", "type": "row", "children": [{"id": "y", "type": "sidebar"}]}),
        ];
        for node in nodes {
            assert!(validate(&with_child(node.clone())).is_err(), "{node}");
        }
        let documents = [
            json!([1]),
            json!({"spaces": {}}),
            json!({"spaces": ["nope"]}),
            json!({"spaces": [{"id": "s", "name": null}]}),
            json!({"spaces": [{"id": "s", "tabs": null}]}),
            json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "name": 3}]}]}),
        ];
        for document in documents {
            assert!(validate(&document).is_err(), "{document}");
        }
    }

    #[test]
    fn ids_must_be_present_unique_and_roots_carry_their_tab_id() {
        let block = |id: &str| json!({"id": id, "type": "block", "content": {"terminal": "t1"}});
        assert!(validate(&with_child(block(""))).is_err());
        assert!(
            validate(&with_child(block("t"))).is_err(),
            "a node reuses the tab id"
        );
        let twice = json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "t", "type": "row", "children": [block("p"), block("p")]}}]}]});
        assert!(validate(&twice).is_err());
        let spaces = json!({"spaces": [{"id": "s"}, {"id": "s"}]});
        assert!(validate(&spaces).is_err());
        let root = json!({"spaces": [{"id": "s", "tabs": [{"id": "t", "root":
            {"id": "other", "type": "row", "children": [block("p")]}}]}]});
        assert!(validate(&root).is_err());
        assert_eq!(validate(&with_child(block("p"))), Ok(()));
    }

    #[test]
    fn an_oversized_document_is_refused() {
        let big = "x".repeat(MAX_BYTES);
        let doc = json!({"spaces": [{"id": "s", "name": big}]});
        assert!(validate(&doc).is_err());
    }
}
