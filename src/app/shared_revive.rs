//! With layout sharing on, a stop that ends every pane records the layout in session.json,
//! and the next start brings every pane back. Without that record, a pane herdr had whose
//! program is gone is closed in the document instead.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::Value;
use tracing::{info, warn};

use super::App;
use crate::persist::{SharedLayoutSnapshot, SharedPaneSnapshot, StoppedSharedLayout};
use crate::shared_layout::revive::{self, ReviveBlock};
use crate::shared_layout::write::{self, PaneIdentity, SetError};
use crate::shared_layout::{ops, SharedLayout};

pub(crate) const REVIVE_FAILED_TITLE: &str = "Layout not brought back";

impl App {
    /// Records in session.json, at once, that a stop is ending every pane: the document as
    /// applied and the private pane data, taken before the programs end.
    pub(crate) fn record_shared_layout_stop(&mut self) {
        if !self.layout_is_shared() {
            return;
        }
        let Some(document) = self.shared_layout.applied.clone() else {
            return;
        };
        let captured = crate::persist::capture(
            &self.state.workspaces,
            &self.state.terminals,
            &self.terminal_runtimes,
            self.state.active,
            self.state.selected,
        );
        let mut layout = self.capture_shared_private(&captured.workspaces);
        layout.stopped = None;
        let stopped = match self.shared_layout.stopped.take() {
            Some(pending) => merge_pending(pending, document, layout),
            None => StoppedSharedLayout { document, layout },
        };
        info!(
            terminals = ops::all_terminals(&stopped.document).len(),
            "recording the shared layout at stop"
        );
        self.shared_layout.stopped = Some(stopped);
        self.save_session_now();
    }

    /// Start-up after a recorded stop: gives every saved pane a fresh shell, recreating what
    /// herdr-app pruned, in one write. Returns the document to go on with. A lost race or a
    /// read-only document keeps the record for the next start.
    pub(super) fn revive_stopped_layout(
        &mut self,
        stopped: &StoppedSharedLayout,
        value: Value,
        version: u64,
    ) -> (Value, u64) {
        let readable = SharedLayout::decode(value.clone(), version).index.is_ok()
            && crate::shared_layout::validate::validate(&value).is_ok();
        if !readable {
            self.revive_failed("herdr-app's layout is read-only".into());
            return (value, version);
        }
        let Some(mut backend) = self.shared_layout.backend.take() else {
            return (value, version);
        };
        let live = match backend.live_addresses() {
            Ok(live) => live,
            Err(err) => {
                self.shared_layout.backend = Some(backend);
                self.revive_failed(format!("cannot list herdr-core terminals: {err}"));
                return (value, version);
            }
        };
        let plan = revive::plan(&stopped.document, &value, &live);
        if plan.blocks.is_empty() {
            self.shared_layout.backend = Some(backend);
            info!("nothing of the stopped layout needs bringing back");
            self.shared_layout.stopped = None;
            return (value, version);
        }
        let size = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let mut addresses = HashMap::new();
        let mut started = Vec::new();
        for block in &plan.blocks {
            let saved = stopped.layout.panes.get(&block.saved_address);
            let cwd = saved
                .and_then(|pane| pane.cwd.clone())
                .filter(|cwd| cwd.is_dir())
                .or_else(|| space_folder(&plan.doc, &block.space))
                .unwrap_or_else(super::shared_source::home_dir);
            let identity = self.revival_identity(&plan.doc, block);
            let spec =
                self.terminal_spec(cwd, Vec::new(), size, &block.space, &block.tab, identity);
            match backend.run_terminal(&spec) {
                Ok(address) => {
                    addresses.insert(block.node.clone(), address.clone());
                    started.push((block.saved_address.clone(), address, spec.key));
                }
                Err(err) => {
                    warn!(node = block.node, %err, "cannot start a shell for a stopped pane")
                }
            }
        }
        let mut doc = plan.doc;
        revive::set_addresses(&mut doc, &addresses);
        let written = match crate::shared_layout::validate::validate(&doc) {
            Ok(()) => backend.set(&doc, version),
            Err(reason) => Err(SetError::Failed(reason)),
        };
        let outcome = match written {
            Ok(new_version) => {
                info!(
                    panes = started.len(),
                    recreated_spaces = plan.recreated_spaces.len(),
                    recreated_tabs = plan.recreated_tabs.len(),
                    recreated_blocks = plan.blocks.iter().filter(|block| block.recreated).count(),
                    "brought the stopped layout back"
                );
                self.shared_layout.stopped = None;
                self.shared_layout.revived = true;
                for (old, new, key) in &started {
                    self.move_private_to_fresh_shell(&stopped.layout, old, new, key);
                }
                (doc, new_version)
            }
            Err(err) => {
                for (_, address, _) in &started {
                    backend.kill_terminal(address);
                }
                let reason = match err {
                    SetError::Conflict => "herdr-app's layout changed meanwhile".to_owned(),
                    SetError::Failed(reason) => reason,
                };
                let current = backend.get().unwrap_or((value, version));
                self.shared_layout.backend = Some(backend);
                self.revive_failed(reason);
                return current;
            }
        };
        self.shared_layout.backend = Some(backend);
        outcome
    }

    /// Start-up without a recorded stop: closes, through the normal close intent, the blocks
    /// herdr had whose terminal is gone. Returns the document to go on with.
    pub(super) fn close_dead_shared_panes(&mut self, value: Value, version: u64) -> (Value, u64) {
        let known: HashSet<String> = self.shared_layout.private.keys().cloned().collect();
        if known.is_empty() || crate::shared_layout::validate::validate(&value).is_err() {
            return (value, version);
        }
        let Some(backend) = self.shared_layout.backend.as_mut() else {
            return (value, version);
        };
        let live = match backend.live_addresses() {
            Ok(live) => live,
            Err(err) => {
                warn!(%err, "cannot list herdr-core terminals; ended panes stay in the layout");
                return (value, version);
            }
        };
        let dead = revive::dead_blocks(&value, &known, &live);
        if dead.is_empty() {
            return (value, version);
        }
        let intents: Vec<ops::Intent> = dead
            .iter()
            .map(|pane| ops::Intent::ClosePane { pane: pane.clone() })
            .collect();
        match write::write(backend.as_mut(), &intents, &mut std::thread::sleep) {
            Ok(written) => {
                info!(
                    panes = dead.len(),
                    "closed panes whose program ended while herdr was not running"
                );
                for address in known.iter().filter(|address| !live.contains(*address)) {
                    self.shared_layout.private.remove(address);
                }
                (written.value, written.version)
            }
            Err(err) => {
                warn!(%err, "cannot close ended panes in herdr-app's layout");
                (value, version)
            }
        }
    }

    fn revive_failed(&mut self, reason: String) {
        warn!(
            reason,
            "the layout from before the stop is not brought back; trying again at the next start"
        );
        self.shared_layout.revive_failure = Some(reason);
    }

    /// Shows why the stopped layout was not brought back, over any notice the apply gave.
    pub(super) fn show_revive_failure(&mut self) {
        let Some(reason) = self.shared_layout.revive_failure.take() else {
            return;
        };
        self.state.toast = Some(super::state::ToastNotification {
            kind: super::ToastKind::NeedsAttention,
            title: REVIVE_FAILED_TITLE.to_owned(),
            context: format!(
                "the panes ended by the last stop stay closed for now ({reason}); the next start tries again"
            ),
            position: None,
            target: None,
        });
    }

    /// The herdr ids a revived pane will have, recorded in the saved view so the apply that
    /// follows gives them.
    fn revival_identity(&mut self, doc: &Value, block: &ReviveBlock) -> PaneIdentity {
        let view = self.shared_layout.view.get_or_insert_with(Default::default);
        let workspace_id = view
            .spaces
            .entry(block.space.clone())
            .or_default()
            .workspace_id
            .get_or_insert_with(crate::workspace::generate_workspace_id)
            .clone();
        let space_tabs = space_tab_ids(doc, &block.space);
        let tab_number = match view.tabs.get(&block.tab).and_then(|tab| tab.number) {
            Some(number) => number,
            None => {
                let next = space_tabs
                    .iter()
                    .filter_map(|tab| view.tabs.get(tab)?.number)
                    .max()
                    .unwrap_or(0)
                    + 1;
                view.tabs.entry(block.tab.clone()).or_default().number = Some(next);
                next
            }
        };
        let pane_number = match view
            .panes
            .get(&block.saved_address)
            .and_then(|pane| pane.number)
        {
            Some(number) => number,
            None => {
                let in_space = space_addresses(doc, &block.space);
                let next = view
                    .panes
                    .iter()
                    .filter(|(address, _)| in_space.contains(*address))
                    .filter_map(|(_, pane)| pane.number)
                    .max()
                    .unwrap_or(0)
                    + 1;
                view.panes
                    .entry(block.saved_address.clone())
                    .or_default()
                    .number = Some(next);
                next
            }
        };
        PaneIdentity {
            tab_id: crate::workspace::public_tab_id_for_number(&workspace_id, tab_number),
            pane_id: crate::workspace::public_pane_id_for_number(&workspace_id, pane_number),
            workspace_id,
        }
    }

    /// Moves a pane's private data from its ended terminal to its fresh shell; a saved pid
    /// of 0 makes the attach treat the shell as a restart, so an agent is resumed once.
    fn move_private_to_fresh_shell(
        &mut self,
        stopped: &SharedLayoutSnapshot,
        old: &str,
        new: &str,
        key: &str,
    ) {
        let view = self.shared_layout.view.get_or_insert_with(Default::default);
        let mut entry: SharedPaneSnapshot = view
            .panes
            .remove(old)
            .or_else(|| stopped.panes.get(old).cloned())
            .unwrap_or_default();
        entry.key = Some(key.to_owned());
        entry.core_pid = Some(0);
        view.panes.insert(new.to_owned(), entry.clone());
        self.shared_layout.private.remove(old);
        self.shared_layout.private.insert(new.to_owned(), entry);
    }
}

/// A pending revival's record merged with a newer stop: the document applied now, plus the
/// saved spaces it does not hold, so a second stop forgets nothing still to bring back.
fn merge_pending(
    pending: StoppedSharedLayout,
    document: Value,
    layout: SharedLayoutSnapshot,
) -> StoppedSharedLayout {
    let mut document = document;
    let present: HashSet<String> = space_ids(&document).into_iter().collect();
    if let Some(spaces) = document.get_mut("spaces").and_then(Value::as_array_mut) {
        for space in pending
            .document
            .get("spaces")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if space
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !present.contains(id))
            {
                spaces.push(space.clone());
            }
        }
    }
    let mut merged = pending.layout;
    merged.active_space = layout.active_space.or(merged.active_space);
    merged.spaces.extend(layout.spaces);
    merged.tabs.extend(layout.tabs);
    merged.panes.extend(layout.panes);
    StoppedSharedLayout {
        document,
        layout: merged,
    }
}

fn space_ids(doc: &Value) -> Vec<String> {
    doc.get("spaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|space| Some(space.get("id")?.as_str()?.to_owned()))
        .collect()
}

fn space_folder(doc: &Value, space: &str) -> Option<PathBuf> {
    ops::find_space_value(doc, space)?
        .get("folder")?
        .as_str()
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
        .filter(|folder| folder.is_dir())
}

fn space_tab_ids(doc: &Value, space: &str) -> Vec<String> {
    ops::find_space_value(doc, space)
        .and_then(|space| space.get("tabs"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tab| Some(tab.get("id")?.as_str()?.to_owned()))
        .collect()
}

fn space_addresses(doc: &Value, space: &str) -> HashSet<String> {
    let mut out = Vec::new();
    if let Some(space) = ops::find_space_value(doc, space) {
        for tab in space
            .get("tabs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(root) = tab.get("root") {
                ops::terminal_addresses(root, &mut out);
            }
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use serde_json::{json, Value};

    use super::*;
    use crate::app::session::SessionSaveJobView;
    use crate::app::shared_source::tests::{app, FakeBackend};
    use crate::persist::{PaneAgentSessionSnapshot, SharedSpaceSnapshot, SharedTabSnapshot};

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
        json!({"id": id, "name": id, "folder": "", "tabs": tabs})
    }

    /// Space `sa`: tab `ta` = row[pa, column sc[pb, pc]], tab `tb` = [pd]; space `sb`: tab `tc` = [pe].
    fn stopped_doc() -> Value {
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

    fn foreign_space(address: &str) -> Value {
        space("sf", vec![tab("tf", vec![block("pf", address, None)])])
    }

    fn agent_session() -> PaneAgentSessionSnapshot {
        PaneAgentSessionSnapshot {
            source: "herdr:opencode".into(),
            agent: "opencode".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "opencode-session".into(),
        }
    }

    fn private_layout(folder: &std::path::Path) -> SharedLayoutSnapshot {
        let pane = |number, cwd: Option<&std::path::Path>| SharedPaneSnapshot {
            number: Some(number),
            key: Some(format!("hk_old{number}")),
            core_pid: Some(4000 + number as u32),
            cwd: cwd.map(std::path::Path::to_path_buf),
            ..Default::default()
        };
        let mut panes = BTreeMap::new();
        panes.insert(
            "t1".to_owned(),
            SharedPaneSnapshot {
                agent_session: Some(agent_session()),
                ..pane(1, Some(folder))
            },
        );
        panes.insert("t2".to_owned(), pane(2, None));
        panes.insert("t3".to_owned(), pane(3, None));
        panes.insert("t4".to_owned(), pane(4, None));
        panes.insert("t5".to_owned(), pane(1, None));
        let space = |id: &str, tab: &str| SharedSpaceSnapshot {
            workspace_id: Some(id.to_owned()),
            active_tab: Some(tab.to_owned()),
        };
        let tab = |number| SharedTabSnapshot {
            number: Some(number),
            focus: None,
            zoomed: false,
        };
        SharedLayoutSnapshot {
            active_space: Some("sa".into()),
            spaces: BTreeMap::from([
                ("sa".to_owned(), space("w1", "ta")),
                ("sb".to_owned(), space("w2", "tc")),
            ]),
            tabs: BTreeMap::from([
                ("ta".to_owned(), tab(1)),
                ("tb".to_owned(), tab(2)),
                ("tc".to_owned(), tab(1)),
            ]),
            panes,
            stopped: None,
        }
    }

    fn with_stop(folder: &std::path::Path) -> SharedLayoutSnapshot {
        let layout = private_layout(folder);
        SharedLayoutSnapshot {
            stopped: Some(Box::new(StoppedSharedLayout {
                document: stopped_doc(),
                layout: layout.clone(),
            })),
            ..layout
        }
    }

    fn backend(current: Value, alive: &[&str]) -> FakeBackend {
        let backend = FakeBackend::with(current, 3);
        backend.0.lock().unwrap().alive = Some(alive.iter().map(|a| (*a).to_owned()).collect());
        backend
    }

    fn folder() -> std::path::PathBuf {
        let folder = std::env::temp_dir().join("herdr-revive-test-folder");
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// The document with every terminal address replaced by `*`, to compare structure.
    fn shape(doc: &Value) -> Value {
        let mut doc = doc.clone();
        fn walk(node: &mut Value) {
            if let Some(content) = node.get_mut("content") {
                content["terminal"] = json!("*");
            }
            if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
                children.iter_mut().for_each(walk);
            }
        }
        for space in doc["spaces"].as_array_mut().unwrap() {
            for tab in space["tabs"].as_array_mut().unwrap() {
                walk(&mut tab["root"]);
            }
        }
        doc
    }

    fn addresses(doc: &Value) -> HashSet<String> {
        ops::all_terminals(doc).into_iter().collect()
    }

    fn saved_stop(app: &App) -> Option<Box<StoppedSharedLayout>> {
        let SessionSaveJobView::Save(snapshot) = app.saved_view() else {
            panic!("expected a save");
        };
        snapshot.shared_layout.and_then(|shared| shared.stopped)
    }

    #[tokio::test]
    async fn a_stop_with_every_block_still_there_gives_each_a_fresh_shell_in_one_write() {
        let folder = folder();
        let backend = backend(stopped_doc(), &[]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder)));

        let (doc, version, sets) = backend.doc();
        assert_eq!((version, sets), (4, 1), "one write for the whole layout");
        assert_eq!(shape(&doc), shape(&stopped_doc()), "same ids and structure");
        let fresh: HashSet<String> = (101..=105).map(|n| format!("t{n}")).collect();
        assert_eq!(addresses(&doc), fresh, "every block has its new address");
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.runs.len(), 5);
        let first = &shared.runs[0];
        assert_eq!(first.cwd, folder, "the pane's saved folder");
        assert_eq!((first.space.as_str(), first.tab.as_str()), ("sa", "ta"));
        assert_eq!(first.identity.pane_id, "w1:p1");
        assert!(first.key.starts_with("hk_"), "{}", first.key);
        assert!(shared.killed.is_empty());
        drop(shared);

        assert!(app.shared_layout.stopped.is_none(), "the marker is cleared");
        assert!(saved_stop(&app).is_none());
        let ids: Vec<_> = app
            .state
            .workspaces
            .iter()
            .map(|ws| ws.id.clone())
            .collect();
        assert_eq!(ids, vec!["w1".to_owned(), "w2".to_owned()]);
        // The agent pane's session reference moved to its fresh shell.
        let ws = &app.state.workspaces[0];
        let pa = ws.tabs[0].layout.pane_ids()[0];
        let terminal = &app.state.terminals[ws.tabs[0].terminal_id(pa).unwrap()];
        assert_eq!(
            terminal
                .persisted_agent_session
                .as_ref()
                .map(|session| session.session_ref.value.as_str()),
            Some("opencode-session")
        );
    }

    #[tokio::test]
    async fn a_pruned_block_is_recreated_in_its_column() {
        let mut current = stopped_doc();
        current["spaces"][0]["tabs"][0]["root"]["children"][1] = block("pb", "t2", Some(0.75));
        let backend = backend(current, &[]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder())));
        let (doc, _, sets) = backend.doc();
        assert_eq!(sets, 1);
        assert_eq!(shape(&doc), shape(&stopped_doc()));
        assert_eq!(addresses(&doc).len(), 5);
        assert_eq!(app.state.workspaces[0].tabs[0].panes.len(), 3);
    }

    #[tokio::test]
    async fn a_pruned_tab_is_recreated_in_place() {
        let mut current = stopped_doc();
        current["spaces"][0]["tabs"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        let backend = backend(current, &[]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder())));
        let (doc, _, _) = backend.doc();
        assert_eq!(shape(&doc), shape(&stopped_doc()));
        let numbers: Vec<_> = app.state.workspaces[0]
            .tabs
            .iter()
            .map(|tab| tab.number)
            .collect();
        assert_eq!(numbers, vec![1, 2]);
    }

    #[tokio::test]
    async fn a_pruned_space_is_recreated_and_a_foreign_space_left_alone() {
        let mut current = stopped_doc();
        let spaces = current["spaces"].as_array_mut().unwrap();
        spaces.remove(1);
        spaces.push(foreign_space("t9"));
        let backend = backend(current, &["t9"]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder())));
        let (doc, _, _) = backend.doc();
        let ids: Vec<_> = doc["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|space| space["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["sa", "sb", "sf"]);
        assert_eq!(doc["spaces"][2], foreign_space("t9"), "untouched");
        let shared = backend.0.lock().unwrap();
        assert_eq!(shared.runs.len(), 5);
        assert!(shared.runs.iter().all(|run| run.space != "sf"));
        drop(shared);
        assert_eq!(app.state.workspaces.len(), 3);
        assert_eq!(app.state.workspaces[1].id, "w2", "the saved workspace id");
    }

    #[tokio::test]
    async fn everything_pruned_by_herdr_app_comes_back() {
        let backend = backend(json!({"spaces": []}), &[]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder())));
        let (doc, _, sets) = backend.doc();
        assert_eq!(sets, 1);
        assert_eq!(shape(&doc), shape(&stopped_doc()));
        assert!(app.shared_layout.pending_import.is_empty());
    }

    #[tokio::test]
    async fn without_a_stop_nothing_is_revived_and_dead_panes_herdr_had_are_closed() {
        let mut current = stopped_doc();
        current["spaces"]
            .as_array_mut()
            .unwrap()
            .push(foreign_space("t8"));
        // t5 (pe, alone in space sb) ended; t8 is a foreign pane that ended too.
        let backend = backend(current, &["t1", "t2", "t3", "t4"]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(private_layout(&folder())));
        let (doc, _, sets) = backend.doc();
        assert_eq!(sets, 1, "one close write");
        let ids: Vec<_> = doc["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|space| space["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["sa", "sf"],
            "pe closed, and with it its tab and space"
        );
        assert_eq!(doc["spaces"][0], stopped_doc()["spaces"][0]);
        assert_eq!(doc["spaces"][1], foreign_space("t8"), "never herdr's");
        assert!(backend.0.lock().unwrap().runs.is_empty(), "nothing revived");
    }

    #[tokio::test]
    async fn without_a_stop_a_read_only_document_is_not_written() {
        let mut current = stopped_doc();
        current["spaces"][0]["tabs"][0]["root"]["children"][0]["type"] = json!("sidebar");
        let backend = backend(current, &[]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(private_layout(&folder())));
        assert_eq!(backend.doc().2, 0);
    }

    #[tokio::test]
    async fn a_lost_race_ends_the_fresh_shells_and_keeps_the_marker() {
        let backend = backend(stopped_doc(), &[]);
        {
            let mut shared = backend.0.lock().unwrap();
            shared.store.conflicts = 1;
            shared.store.foreign = Some(Box::new(|value: &mut Value| {
                *value = json!({"spaces": [foreign_space("t9")]});
            }));
        }
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder())));
        let (doc, _, _) = backend.doc();
        assert_eq!(doc, json!({"spaces": [foreign_space("t9")]}), "theirs wins");
        let shared = backend.0.lock().unwrap();
        let started: Vec<String> = (101..=105).map(|n| format!("t{n}")).collect();
        assert_eq!(shared.killed, started, "the fresh shells end");
        drop(shared);
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.title.as_str()),
            Some(REVIVE_FAILED_TITLE)
        );
        let kept = saved_stop(&app).expect("the marker stays for the next start");
        assert_eq!(kept.document, stopped_doc(), "and so does the saved copy");
        assert!(kept.layout.panes.contains_key("t1"));
    }

    #[tokio::test]
    async fn a_read_only_document_keeps_the_marker_and_starts_nothing() {
        let mut current = stopped_doc();
        current["spaces"][0]["tabs"][0]["root"]["children"][0]["type"] = json!("sidebar");
        let backend = backend(current, &[]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, Some(with_stop(&folder())));
        let shared = backend.0.lock().unwrap();
        assert!(shared.runs.is_empty());
        assert_eq!(shared.store.sets, 0);
        drop(shared);
        assert!(app.shared_layout.stopped.is_some());
        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.title.as_str()),
            Some(REVIVE_FAILED_TITLE)
        );
    }

    #[tokio::test]
    async fn a_stop_records_the_applied_document_and_each_panes_folder() {
        let backend = backend(stopped_doc(), &["t1", "t2", "t3", "t4", "t5"]);
        let mut app = app(&backend);
        app.start_shared_layout(Vec::new(), None, None);
        assert!(app.shared_layout.stopped.is_none());
        app.record_shared_layout_stop();
        let stopped = saved_stop(&app).expect("recorded");
        assert_eq!(stopped.document, stopped_doc());
        assert_eq!(stopped.layout.spaces.len(), 2);
        assert_eq!(stopped.layout.panes.len(), 5);
        assert!(stopped.layout.panes.values().all(|pane| pane.cwd.is_some()));
        assert!(stopped.layout.stopped.is_none());
    }

    #[test]
    fn a_second_stop_keeps_the_spaces_a_pending_revival_still_owes() {
        let pending = StoppedSharedLayout {
            document: stopped_doc(),
            layout: private_layout(&folder()),
        };
        let now = json!({"spaces": [foreign_space("t9")]});
        let merged = merge_pending(pending, now, SharedLayoutSnapshot::default());
        let ids: Vec<_> = merged.document["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|space| space["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["sf", "sa", "sb"]);
        assert_eq!(merged.layout.panes.len(), 5);
    }
}
