//! Keeps the saved machine catalog in step with herdr-core's machine list, so a machine added or
//! removed in another core client (herdr-app, `hc`) reaches open TUI clients, which reload the
//! catalog file every second.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tracing::{debug, info, warn};

use crate::client::endpoint::{CoreAddRequest, EndpointCatalog, ProfileId, SshMetadataCache};
use crate::core_machines::CoreMachine;

/// herdr-app polls `machine.list` this often, and core has no machine event to wait on. One local
/// call per interval per server, independent of panes and clients.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// `0` turns the sync off (test suites whose servers must not add catalog machines to a core).
pub(crate) const SYNC_ENV_VAR: &str = "HERDR_MACHINE_SYNC";

/// The core calls a sync needs.
pub(crate) trait MachineCore {
    fn core_id(&self) -> io::Result<String>;
    fn list(&self) -> io::Result<Vec<CoreMachine>>;
    fn add(&self, request: &CoreAddRequest) -> Result<CoreMachine, String>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    Unchanged,
    Written,
    /// The catalog links to another core (another herdr session's), so it is left alone.
    OtherCore(String),
}

/// Starts the poll when this server's panes run on core.
pub(crate) fn start() {
    if !crate::core_backend::enabled() || std::env::var(SYNC_ENV_VAR).as_deref() == Ok("0") {
        return;
    }
    let spawned = crate::thread_spawn::spawn_named("herdr-machine-sync", || {
        let path = crate::client::endpoint::catalog_path();
        let mut last_error = None;
        let mut reported_other = false;
        loop {
            match sync_once(&ServerCore, &path) {
                Ok(SyncOutcome::Written) => {
                    last_error = None;
                    debug!("saved machines updated from herdr-core");
                }
                Ok(SyncOutcome::Unchanged) => last_error = None,
                Ok(SyncOutcome::OtherCore(other)) => {
                    if !reported_other {
                        info!(
                            core = other,
                            "saved machines belong to another herdr-core; not syncing them"
                        );
                        reported_other = true;
                    }
                }
                Err(error) => {
                    if last_error.as_ref() != Some(&error) {
                        warn!(%error, "cannot sync saved machines with herdr-core");
                        last_error = Some(error);
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    });
    if let Err(error) = spawned {
        warn!(%error, "cannot start the saved machine sync");
    }
}

/// One round: link unlinked profiles (adding them to core when missing), then follow core's list.
pub(crate) fn sync_once(core: &impl MachineCore, path: &Path) -> Result<SyncOutcome, String> {
    let core_id = core.core_id().map_err(|error| error.to_string())?;
    let mut machines = core.list().map_err(|error| error.to_string())?;
    let catalog = EndpointCatalog::load_from_path(path)?;
    if let Some(other) = catalog.core_id.as_ref().filter(|other| **other != core_id) {
        return Ok(SyncOutcome::OtherCore(other.clone()));
    }

    // Adding reaches the machine over ssh and can take seconds: do it on a copy, then reapply to
    // a fresh read so concurrent `herdr machine` edits are kept.
    let mut failures = HashMap::<ProfileId, String>::new();
    let added = catalog.clone().link_to_core(&machines, |request| {
        let result = core.add(request);
        if let Err(error) = &result {
            failures.insert(request.profile.clone(), error.clone());
        }
        Some(result)
    });
    let catalog = if added.is_empty() && failures.is_empty() {
        catalog
    } else {
        let fresh = EndpointCatalog::load_from_path(path)?;
        if let Some(other) = fresh.core_id.as_ref().filter(|other| **other != core_id) {
            return Ok(SyncOutcome::OtherCore(other.clone()));
        }
        fresh
    };
    for machine in added {
        if !machines.iter().any(|listed| listed.id == machine.id) {
            machines.push(machine);
        }
    }

    let mut next = catalog.clone();
    next.link_to_core(&machines, |request| {
        failures.get(&request.profile).cloned().map(Err)
    });
    let removed = next.apply_core_list(&machines);
    if next.ssh.is_empty()
        && catalog.ssh.is_empty()
        && next.core_only.is_empty()
        && catalog.core_only.is_empty()
    {
        return Ok(SyncOutcome::Unchanged);
    }
    next.core_id = Some(core_id);
    if next == catalog {
        return Ok(SyncOutcome::Unchanged);
    }
    next.store_to_path(path)?;
    for profile in removed {
        if let Ok(cache) =
            SshMetadataCache::new(profile.id.as_str(), &profile.target, &profile.session)
        {
            cache.invalidate();
        }
    }
    Ok(SyncOutcome::Written)
}

struct ServerCore;

impl MachineCore for ServerCore {
    fn core_id(&self) -> io::Result<String> {
        let status = crate::core_backend::call("server.status", json!({}))?;
        status
            .pointer("/core/id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("herdr-core server.status returned no core id"))
    }

    fn list(&self) -> io::Result<Vec<CoreMachine>> {
        let reply = crate::core_backend::call("machine.list", json!({}))?;
        crate::core_machines::parse_machine_list(&reply).map_err(io::Error::other)
    }

    fn add(&self, request: &CoreAddRequest) -> Result<CoreMachine, String> {
        add_to_core(request, |params| {
            crate::core_backend::call("machine.add", params)
        })
    }
}

/// `machine.add` for a migrated profile. An explicit name core refuses (taken, invalid) is
/// dropped so core picks one from the target, numbering collisions.
pub(crate) fn add_to_core(
    request: &CoreAddRequest,
    call: impl Fn(serde_json::Value) -> io::Result<serde_json::Value>,
) -> Result<CoreMachine, String> {
    let params = |name: Option<&str>| {
        let mut params = json!({"target": request.target});
        if let Some(name) = name {
            params["name"] = json!(name);
        }
        if let Some(session) = &request.session {
            params["session"] = json!(session);
        }
        params
    };
    let reply = match call(params(request.name.as_deref())) {
        Err(error)
            if request.name.is_some()
                && matches!(
                    crate::core_client::error_kind(&error),
                    Some("name_taken" | "invalid_params")
                ) =>
        {
            call(params(None))
        }
        other => other,
    }
    .map_err(|error| error.to_string())?;
    serde_json::from_value(reply)
        .map_err(|error| format!("herdr-core machine.add reply is not understood: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::endpoint::CoreOnlyReach;
    use std::cell::RefCell;

    struct FakeCore {
        id: String,
        machines: RefCell<Vec<CoreMachine>>,
        refuse_add: bool,
    }

    impl FakeCore {
        fn new(machines: Vec<CoreMachine>) -> Self {
            Self {
                id: "local-core".into(),
                machines: RefCell::new(machines),
                refuse_add: false,
            }
        }
    }

    impl MachineCore for FakeCore {
        fn core_id(&self) -> io::Result<String> {
            Ok(self.id.clone())
        }

        fn list(&self) -> io::Result<Vec<CoreMachine>> {
            Ok(self.machines.borrow().clone())
        }

        fn add(&self, request: &CoreAddRequest) -> Result<CoreMachine, String> {
            if self.refuse_add {
                return Err("cannot reach box: herdr-core is not installed here".into());
            }
            let mut added = machine(
                &format!("added-{}", self.machines.borrow().len()),
                request.name.as_deref().unwrap_or("added"),
                &request.target,
            );
            added.session = request.session.clone();
            self.machines.borrow_mut().push(added.clone());
            Ok(added)
        }
    }

    fn machine(id: &str, name: &str, target: &str) -> CoreMachine {
        CoreMachine {
            id: id.into(),
            name: name.into(),
            target: target.into(),
            via: false,
            temporary: false,
            session: None,
            network: false,
            state: Some("connected".into()),
            why: None,
            version: Some("0.1.23".into()),
        }
    }

    fn catalog_file(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("herdr-machine-sync-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("endpoints.json")
    }

    #[test]
    fn a_machine_added_in_core_arrives_not_set_up_and_leaves_when_removed() {
        let path = catalog_file("add-remove");
        let core = FakeCore::new(vec![machine("m1", "box", "can@box")]);

        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        let catalog = EndpointCatalog::load_from_path(&path).unwrap();
        assert_eq!(catalog.core_id.as_deref(), Some("local-core"));
        let profile = &catalog.ssh[0];
        assert_eq!(
            (profile.label.as_str(), profile.target.as_str()),
            ("box", "can@box")
        );
        assert!(profile.needs_setup && !profile.enabled);
        assert_eq!(profile.core_state.as_deref(), Some("connected"));
        let id = profile.id.clone();

        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Unchanged);
        core.machines.borrow_mut()[0].name = "renamed".into();
        core.machines.borrow_mut()[0].state = Some("needs_login".into());
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        let catalog = EndpointCatalog::load_from_path(&path).unwrap();
        assert_eq!(catalog.ssh[0].id, id, "the profile id survives a rename");
        assert_eq!(catalog.ssh[0].label, "renamed");
        assert_eq!(catalog.ssh[0].core_state.as_deref(), Some("needs_login"));

        core.machines.borrow_mut().clear();
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        assert!(EndpointCatalog::load_from_path(&path)
            .unwrap()
            .ssh
            .is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn machines_the_bridge_cannot_reach_are_listed_core_only_and_hidden_ones_left_out() {
        let path = catalog_file("core-only");
        let mut via = machine("m1", "wsl", "wsl.exe -d Ubuntu -e sh -c");
        via.via = true;
        let mut network = machine("m2", "phone", "phone");
        network.network = true;
        let mut sandbox = machine("m3", "sandbox", "sandbox");
        sandbox.temporary = true;
        let core = FakeCore::new(vec![via.clone(), network, sandbox]);
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        let catalog = EndpointCatalog::load_from_path(&path).unwrap();
        assert!(catalog.ssh.is_empty(), "no SSH profile for them");
        let listed = catalog
            .core_only
            .iter()
            .map(|machine| (machine.name.as_str(), machine.reach))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("wsl", CoreOnlyReach::Via),
                ("phone", CoreOnlyReach::Network)
            ],
            "listed, hidden sandbox left out"
        );
        let wsl_id = catalog.core_only[0].id.clone();
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Unchanged);

        *core.machines.borrow_mut() = vec![via];
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        let catalog = EndpointCatalog::load_from_path(&path).unwrap();
        assert_eq!(catalog.core_only.len(), 1);
        assert_eq!(catalog.core_only[0].id, wsl_id, "a row keeps its id");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_version_1_catalog_migrates_on_the_first_round() {
        let path = catalog_file("migrate");
        std::fs::write(
            &path,
            r#"{"version": 1, "ssh": [
              {"id": "0123456789abcdef0123456789abcdef", "label": "Box", "target": "can@box", "session": "default", "enabled": true},
              {"id": "fedcba9876543210fedcba9876543210", "label": "Build", "target": "build", "session": "agents", "enabled": false}
            ]}"#,
        )
        .unwrap();
        let core = FakeCore::new(vec![machine("m1", "box", "can@box")]);
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        let catalog = EndpointCatalog::load_from_path(&path).unwrap();
        assert_eq!(catalog.ssh.len(), 2, "{catalog:?}");
        assert_eq!(catalog.ssh[0].core.as_ref().unwrap().id, "m1");
        assert!(catalog.ssh[0].enabled && !catalog.ssh[0].needs_setup);
        let build = &catalog.ssh[1];
        assert_eq!(build.id.as_str(), "fedcba9876543210fedcba9876543210");
        assert_eq!(build.core.as_ref().unwrap().name, "build");
        assert!(!build.enabled, "migration keeps enabled as it was");
        assert_eq!(core.machines.borrow().len(), 2);
        assert!(crate::client::endpoint::legacy_backup_path(&path).exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_catalog_linked_to_another_core_is_left_alone() {
        let path = catalog_file("other-core");
        std::fs::write(
            &path,
            r#"{"version": 2, "core_id": "someone-else", "ssh": []}"#,
        )
        .unwrap();
        let core = FakeCore::new(vec![machine("m1", "box", "can@box")]);
        assert_eq!(
            sync_once(&core, &path).unwrap(),
            SyncOutcome::OtherCore("someone-else".into())
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_failed_add_is_recorded_once_and_not_retried() {
        let path = catalog_file("add-fails");
        std::fs::write(
            &path,
            r#"{"version": 1, "ssh": [
              {"id": "0123456789abcdef0123456789abcdef", "label": "Box", "target": "can@box", "session": "default", "enabled": true}
            ]}"#,
        )
        .unwrap();
        let mut core = FakeCore::new(Vec::new());
        core.refuse_add = true;
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Written);
        let catalog = EndpointCatalog::load_from_path(&path).unwrap();
        assert!(catalog.ssh[0].core.is_none());
        assert!(catalog.ssh[0]
            .core_unlinked
            .as_deref()
            .unwrap()
            .contains("not installed"));
        assert!(catalog.ssh[0].enabled, "the bridge keeps working unlinked");
        assert_eq!(sync_once(&core, &path).unwrap(), SyncOutcome::Unchanged);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_refused_name_is_retried_without_one() {
        let calls = RefCell::new(Vec::new());
        let request = CoreAddRequest {
            profile: ProfileId::generate(),
            target: "can@box".into(),
            name: Some("box".into()),
            session: Some("agents".into()),
        };
        let added = add_to_core(&request, |params| {
            calls.borrow_mut().push(params.clone());
            if params.get("name").is_some() {
                return Err(io::Error::other(crate::core_client::CoreError {
                    code: -32000,
                    message: "name taken".into(),
                    kind: Some("name_taken".into()),
                    hint: None,
                }));
            }
            Ok(json!({"id": "m9", "name": "box-2", "target": "can@box", "session": "agents"}))
        })
        .unwrap();
        assert_eq!(added.name, "box-2");
        assert_eq!(calls.borrow().len(), 2);
        assert_eq!(calls.borrow()[1]["session"], "agents");
    }
}
