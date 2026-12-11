//! The write loop: read with version, apply intents to the fresh value, validate, write with
//! that version, and on a conflict start again from a fresh read.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

use super::ops::{Intent, OpError};
use super::validate::validate;

pub(crate) const MAX_ATTEMPTS: usize = 5;

#[derive(Debug)]
pub(crate) enum SetError {
    /// Another writer changed the document since it was read.
    Conflict,
    Failed(String),
}

/// Where the document lives: the local core, or a fake in tests.
pub(crate) trait DocStore {
    fn get(&mut self) -> Result<(Value, u64), String>;
    fn set(&mut self, value: &Value, version: u64) -> Result<u64, SetError>;
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Dropped {
    pub intent: Intent,
    pub reason: String,
}

/// The document after a write, or as read when nothing was left to write.
#[derive(Debug)]
pub(crate) struct Written {
    pub value: Value,
    pub version: u64,
    pub wrote: bool,
    /// Intents whose target was gone or could not take the change.
    pub dropped: Vec<Dropped>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteError {
    /// The stored document is not safe to edit.
    ReadOnly(String),
    /// The edited document would not decode in herdr-app.
    Invalid(String),
    /// Every attempt lost to another writer.
    Conflicts,
    Failed(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::ReadOnly(reason) => write!(f, "herdr-app's layout is read-only: {reason}"),
            WriteError::Invalid(reason) => {
                write!(f, "the change would break herdr-app's layout: {reason}")
            }
            WriteError::Conflicts => write!(
                f,
                "herdr-app's layout kept changing; gave up after {MAX_ATTEMPTS} attempts"
            ),
            WriteError::Failed(reason) => write!(f, "cannot write herdr-app's layout: {reason}"),
        }
    }
}

/// A short random pause before attempt `attempt` (1-based retries), growing with each one.
pub(crate) fn jitter(attempt: usize) -> Duration {
    let random = super::ops::fresh_id("")
        .get(..4)
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .unwrap_or(0);
    let base = 10 * attempt as u64;
    Duration::from_millis(base + random % (base + 1))
}

pub(crate) fn write<S: DocStore + ?Sized>(
    store: &mut S,
    intents: &[Intent],
    pause: &mut dyn FnMut(Duration),
) -> Result<Written, WriteError> {
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            pause(jitter(attempt));
        }
        let (current, version) = store.get().map_err(WriteError::Failed)?;
        validate(&current).map_err(WriteError::ReadOnly)?;
        let mut next = current.clone();
        let mut dropped = Vec::new();
        for intent in intents {
            let mut trial = next.clone();
            match intent.apply(&mut trial) {
                Ok(()) => next = trial,
                Err(OpError::Gone(reason) | OpError::Refused(reason)) => dropped.push(Dropped {
                    intent: intent.clone(),
                    reason,
                }),
            }
        }
        if next == current {
            return Ok(Written {
                value: current,
                version,
                wrote: false,
                dropped,
            });
        }
        validate(&next).map_err(WriteError::Invalid)?;
        match store.set(&next, version) {
            Ok(version) => {
                return Ok(Written {
                    value: next,
                    version,
                    wrote: true,
                    dropped,
                })
            }
            Err(SetError::Conflict) => continue,
            Err(SetError::Failed(reason)) => return Err(WriteError::Failed(reason)),
        }
    }
    Err(WriteError::Conflicts)
}

/// The local core's `herdr-app` document.
#[cfg(unix)]
pub(crate) struct CoreDocStore;

#[cfg(unix)]
impl DocStore for CoreDocStore {
    fn get(&mut self) -> Result<(Value, u64), String> {
        crate::core_backend::doc_get(super::DOC_NAME).map_err(|err| err.to_string())
    }

    fn set(&mut self, value: &Value, version: u64) -> Result<u64, SetError> {
        crate::core_backend::doc_set(super::DOC_NAME, value, version).map_err(|err| {
            if crate::core_client::error_kind(&err) == Some("conflict") {
                SetError::Conflict
            } else {
                SetError::Failed(err.to_string())
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    pub(crate) type ForeignWrite = Box<dyn FnMut(&mut Value) + Send>;

    /// An in-memory document store; `conflicts` makes that many writes fail as if another
    /// writer got there first, after running `foreign` on the stored value.
    #[derive(Default)]
    pub(crate) struct FakeStore {
        pub value: Value,
        pub version: u64,
        pub conflicts: usize,
        pub foreign: Option<ForeignWrite>,
        pub sets: usize,
        pub gets: usize,
    }

    impl FakeStore {
        pub(crate) fn new(value: Value) -> Self {
            Self {
                value,
                version: 1,
                ..Self::default()
            }
        }
    }

    impl DocStore for FakeStore {
        fn get(&mut self) -> Result<(Value, u64), String> {
            self.gets += 1;
            Ok((self.value.clone(), self.version))
        }

        fn set(&mut self, value: &Value, version: u64) -> Result<u64, SetError> {
            self.sets += 1;
            if self.conflicts > 0 {
                self.conflicts -= 1;
                if let Some(foreign) = self.foreign.as_mut() {
                    foreign(&mut self.value);
                }
                self.version += 1;
            }
            if version != self.version {
                return Err(SetError::Conflict);
            }
            self.value = value.clone();
            self.version += 1;
            Ok(self.version)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeStore;
    use super::*;
    use serde_json::json;

    fn doc() -> Value {
        json!({"spaces": [{"id": "s", "name": "", "folder": "", "tabs": [{"id": "t", "name": "",
            "root": {"id": "t", "type": "row", "children": [
                {"id": "a", "type": "block", "content": {"terminal": "t1"}},
                {"id": "b", "type": "block", "content": {"terminal": "t2"}}]}}]}]})
    }

    fn rename(pane: &str, title: &str) -> Intent {
        Intent::RenamePane {
            pane: pane.into(),
            title: title.into(),
        }
    }

    fn no_pause() -> impl FnMut(Duration) {
        |_| {}
    }

    #[test]
    fn a_conflict_then_success_rebases_on_the_foreign_edit() {
        let mut store = FakeStore::new(doc());
        store.conflicts = 1;
        store.foreign = Some(Box::new(|value: &mut Value| {
            value["spaces"][0]["name"] = json!("theirs");
        }));
        let mut pauses = Vec::new();
        let written = write(&mut store, &[rename("a", "mine")], &mut |pause| {
            pauses.push(pause)
        })
        .unwrap();
        assert!(written.wrote);
        assert_eq!(store.sets, 2);
        assert_eq!(pauses.len(), 1);
        assert!(pauses[0] >= Duration::from_millis(10));
        assert_eq!(
            store.value["spaces"][0]["name"], "theirs",
            "the foreign edit survives"
        );
        assert_eq!(
            store.value["spaces"][0]["tabs"][0]["root"]["children"][0]["title"],
            "mine"
        );
        assert_eq!(written.version, store.version);
        assert_eq!(written.value, store.value);
    }

    #[test]
    fn an_intent_whose_target_is_gone_is_dropped_and_the_rest_written() {
        let mut store = FakeStore::new(doc());
        store.conflicts = 1;
        store.foreign = Some(Box::new(|value: &mut Value| {
            let children = value["spaces"][0]["tabs"][0]["root"]["children"]
                .as_array_mut()
                .unwrap();
            children.remove(1);
        }));
        let written = write(
            &mut store,
            &[rename("a", "kept"), rename("b", "lost")],
            &mut no_pause(),
        )
        .unwrap();
        assert!(written.wrote);
        assert_eq!(written.dropped.len(), 1);
        assert_eq!(written.dropped[0].intent, rename("b", "lost"));
        let children = store.value["spaces"][0]["tabs"][0]["root"]["children"].clone();
        assert_eq!(children.as_array().unwrap().len(), 1);
        assert_eq!(children[0]["title"], "kept");
    }

    #[test]
    fn nothing_left_to_write_reads_only() {
        let mut store = FakeStore::new(doc());
        let written = write(&mut store, &[rename("gone", "x")], &mut no_pause()).unwrap();
        assert!(!written.wrote);
        assert_eq!(written.dropped.len(), 1);
        assert_eq!(store.sets, 0);
        assert_eq!(store.version, 1);
    }

    #[test]
    fn five_conflicts_give_up_without_writing() {
        let mut store = FakeStore::new(doc());
        store.conflicts = MAX_ATTEMPTS;
        let mut pauses = 0;
        let result = write(&mut store, &[rename("a", "x")], &mut |_| pauses += 1);
        assert_eq!(result.unwrap_err(), WriteError::Conflicts);
        assert_eq!(store.sets, MAX_ATTEMPTS);
        assert_eq!(pauses, MAX_ATTEMPTS - 1);
        assert_eq!(
            store.value,
            doc(),
            "no attempt landed: only the fake's foreign bumps changed the version"
        );
    }

    #[test]
    fn a_document_with_an_unknown_node_type_is_read_only_and_never_written() {
        let mut value = doc();
        value["spaces"][0]["tabs"][0]["root"]["children"][1]["type"] = json!("sidebar");
        let mut store = FakeStore::new(value.clone());
        let result = write(&mut store, &[rename("a", "x")], &mut no_pause());
        assert!(matches!(result, Err(WriteError::ReadOnly(_))), "{result:?}");
        assert_eq!(store.sets, 0);
        assert_eq!(store.value, value);
        assert_eq!(store.version, 1);
    }

    #[test]
    fn a_result_herdr_app_would_reject_is_never_written() {
        let mut store = FakeStore::new(doc());
        let clash = Intent::SplitPane {
            target: "a".into(),
            axis: super::super::ops::Axis::Column,
            pane: "b".into(),
            container: "c".into(),
            address: "t3".into(),
            ratio: None,
        };
        let result = write(&mut store, &[clash], &mut no_pause());
        assert!(matches!(result, Err(WriteError::Invalid(_))), "{result:?}");
        assert_eq!(store.sets, 0);
    }

    #[test]
    fn jitter_grows_and_stays_bounded() {
        for attempt in 1..MAX_ATTEMPTS {
            let pause = jitter(attempt);
            let base = Duration::from_millis(10 * attempt as u64);
            assert!(pause >= base && pause <= base * 2, "{attempt}: {pause:?}");
        }
    }
}

/// What starting a shared pane's terminal needs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TerminalSpec {
    pub cwd: std::path::PathBuf,
    pub env: Vec<(String, String)>,
    pub rows: u16,
    pub cols: u16,
    pub space: String,
    pub tab: String,
    pub default_shell: String,
    pub shell_mode: crate::config::ShellModeConfig,
    /// The public workspace, tab and pane ids the pane will have.
    pub identity: PaneIdentity,
    /// The terminal's `herdr.terminal` label.
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneIdentity {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
}

/// The document plus the terminals a shared pane runs in.
pub(crate) trait SharedBackend: DocStore + Send {
    fn run_terminal(&mut self, spec: &TerminalSpec) -> Result<String, String>;
    /// Ends and removes a terminal, whoever started it.
    fn kill_terminal(&mut self, address: &str);
    /// This session's live terminals by `herdr.terminal` key, for panes saved with a key.
    fn live_terminals(&mut self) -> Result<HashMap<String, LiveTerminal>, String> {
        Ok(HashMap::new())
    }
    /// Labels a terminal kept from a saved pane for the space and tab it now sits in.
    fn place_terminal(&mut self, _address: &str, _key: &str, _space: &str, _tab: &str) {}
    /// Addresses of every terminal that has not finished, whoever started it.
    fn live_addresses(&mut self) -> Result<std::collections::HashSet<String>, String> {
        Err("listing terminals is not supported here".into())
    }
    /// The core's live terminals as it lists them, for placing one not yet seen.
    fn live_terminal_records(&mut self) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
    /// Labels a placed terminal with herdr-app's space and tab, as herdr-app's adoption does.
    fn label_placement(&mut self, _address: &str, _space: &str, _tab: &str) {}
}

/// A running terminal a saved pane can take back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveTerminal {
    pub address: String,
    pub pid: Option<u32>,
}

/// A drag's new ratios, written once the drag has settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingResize {
    pub workspace_id: String,
    pub tab: usize,
    pub due: std::time::Instant,
}

/// The app's side of the write path.
#[derive(Default)]
pub(crate) struct SharedWrites {
    /// None: the mirror only reads, as when sharing is off.
    pub backend: Option<Box<dyn SharedBackend>>,
    /// The document version the model shows.
    pub applied_version: Option<u64>,
    pub applied: Option<Value>,
    /// Why the stored document must not be edited, if it must not.
    pub read_only: Option<String>,
    pub pending_resize: Option<PendingResize>,
    /// Identities promised to nodes the next write adds.
    pub reserved: super::Reservations,
    /// Live terminals no block of the document shows.
    pub unplaced: super::unplaced::UnplacedSet,
    /// Saved workspaces left out of the document until `herdr layout import`.
    pub pending_import: Vec<crate::persist::WorkspaceSnapshot>,
    /// Saved workspaces whose fate waits for the first document read, which failed at start.
    pub startup_saved: Option<Vec<crate::persist::WorkspaceSnapshot>>,
    /// Private pane data waiting for its pane to be attached, by terminal address.
    pub private: HashMap<String, crate::persist::SharedPaneSnapshot>,
    /// The saved view (active space, tabs, focus, zoom) to apply once after start.
    pub view: Option<crate::persist::SharedLayoutSnapshot>,
    /// Workspaces whose creation events the caller emits itself.
    pub announced_by_caller: std::collections::HashSet<String>,
    /// The layout recorded when a stop ended every pane, until a start brings it back.
    pub stopped: Option<crate::persist::StoppedSharedLayout>,
    /// This start brought the stopped layout back; saved at once.
    pub revived: bool,
    /// Why this start could not bring the stopped layout back, shown once it has applied.
    pub revive_failure: Option<String>,
}

#[cfg(unix)]
pub(crate) struct CoreBackend;

#[cfg(unix)]
impl DocStore for CoreBackend {
    fn get(&mut self) -> Result<(Value, u64), String> {
        let read = CoreDocStore.get();
        // Lets integration tests write as another client between this read and the write.
        #[cfg(debug_assertions)]
        if let Some(pause) = std::env::var("HERDR_TEST_LAYOUT_WRITE_PAUSE_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
        {
            std::thread::sleep(Duration::from_millis(pause));
        }
        read
    }

    fn set(&mut self, value: &Value, version: u64) -> Result<u64, SetError> {
        CoreDocStore.set(value, version)
    }
}

#[cfg(unix)]
impl SharedBackend for CoreBackend {
    fn run_terminal(&mut self, spec: &TerminalSpec) -> Result<String, String> {
        let launch_env = crate::pane::PaneLaunchEnv::from_extra(spec.env.clone()).with_identity(
            spec.identity.workspace_id.clone(),
            spec.identity.tab_id.clone(),
            spec.identity.pane_id.clone(),
        );
        let request = crate::pane::shell_run_request(
            &spec.cwd,
            crate::pane::PaneShellConfig::new(&spec.default_shell, spec.shell_mode),
            &launch_env,
        )
        .map_err(|err| err.to_string())?;
        crate::core_backend::run_shared_terminal(
            request,
            spec.rows,
            spec.cols,
            crate::core_backend::SharedPlacement {
                space: &spec.space,
                tab: &spec.tab,
                key: &spec.key,
            },
        )
        .map_err(|err| err.to_string())
    }

    fn kill_terminal(&mut self, address: &str) {
        if let Err(err) = crate::core_backend::kill_terminal(address) {
            tracing::warn!(address, %err, "cannot end a shared herdr-core terminal");
        }
    }

    fn live_terminals(&mut self) -> Result<HashMap<String, LiveTerminal>, String> {
        let terminals = crate::core_backend::session_terminals().map_err(|err| err.to_string())?;
        Ok(terminals
            .into_iter()
            .filter(|terminal| terminal.live && !terminal.key.is_empty())
            .map(|terminal| {
                (
                    terminal.key,
                    LiveTerminal {
                        address: terminal.address,
                        pid: terminal.pid,
                    },
                )
            })
            .collect())
    }

    fn live_addresses(&mut self) -> Result<std::collections::HashSet<String>, String> {
        crate::core_backend::live_addresses().map_err(|err| err.to_string())
    }

    fn place_terminal(&mut self, address: &str, key: &str, space: &str, tab: &str) {
        let placement = crate::core_backend::SharedPlacement { space, tab, key };
        if let Err(err) = crate::core_backend::label_shared_terminal(address, key, placement) {
            tracing::warn!(address, %err, "cannot label a kept herdr-core terminal");
        }
    }

    fn live_terminal_records(&mut self) -> Result<Vec<Value>, String> {
        crate::core_backend::list_live_terminals().map_err(|err| err.to_string())
    }

    fn label_placement(&mut self, address: &str, space: &str, tab: &str) {
        if let Err(err) = crate::core_backend::label_placement(address, space, tab) {
            tracing::warn!(address, %err, "cannot label a placed herdr-core terminal");
        }
    }
}
