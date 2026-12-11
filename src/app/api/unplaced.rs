//! Live terminals of the session that the shared layout does not show, and placing one.

use std::collections::HashSet;
use std::time::Instant;

use serde_json::Value;
use tracing::{debug, warn};

use super::responses::{encode_error, encode_success};
use super::App;
use crate::api::schema::{ResponseResult, SplitDirection, TerminalPlaceParams};
use crate::shared_layout::ops::{self, Axis, Intent};
use crate::shared_layout::unplaced::Placement;

const NOT_SHARED: &str =
    "placing a terminal needs `[core] share_layout = true` on the core backend";

impl App {
    /// A fresh listing of the core's live terminals.
    pub(crate) fn handle_core_terminals_listed(&mut self, terminals: Vec<Value>) {
        let changed = if self.layout_is_shared() {
            let (placed, attached, session) = self.placement_facts();
            let placement = Placement {
                placed: &placed,
                attached: &attached,
                session: &session,
            };
            self.shared_layout
                .unplaced
                .update(terminals, &placement, Instant::now())
        } else {
            self.shared_layout.unplaced.clear()
        };
        if changed {
            self.unplaced_changed();
        }
    }

    /// Recomputes the unplaced terminals after the applied layout changed.
    pub(crate) fn refresh_unplaced_terminals(&mut self) {
        if !self.layout_is_shared() {
            return;
        }
        let (placed, attached, session) = self.placement_facts();
        let placement = Placement {
            placed: &placed,
            attached: &attached,
            session: &session,
        };
        if self
            .shared_layout
            .unplaced
            .refresh(&placement, Instant::now())
        {
            self.unplaced_changed();
        }
    }

    /// Changes whenever the unplaced list does; None while the layout is not shared.
    pub(crate) fn unplaced_revision(&self) -> Option<u64> {
        self.layout_is_shared()
            .then(|| self.shared_layout.unplaced.revision())
    }

    /// What clients show of the unplaced terminals; None while the layout is not shared.
    pub(crate) fn unplaced_projection(
        &self,
        boot_id: &str,
    ) -> Option<crate::protocol::endpoint::EndpointUnplacedTerminals> {
        if !self.layout_is_shared() {
            return None;
        }
        let unplaced = &self.shared_layout.unplaced;
        let terminals = unplaced
            .visible()
            .iter()
            .map(
                |terminal| crate::protocol::endpoint::EndpointUnplacedTerminal {
                    address: terminal.address.clone(),
                    label: terminal
                        .name
                        .clone()
                        .or_else(|| terminal.program.clone())
                        .unwrap_or_else(|| terminal.address.clone()),
                    cwd: terminal.cwd.clone(),
                    status: terminal.status.clone(),
                    lost: terminal.lost,
                },
            )
            .collect();
        Some(crate::protocol::endpoint::EndpointUnplacedTerminals {
            boot_id: boot_id.to_owned(),
            revision: unplaced.revision(),
            terminals,
        })
    }

    fn unplaced_changed(&mut self) {
        debug!(
            count = self.shared_layout.unplaced.visible().len(),
            "unplaced herdr-core terminals changed"
        );
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
    }

    fn placement_facts(&self) -> (HashSet<String>, HashSet<String>, String) {
        let placed = self
            .shared_layout
            .applied
            .as_ref()
            .map(ops::all_terminals)
            .unwrap_or_default()
            .into_iter()
            .collect();
        #[cfg(unix)]
        let facts = (
            crate::core_backend::attached_addresses(),
            crate::core_backend::own_session_label(),
        );
        #[cfg(not(unix))]
        let facts = (HashSet::new(), String::new());
        (placed, facts.0, facts.1)
    }

    pub(super) fn handle_terminal_unplaced_list(&mut self, id: String) -> String {
        let terminals = if self.layout_is_shared() {
            self.shared_layout.unplaced.visible().to_vec()
        } else {
            Vec::new()
        };
        encode_success(id, ResponseResult::UnplacedTerminalList { terminals })
    }

    pub(super) fn handle_terminal_place(
        &mut self,
        id: String,
        params: TerminalPlaceParams,
    ) -> String {
        if !self.layout_is_shared() {
            return encode_error(id, "layout_not_shared", NOT_SHARED);
        }
        if let Some(reason) = self.shared_layout.read_only.clone() {
            return encode_error(
                id,
                "mirrored_layout",
                format!("cannot place a terminal: {reason}"),
            );
        }
        let address = params.address.trim().to_owned();
        if self.shared_layout.unplaced.get(&address).is_none() {
            self.relist_core_terminals();
        }
        let Some(terminal) = self.shared_layout.unplaced.get(&address).cloned() else {
            return encode_error(
                id,
                "terminal_not_found",
                format!("{address} is not an unplaced terminal of this session"),
            );
        };
        let target = match (&params.pane_id, &params.tab_id) {
            (Some(pane_id), _) => self.parse_pane_id(pane_id),
            (None, Some(tab_id)) => self.parse_tab_id(tab_id).and_then(|(ws_idx, tab_idx)| {
                let tab = self.state.workspaces.get(ws_idx)?.tabs.get(tab_idx)?;
                Some((ws_idx, tab.layout.focused()))
            }),
            (None, None) => self.state.active.and_then(|ws_idx| {
                Some((
                    ws_idx,
                    self.state.workspaces.get(ws_idx)?.focused_pane_id()?,
                ))
            }),
        };
        let Some((ws_idx, target_pane)) = target else {
            return encode_error(id, "pane_not_found", "no pane to place the terminal beside");
        };
        let (Some((tab_idx, node)), Some(space)) = (
            self.mirror_pane_key(ws_idx, target_pane),
            self.mirror_space_key(ws_idx),
        ) else {
            return encode_error(id, "pane_not_found", "the pane is not in the shared layout");
        };
        let Some(tab) = self.mirror_tab_key(ws_idx, tab_idx) else {
            return encode_error(id, "pane_not_found", "the pane is not in the shared layout");
        };
        let axis = match params.direction {
            Some(SplitDirection::Down) => Axis::Column,
            Some(SplitDirection::Right) | None => Axis::Row,
        };
        // A terminal an earlier herdr of this session left keeps its key for later restarts.
        if let Some(key) = terminal.labels.get("herdr.terminal").filter(|_| {
            terminal.labels.get("herdr.session").map(String::as_str)
                == Some(self.own_session_label().as_str())
        }) {
            self.shared_layout.private.insert(
                address.clone(),
                crate::persist::SharedPaneSnapshot {
                    key: Some(key.clone()),
                    ..Default::default()
                },
            );
        }
        let pane = ops::fresh_id("p");
        let intent = Intent::PlaceTerminal {
            target: node,
            axis,
            pane: pane.clone(),
            container: ops::fresh_id("s"),
            address: address.clone(),
        };
        let outcome = match self.write_shared(vec![intent.clone()]) {
            Ok(written) => match written.dropped.iter().find(|d| d.intent == intent) {
                Some(dropped) => Err(dropped.reason.clone()),
                None => Ok(()),
            },
            Err(err) => Err(err.to_string()),
        };
        if let Err(err) = outcome {
            self.shared_layout.private.remove(&address);
            warn!(address, %err, "cannot place a herdr-core terminal");
            return encode_error(id, "terminal_place_failed", err);
        }
        // Labelled only once the layout names it, so herdr-app never adopts it a second time.
        if let Some(backend) = self.shared_layout.backend.as_mut() {
            backend.label_placement(&address, &space, &tab);
        }
        self.respond_new_pane(id, &pane, params.focus)
    }

    /// Lists the core's terminals now, for a terminal started since the last listing.
    fn relist_core_terminals(&mut self) {
        let Some(backend) = self.shared_layout.backend.as_mut() else {
            return;
        };
        match backend.live_terminal_records() {
            Ok(records) => self.handle_core_terminals_listed(records),
            Err(err) => warn!(%err, "cannot list herdr-core terminals"),
        }
    }

    fn own_session_label(&self) -> String {
        self.placement_facts().2
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::*;
    use crate::shared_layout::write::{
        DocStore, LiveTerminal, SetError, SharedBackend, SharedWrites, TerminalSpec,
    };
    use crate::shared_layout::SharedLayout;

    #[derive(Default)]
    struct Store {
        value: Value,
        version: u64,
        sets: usize,
        labels: Vec<(String, String, String)>,
        records: Vec<Value>,
    }

    #[derive(Clone, Default)]
    struct FakeBackend(Arc<Mutex<Store>>);

    impl DocStore for FakeBackend {
        fn get(&mut self) -> Result<(Value, u64), String> {
            let store = self.0.lock().unwrap();
            Ok((store.value.clone(), store.version))
        }

        fn set(&mut self, value: &Value, version: u64) -> Result<u64, SetError> {
            let mut store = self.0.lock().unwrap();
            if version != store.version {
                return Err(SetError::Conflict);
            }
            store.value = value.clone();
            store.version += 1;
            store.sets += 1;
            Ok(store.version)
        }
    }

    impl SharedBackend for FakeBackend {
        fn run_terminal(&mut self, _spec: &TerminalSpec) -> Result<String, String> {
            Err("not in these tests".into())
        }

        fn kill_terminal(&mut self, address: &str) {
            panic!("placing never kills, yet {address} was killed");
        }

        fn live_terminals(
            &mut self,
        ) -> Result<std::collections::HashMap<String, LiveTerminal>, String> {
            Ok(Default::default())
        }

        fn live_terminal_records(&mut self) -> Result<Vec<Value>, String> {
            Ok(self.0.lock().unwrap().records.clone())
        }

        fn label_placement(&mut self, address: &str, space: &str, tab: &str) {
            self.0
                .lock()
                .unwrap()
                .labels
                .push((address.into(), space.into(), tab.into()));
        }
    }

    fn document() -> Value {
        json!({"spaces": [{"id": "sp1", "name": "one", "folder": "/tmp", "color": "teal",
            "tabs": [{"id": "tb1", "name": "", "root": {"id": "tb1", "type": "row", "children": [
                {"id": "p1", "type": "block", "content": {"terminal": "t1"}, "future": 7}]}}]}],
            "future_top_level": true})
    }

    fn record(address: &str, labels: Value) -> Value {
        json!({"address": address, "state": "live", "pid": 99, "argv": ["/bin/sh"],
               "cwd": "/srv", "labels": labels,
               "foreground": {"pid": 99, "name": "sh", "argv": ["sh"], "cwd": "/srv/x"}})
    }

    fn new_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        )
    }

    fn app_with(document: Value) -> (App, FakeBackend) {
        let mut app = new_app();
        let backend = FakeBackend::default();
        {
            let mut store = backend.0.lock().unwrap();
            store.value = document.clone();
            store.version = 1;
        }
        app.shared_layout = SharedWrites {
            backend: Some(Box::new(backend.clone())),
            ..SharedWrites::default()
        };
        app.apply_shared_layout(SharedLayout::decode(document, 1), false);
        (app, backend)
    }

    fn call(app: &mut App, method: &str, params: Value) -> Value {
        let request =
            serde_json::from_value(json!({"id": "t", "method": method, "params": params})).unwrap();
        serde_json::from_str(&app.handle_api_request(request)).unwrap()
    }

    #[tokio::test]
    async fn a_listed_terminal_is_placed_beside_the_focused_pane_and_leaves_the_list() {
        let (mut app, backend) = app_with(document());
        app.handle_core_terminals_listed(vec![
            record("t1", json!({})),
            record("t5", json!({"role": "agent"})),
            record("t6", json!({"herdr.session": "/someone/else"})),
        ]);
        let listed = call(&mut app, "terminal.unplaced.list", json!({}));
        let terminals = listed["result"]["terminals"].as_array().unwrap().clone();
        assert_eq!(terminals.len(), 1, "{listed}");
        assert_eq!(terminals[0]["address"], "t5");
        assert_eq!(terminals[0]["program"], "sh");
        assert_eq!(terminals[0]["cwd"], "/srv/x");

        let placed = call(
            &mut app,
            "terminal.place",
            json!({"address": "t5", "focus": true}),
        );
        assert!(placed.get("error").is_none(), "{placed}");
        let store = backend.0.lock().unwrap();
        assert_eq!(store.sets, 1);
        let children = store.value["spaces"][0]["tabs"][0]["root"]["children"].clone();
        assert_eq!(children.as_array().unwrap().len(), 2, "{children}");
        assert_eq!(children[1]["content"], json!({"terminal": "t5"}));
        assert_eq!(children[0]["future"], 7, "unknown node keys survive");
        assert_eq!(store.value["future_top_level"], true);
        assert_eq!(store.value["spaces"][0]["color"], "teal");
        assert_eq!(
            crate::shared_layout::validate::validate(&store.value),
            Ok(())
        );
        assert_eq!(store.labels, [("t5".into(), "sp1".into(), "tb1".into())]);
        drop(store);
        let pane_id = placed["result"]["pane"]["pane_id"].as_str().unwrap();
        let ws = app.state.active.unwrap();
        let focused = app.state.workspaces[ws].focused_pane_id().unwrap();
        assert_eq!(app.public_pane_id(ws, focused).as_deref(), Some(pane_id));
        let listed = call(&mut app, "terminal.unplaced.list", json!({}));
        assert_eq!(listed["result"]["terminals"], json!([]));
    }

    #[tokio::test]
    async fn an_address_not_yet_listed_is_looked_up_before_placing() {
        let (mut app, backend) = app_with(document());
        backend.0.lock().unwrap().records = vec![record("t8", json!({}))];
        let placed = call(
            &mut app,
            "terminal.place",
            json!({"address": "t8", "direction": "down"}),
        );
        assert!(placed.get("error").is_none(), "{placed}");
        let store = backend.0.lock().unwrap();
        let wrapper = &store.value["spaces"][0]["tabs"][0]["root"]["children"][0];
        assert_eq!(wrapper["type"], "column", "{}", store.value);
    }

    #[tokio::test]
    async fn placed_unknown_and_foreign_terminals_are_refused_without_writing() {
        let (mut app, backend) = app_with(document());
        backend.0.lock().unwrap().records = vec![
            record("t1", json!({})),
            record("t6", json!({"herdr.session": "/someone/else"})),
        ];
        for address in ["t1", "t6", "t404", "box/t2"] {
            let response = call(&mut app, "terminal.place", json!({"address": address}));
            assert_eq!(
                response["error"]["code"], "terminal_not_found",
                "{address}: {response}"
            );
        }
        assert_eq!(backend.0.lock().unwrap().sets, 0);
    }

    #[tokio::test]
    async fn a_terminal_herdr_app_placed_meanwhile_is_not_placed_twice() {
        let (mut app, backend) = app_with(document());
        app.handle_core_terminals_listed(vec![record("t5", json!({}))]);
        {
            let mut store = backend.0.lock().unwrap();
            store.value["spaces"][0]["tabs"][0]["root"]["children"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id": "p9", "type": "block", "content": {"terminal": "t5"}}));
            store.version += 1;
        }
        let response = call(&mut app, "terminal.place", json!({"address": "t5"}));
        assert_eq!(
            response["error"]["code"], "terminal_place_failed",
            "{response}"
        );
        let store = backend.0.lock().unwrap();
        assert_eq!(store.sets, 0);
        assert!(store.labels.is_empty());
    }

    #[tokio::test]
    async fn with_sharing_off_the_list_is_empty_and_placing_is_refused() {
        let mut app = new_app();
        app.handle_core_terminals_listed(vec![record("t5", json!({}))]);
        let listed = call(&mut app, "terminal.unplaced.list", json!({}));
        assert_eq!(listed["result"]["terminals"], json!([]));
        let response = call(&mut app, "terminal.place", json!({"address": "t5"}));
        assert_eq!(response["error"]["code"], "layout_not_shared");
    }
}
