use std::collections::HashSet;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::ProfileId;
use crate::core_machines::CoreMachine;

const CATALOG_VERSION: u32 = 2;
/// Version 1 files load and are rewritten as version 2, with the original kept beside them.
const LEGACY_CATALOG_VERSION: u32 = 1;
const SELECTION_VERSION: u32 = 1;
const MAX_CATALOG_BYTES: u64 = 64 * 1024;
const MAX_PROFILES: usize = 64;
pub(crate) const MAX_LABEL_BYTES: usize = 128;
const MAX_TARGET_BYTES: usize = 1024;
const MAX_CORE_TEXT_BYTES: usize = 1024;
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(1);

/// The herdr-core machine a profile stands for, on the core named by the catalog's `core_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CoreMachineLink {
    pub(crate) id: String,
    pub(crate) name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedSshEndpoint {
    pub(crate) id: ProfileId,
    /// For a linked profile, a cache of the core machine's name.
    pub(crate) label: String,
    pub(crate) target: String,
    pub(crate) session: String,
    pub(crate) enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core: Option<CoreMachineLink>,
    /// Why linking to a core machine failed; such a profile is not retried automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core_unlinked: Option<String>,
    /// herdr has not prepared this machine yet; it stays disabled until it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) needs_setup: bool,
    /// Why herdr's preparation of the machine last failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) setup_error: Option<String>,
    /// Core's line state as the local server last saw it (`connected`, `needs_login`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core_why: Option<String>,
}

impl SavedSshEndpoint {
    pub(crate) fn new(
        label: impl Into<String>,
        target: impl Into<String>,
        session: impl Into<String>,
    ) -> Result<Self, String> {
        let profile = Self {
            id: ProfileId::generate(),
            label: label.into(),
            target: target.into(),
            session: session.into(),
            enabled: true,
            core: None,
            core_unlinked: None,
            needs_setup: false,
            setup_error: None,
            core_state: None,
            core_why: None,
        };
        profile.validate()?;
        Ok(profile)
    }

    /// A profile for a core machine herdr has not prepared: disabled until set up.
    fn from_core(machine: &CoreMachine) -> Result<Self, String> {
        let mut profile = Self::new(&machine.name, &machine.target, machine.herdr_session())?;
        profile.enabled = false;
        profile.needs_setup = true;
        profile.link(machine);
        profile.validate()?;
        Ok(profile)
    }

    fn link(&mut self, machine: &CoreMachine) {
        self.core = Some(CoreMachineLink {
            id: machine.id.clone(),
            name: machine.name.clone(),
        });
        self.core_unlinked = None;
        self.observe(machine);
    }

    /// Takes core's name, target, session and line state; keeps what does not validate.
    fn observe(&mut self, machine: &CoreMachine) {
        let mut next = self.clone();
        if let Some(link) = next.core.as_mut() {
            link.name = machine.name.clone();
        }
        next.label = machine.name.clone();
        next.target = machine.target.clone();
        next.session = machine.herdr_session().to_owned();
        if next.validate().is_err() {
            next = self.clone();
        }
        if let Some(state) = &machine.state {
            next.core_state = Some(bounded_text(state));
            next.core_why = machine.why.as_deref().map(bounded_text);
        }
        *self = next;
    }

    pub(crate) fn core_machine_state(&self) -> Option<crate::core_machines::CoreMachineState> {
        self.core_state
            .as_deref()
            .map(crate::core_machines::CoreMachineState::parse)
    }

    fn validate(&self) -> Result<(), String> {
        ProfileId::parse(self.id.to_string())?;
        let label = self.label.trim();
        if label.is_empty() {
            return Err("SSH endpoint label cannot be empty".into());
        }
        if label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control) {
            return Err(format!(
                "SSH endpoint label must be at most {MAX_LABEL_BYTES} bytes and contain no control characters"
            ));
        }
        if self.target.len() > MAX_TARGET_BYTES || self.target.chars().any(char::is_control) {
            return Err(format!(
                "SSH target must be at most {MAX_TARGET_BYTES} bytes and contain no control characters"
            ));
        }
        crate::remote::validate_remote_target(&self.target).map(|_| ())?;
        let authority = self.target.strip_prefix("ssh://").unwrap_or(&self.target);
        if authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| userinfo.contains(':'))
        {
            return Err("SSH target must not contain a password".into());
        }
        crate::session::validate_name(&self.session)?;
        if let Some(link) = &self.core {
            for value in [&link.id, &link.name] {
                if value.is_empty()
                    || value.len() > MAX_LABEL_BYTES
                    || value.chars().any(char::is_control)
                {
                    return Err("core machine link must be a short single-line id and name".into());
                }
            }
        }
        for value in [
            &self.core_unlinked,
            &self.setup_error,
            &self.core_state,
            &self.core_why,
        ]
        .into_iter()
        .flatten()
        {
            if value.len() > MAX_CORE_TEXT_BYTES {
                return Err(format!(
                    "machine status text must be at most {MAX_CORE_TEXT_BYTES} bytes"
                ));
            }
        }
        if self.needs_setup && self.enabled {
            return Err("a machine herdr has not set up cannot be enabled".into());
        }
        Ok(())
    }
}

/// Status text from core or ssh, kept to one bounded line.
pub(crate) fn bounded_text(text: &str) -> String {
    let mut line = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    if line.len() > MAX_CORE_TEXT_BYTES {
        let mut end = MAX_CORE_TEXT_BYTES;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
    }
    line
}

/// How herdr-core reaches a machine that herdr's SSH bridge cannot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CoreOnlyReach {
    /// Through a `--via` command.
    Via,
    /// As a member of the herdr-core network.
    Network,
}

impl CoreOnlyReach {
    /// The short reason a machine row gives for not attaching.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Via => {
                "herdr-core reaches it through a --via command, which herdr's SSH bridge cannot use"
            }
            Self::Network => {
                "it is a herdr-core network device, which herdr's SSH bridge cannot reach"
            }
        }
    }
}

/// A core machine listed for the sidebar but not attachable: no saved SSH profile stands for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CoreOnlyMachine {
    /// Kept while core keeps the machine, so the sidebar row keeps its identity.
    pub(crate) id: ProfileId,
    pub(crate) core_id: String,
    pub(crate) name: String,
    pub(crate) reach: CoreOnlyReach,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core_why: Option<String>,
}

impl CoreOnlyMachine {
    fn of(machine: &CoreMachine, id: ProfileId) -> Option<Self> {
        let reach = if machine.via {
            CoreOnlyReach::Via
        } else if machine.network {
            CoreOnlyReach::Network
        } else {
            return None;
        };
        let short = |value: &str| {
            !value.is_empty()
                && value.len() <= MAX_LABEL_BYTES
                && !value.chars().any(char::is_control)
        };
        (short(&machine.id) && short(&machine.name)).then(|| Self {
            id,
            core_id: machine.id.clone(),
            name: machine.name.clone(),
            reach,
            core_state: machine.state.as_deref().map(bounded_text),
            core_why: machine.why.as_deref().map(bounded_text),
        })
    }

    pub(crate) fn core_machine_state(&self) -> Option<crate::core_machines::CoreMachineState> {
        self.core_state
            .as_deref()
            .map(crate::core_machines::CoreMachineState::parse)
    }
}

/// A profile that needs a core machine created for it during migration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CoreAddRequest {
    pub(crate) profile: ProfileId,
    pub(crate) target: String,
    pub(crate) name: Option<String>,
    /// `None` for the default session.
    pub(crate) session: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndpointCatalog {
    version: u32,
    /// The local herdr-core whose machines the profiles link to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) core_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selected_profile: Option<ProfileId>,
    #[serde(default)]
    pub(crate) ssh: Vec<SavedSshEndpoint>,
    /// Core machines herdr lists but cannot attach to, in core's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) core_only: Vec<CoreOnlyMachine>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointSelection {
    version: u32,
    selected_profile: Option<ProfileId>,
}

impl Default for EndpointCatalog {
    fn default() -> Self {
        Self {
            version: CATALOG_VERSION,
            core_id: None,
            selected_profile: None,
            ssh: Vec::new(),
            core_only: Vec::new(),
        }
    }
}

impl EndpointCatalog {
    pub(crate) fn load() -> Result<Self, String> {
        Self::load_from_paths(&catalog_path(), &selection_path())
    }

    /// The saved machines and the core-only ones, without this client's selection.
    pub(crate) fn load_listing() -> Result<Self, String> {
        Self::load_from_path(&catalog_path())
    }

    pub(crate) fn load_profiles() -> Result<Vec<SavedSshEndpoint>, String> {
        // Live clients keep their own selection, independent of other attached clients.
        Self::load_from_path(&catalog_path()).map(|catalog| catalog.ssh)
    }

    fn load_from_paths(catalog_path: &Path, selection_path: &Path) -> Result<Self, String> {
        let mut catalog = Self::load_from_path(catalog_path)?;
        match load_selection_from_path(selection_path) {
            Ok(Some(selection)) => {
                let valid = selection.selected_profile.as_ref().is_none_or(|selected| {
                    catalog
                        .ssh
                        .iter()
                        .any(|profile| &profile.id == selected && profile.enabled)
                });
                if valid {
                    catalog.selected_profile = selection.selected_profile;
                } else {
                    tracing::warn!(
                        path = %selection_path.display(),
                        "saved endpoint selection is absent or disabled; using Local"
                    );
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %selection_path.display(),
                    "saved endpoint selection is unavailable; using Local"
                );
            }
        }
        Ok(catalog)
    }

    pub(crate) fn store_profiles(&self) -> Result<(), String> {
        self.store_to_path(&catalog_path())
    }

    pub(crate) fn store_selection(&self) -> Result<(), String> {
        self.store_selection_to_path(&selection_path())
    }

    fn store_selection_to_path(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let content = serde_json::to_vec_pretty(&EndpointSelection {
            version: SELECTION_VERSION,
            selected_profile: self.selected_profile.clone(),
        })
        .map_err(|error| format!("failed to encode endpoint selection: {error}"))?;
        store_private_json(path, &content, "endpoint selection")
    }

    pub(crate) fn add_ssh(
        &mut self,
        label: impl Into<String>,
        target: impl Into<String>,
        session: impl Into<String>,
    ) -> Result<ProfileId, String> {
        if self.ssh.len() >= MAX_PROFILES {
            return Err(format!("at most {MAX_PROFILES} SSH endpoints can be saved"));
        }
        let profile = SavedSshEndpoint::new(label, target, session)?;
        let id = profile.id.clone();
        self.ssh.push(profile);
        Ok(id)
    }

    pub(crate) fn rename_ssh(
        &mut self,
        id: &ProfileId,
        label: impl Into<String>,
    ) -> Result<bool, String> {
        let Some(index) = self.ssh.iter().position(|profile| &profile.id == id) else {
            return Ok(false);
        };
        let mut renamed = self.ssh[index].clone();
        renamed.label = label.into();
        renamed.validate()?;
        self.ssh[index] = renamed;
        Ok(true)
    }

    pub(crate) fn remove_ssh(&mut self, id: &ProfileId) -> bool {
        let previous_len = self.ssh.len();
        self.ssh.retain(|profile| &profile.id != id);
        if self.selected_profile.as_ref() == Some(id) {
            self.selected_profile = None;
        }
        self.ssh.len() != previous_len
    }

    pub(crate) fn select_local(&mut self) {
        self.selected_profile = None;
    }

    pub(crate) fn select_endpoint(&mut self, endpoint_id: &super::ClientEndpointId) -> bool {
        match endpoint_id {
            super::ClientEndpointId::Local => {
                self.select_local();
                true
            }
            super::ClientEndpointId::Ssh(profile_id) => self.select_ssh(profile_id),
        }
    }

    pub(crate) fn select_ssh(&mut self, id: &ProfileId) -> bool {
        if !self
            .ssh
            .iter()
            .any(|profile| &profile.id == id && profile.enabled)
        {
            return false;
        }
        self.selected_profile = Some(id.clone());
        true
    }

    pub(crate) fn has_enabled_ssh(&self) -> bool {
        self.ssh.iter().any(|profile| profile.enabled)
    }

    pub(crate) fn contains_enabled_target_session(&self, target: &str, session: &str) -> bool {
        self.ssh.iter().any(|profile| {
            profile.enabled && profile.target == target && profile.session == session
        })
    }

    pub(crate) fn set_enabled(&mut self, id: &ProfileId, enabled: bool) -> bool {
        let Some(profile) = self.ssh.iter_mut().find(|profile| &profile.id == id) else {
            return false;
        };
        if enabled && profile.needs_setup {
            return false;
        }
        profile.enabled = enabled;
        if !enabled && self.selected_profile.as_ref() == Some(id) {
            self.selected_profile = None;
        }
        true
    }

    /// Migration: links each profile that is neither linked nor failed to the core machine with
    /// its target and session, else asks `add` to create one (`None` leaves it pending).
    /// A failed add is recorded on the profile. Returns the machines `add` created.
    pub(crate) fn link_to_core(
        &mut self,
        machines: &[CoreMachine],
        mut add: impl FnMut(&CoreAddRequest) -> Option<Result<CoreMachine, String>>,
    ) -> Vec<CoreMachine> {
        let mut taken = self
            .ssh
            .iter()
            .filter_map(|profile| profile.core.as_ref().map(|link| link.id.clone()))
            .collect::<HashSet<_>>();
        let mut added: Vec<CoreMachine> = Vec::new();
        for index in 0..self.ssh.len() {
            let profile = self.ssh[index].clone();
            if profile.core.is_some() || profile.core_unlinked.is_some() {
                continue;
            }
            let found = machines
                .iter()
                .chain(added.iter())
                .find(|machine| {
                    !taken.contains(&machine.id)
                        && machine.target == profile.target
                        && machine.herdr_session() == profile.session
                })
                .cloned();
            let machine = match found {
                Some(machine) => machine,
                None => {
                    let request = CoreAddRequest {
                        profile: profile.id.clone(),
                        target: profile.target.clone(),
                        name: crate::core_machines::core_name_from_label(&profile.label),
                        session: (profile.session != crate::session::DEFAULT_SESSION_NAME)
                            .then(|| profile.session.clone()),
                    };
                    match add(&request) {
                        None => continue,
                        Some(Ok(machine)) => {
                            added.push(machine.clone());
                            machine
                        }
                        Some(Err(reason)) => {
                            self.ssh[index].core_unlinked = Some(bounded_text(&reason));
                            continue;
                        }
                    }
                }
            };
            taken.insert(machine.id.clone());
            self.ssh[index].link(&machine);
        }
        added
    }

    /// Follows core's list: linked profiles take core's name, target, session and state; a
    /// profile whose machine is gone is dropped; a machine the SSH bridge can reach and no
    /// profile names arrives "not set up". Returns the dropped profiles.
    pub(crate) fn apply_core_list(&mut self, machines: &[CoreMachine]) -> Vec<SavedSshEndpoint> {
        let mut removed = Vec::new();
        self.ssh.retain(|profile| match &profile.core {
            Some(link) if !machines.iter().any(|machine| machine.id == link.id) => {
                removed.push(profile.clone());
                false
            }
            _ => true,
        });
        if self
            .selected_profile
            .as_ref()
            .is_some_and(|selected| removed.iter().any(|profile| &profile.id == selected))
        {
            self.selected_profile = None;
        }
        for profile in &mut self.ssh {
            let Some(link) = &profile.core else {
                continue;
            };
            if let Some(machine) = machines.iter().find(|machine| machine.id == link.id) {
                profile.observe(machine);
            }
        }
        let previous = std::mem::take(&mut self.core_only);
        self.core_only = machines
            .iter()
            .filter(|machine| !machine.bridgeable() && !machine.temporary)
            .take(MAX_PROFILES)
            .filter_map(|machine| {
                let id = previous
                    .iter()
                    .find(|known| known.core_id == machine.id)
                    .map_or_else(ProfileId::generate, |known| known.id.clone());
                CoreOnlyMachine::of(machine, id)
            })
            .collect();
        for machine in machines {
            if !machine.bridgeable() || machine.temporary || self.linked(&machine.id).is_some() {
                continue;
            }
            if self.ssh.len() >= MAX_PROFILES {
                break;
            }
            match SavedSshEndpoint::from_core(machine) {
                Ok(profile) => self.ssh.push(profile),
                Err(error) => tracing::debug!(
                    machine = machine.name,
                    %error,
                    "core machine cannot be a saved SSH machine"
                ),
            }
        }
        removed
    }

    /// The profile linked to a core machine id.
    pub(crate) fn linked(&self, core_id: &str) -> Option<&SavedSshEndpoint> {
        self.ssh
            .iter()
            .find(|profile| profile.core.as_ref().is_some_and(|link| link.id == core_id))
    }

    /// Saves a machine `herdr machine add` put in core, reusing the profile the server may have
    /// made for it meanwhile. A failed herdr setup saves it disabled with the error.
    pub(crate) fn save_core_machine(
        &mut self,
        machine: &CoreMachine,
        setup_error: Option<&str>,
    ) -> Result<ProfileId, String> {
        let existing = self.ssh.iter().position(|profile| {
            profile
                .core
                .as_ref()
                .is_some_and(|link| link.id == machine.id)
        });
        let mut profile = match existing {
            Some(index) => self.ssh[index].clone(),
            None => {
                if self.ssh.len() >= MAX_PROFILES {
                    return Err(format!("at most {MAX_PROFILES} SSH endpoints can be saved"));
                }
                SavedSshEndpoint::new(&machine.name, &machine.target, machine.herdr_session())?
            }
        };
        profile.link(machine);
        profile.needs_setup = setup_error.is_some();
        profile.enabled = setup_error.is_none();
        profile.setup_error = setup_error.map(bounded_text);
        profile.validate()?;
        let id = profile.id.clone();
        match existing {
            Some(index) => self.ssh[index] = profile,
            None => self.ssh.push(profile),
        }
        if setup_error.is_some() && self.selected_profile.as_ref() == Some(&id) {
            self.selected_profile = None;
        }
        Ok(id)
    }

    /// Records the outcome of herdr's own preparation of a saved machine.
    pub(crate) fn record_setup(&mut self, id: &ProfileId, error: Option<&str>) -> bool {
        let Some(profile) = self.ssh.iter_mut().find(|profile| &profile.id == id) else {
            return false;
        };
        profile.needs_setup = error.is_some();
        profile.setup_error = error.map(bounded_text);
        profile.enabled = error.is_none();
        if error.is_some() && self.selected_profile.as_ref() == Some(id) {
            self.selected_profile = None;
        }
        true
    }

    /// Keeps a linked profile but forgets herdr's setup, as for a machine added elsewhere.
    pub(crate) fn forget_setup(&mut self, id: &ProfileId) -> bool {
        let Some(profile) = self.ssh.iter_mut().find(|profile| &profile.id == id) else {
            return false;
        };
        profile.needs_setup = true;
        profile.enabled = false;
        profile.setup_error = None;
        if self.selected_profile.as_ref() == Some(id) {
            self.selected_profile = None;
        }
        true
    }

    /// Takes a core reply (rename) for a linked profile.
    pub(crate) fn observe_core_machine(&mut self, id: &ProfileId, machine: &CoreMachine) -> bool {
        let Some(profile) = self.ssh.iter_mut().find(|profile| &profile.id == id) else {
            return false;
        };
        profile.observe(machine);
        true
    }

    /// Lets the next sync try linking a profile whose link failed.
    pub(crate) fn retry_link(&mut self, id: &ProfileId) -> bool {
        let Some(profile) = self.ssh.iter_mut().find(|profile| &profile.id == id) else {
            return false;
        };
        profile.core_unlinked = None;
        true
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != CATALOG_VERSION {
            return Err(format!(
                "unsupported endpoint catalog version {}; expected {CATALOG_VERSION}",
                self.version
            ));
        }
        if self.ssh.len() > MAX_PROFILES {
            return Err(format!(
                "endpoint catalog contains more than {MAX_PROFILES} SSH profiles"
            ));
        }
        if self.core_id.as_ref().is_some_and(|id| {
            id.is_empty() || id.len() > MAX_LABEL_BYTES || id.chars().any(char::is_control)
        }) {
            return Err("endpoint catalog has an invalid core id".into());
        }
        let mut ids = HashSet::new();
        for profile in &self.ssh {
            profile.validate()?;
            if !ids.insert(profile.id.clone()) {
                return Err(format!("duplicate endpoint profile id {}", profile.id));
            }
        }
        if self.core_only.len() > MAX_PROFILES {
            return Err(format!(
                "endpoint catalog lists more than {MAX_PROFILES} core-only machines"
            ));
        }
        for machine in &self.core_only {
            let valid = CoreOnlyMachine::of(
                &CoreMachine {
                    id: machine.core_id.clone(),
                    name: machine.name.clone(),
                    target: String::new(),
                    via: machine.reach == CoreOnlyReach::Via,
                    temporary: false,
                    session: None,
                    network: machine.reach == CoreOnlyReach::Network,
                    state: machine.core_state.clone(),
                    why: machine.core_why.clone(),
                    version: None,
                },
                machine.id.clone(),
            )
            .is_some_and(|checked| checked == *machine);
            if !valid || !ids.insert(machine.id.clone()) {
                return Err(format!("invalid core-only machine {}", machine.id));
            }
        }
        if self.selected_profile.as_ref().is_some_and(|selected| {
            !self
                .ssh
                .iter()
                .any(|profile| &profile.id == selected && profile.enabled)
        }) {
            return Err("selected SSH endpoint is absent or disabled in the catalog".into());
        }
        Ok(())
    }

    pub(crate) fn load_from_path(path: &Path) -> Result<Self, String> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(format!(
                    "failed to open endpoint catalog {}: {error}",
                    path.display()
                ))
            }
        };
        let metadata = file
            .metadata()
            .map_err(|error| format!("failed to inspect endpoint catalog: {error}"))?;
        if metadata.len() > MAX_CATALOG_BYTES {
            return Err("endpoint catalog exceeds the storage limit".into());
        }
        let mut content = String::new();
        file.take(MAX_CATALOG_BYTES + 1)
            .read_to_string(&mut content)
            .map_err(|error| format!("failed to read endpoint catalog: {error}"))?;
        if content.len() as u64 > MAX_CATALOG_BYTES {
            return Err("endpoint catalog exceeds the storage limit".into());
        }
        Self::parse(&content)
    }

    fn parse(content: &str) -> Result<Self, String> {
        let mut catalog: Self = serde_json::from_str(content)
            .map_err(|error| format!("stored endpoint catalog is invalid: {error}"))?;
        if catalog.version == LEGACY_CATALOG_VERSION {
            if catalog.core_id.is_some()
                || catalog.ssh.iter().any(|profile| {
                    profile.core.is_some()
                        || profile.core_unlinked.is_some()
                        || profile.needs_setup
                        || profile.setup_error.is_some()
                        || profile.core_state.is_some()
                        || profile.core_why.is_some()
                })
            {
                return Err("version 1 endpoint catalog has version 2 fields".into());
            }
            catalog.version = CATALOG_VERSION;
        }
        catalog.validate()?;
        Ok(catalog)
    }

    pub(crate) fn store_to_path(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let content = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("failed to encode endpoint catalog: {error}"))?;
        keep_legacy_catalog(path)?;
        store_private_json(path, &content, "endpoint catalog")
    }
}

/// Before the first version 2 write, copies a version 1 file to `<name>.v1` unless one exists.
fn keep_legacy_catalog(path: &Path) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let Ok(content) = std::fs::read(path) else {
        return Ok(());
    };
    let legacy = serde_json::from_slice::<Version>(&content)
        .is_ok_and(|stored| stored.version == LEGACY_CATALOG_VERSION);
    let backup = legacy_backup_path(path);
    if !legacy || backup.exists() {
        return Ok(());
    }
    store_private_json(&backup, &content, "version 1 endpoint catalog backup")
}

pub(crate) fn legacy_backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".v1");
    path.with_file_name(name)
}

fn load_selection_from_path(path: &Path) -> Result<Option<EndpointSelection>, String> {
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("failed to read endpoint selection: {error}")),
    };
    if content.len() as u64 > MAX_CATALOG_BYTES {
        return Err("endpoint selection exceeds the storage limit".into());
    }
    let selection: EndpointSelection = serde_json::from_slice(&content)
        .map_err(|error| format!("stored endpoint selection is invalid: {error}"))?;
    if selection.version != SELECTION_VERSION {
        return Err(format!(
            "unsupported endpoint selection version {}; expected {SELECTION_VERSION}",
            selection.version
        ));
    }
    Ok(Some(selection))
}

pub(super) fn store_private_json(
    path: &Path,
    content: &[u8],
    description: &str,
) -> Result<(), String> {
    if content.len() as u64 > MAX_CATALOG_BYTES {
        return Err(format!("{description} exceeds the storage limit"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid {description} path: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create {description} directory: {error}"))?;
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "refusing to replace {description} through a non-file path"
            ));
        }
    }

    let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".endpoints-{}-{sequence}.tmp", std::process::id()));
    let mut temp = crate::platform::create_private_state_file(&temp_path)
        .map_err(|error| format!("failed to create {description}: {error}"))?;
    if let Err(error) = temp.write_all(content).and_then(|()| temp.sync_all()) {
        drop(temp);
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("failed to write {description}: {error}"));
    }
    drop(temp);
    if let Err(error) = crate::platform::replace_file(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("failed to activate {description}: {error}"));
    }
    crate::platform::sync_parent_directory(parent)
        .map_err(|error| format!("failed to persist {description} directory: {error}"))
}

pub(crate) fn catalog_path() -> PathBuf {
    crate::config::state_dir()
        .join("client")
        .join("endpoints.json")
}

fn selection_path() -> PathBuf {
    crate::config::state_dir()
        .join("client")
        .join("endpoint-selection.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "herdr-endpoint-catalog-{}-{name}",
                std::process::id()
            ))
            .join("endpoints.json")
    }

    #[test]
    fn catalog_roundtrip_persists_profiles_without_secret_fields() {
        let path = path("roundtrip");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let mut catalog = EndpointCatalog::default();
        let id = catalog
            .add_ssh("Build", "ssh://dev@build.example:2222", "agents")
            .unwrap();
        assert!(catalog.select_ssh(&id));
        catalog.store_to_path(&path).unwrap();

        let encoded = std::fs::read_to_string(&path).unwrap();
        assert!(!encoded.contains("password"));
        assert!(!encoded.contains("private_key"));
        assert!(!encoded.contains("control_socket"));
        let loaded = EndpointCatalog::load_from_path(&path).unwrap();
        assert_eq!(loaded, catalog);
        assert_eq!(loaded.ssh[0].id, id);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn duplicate_target_and_session_profiles_keep_distinct_opaque_ids() {
        let mut catalog = EndpointCatalog::default();
        let first = catalog.add_ssh("One", "build", "default").unwrap();
        let second = catalog.add_ssh("Two", "build", "default").unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn catalog_rejects_passwords_embedded_in_ssh_targets() {
        let mut catalog = EndpointCatalog::default();
        assert!(catalog
            .add_ssh("Build", "ssh://dev:secret@build.example", "default")
            .unwrap_err()
            .contains("must not contain a password"));
        assert!(catalog
            .add_ssh("Build", "dev:secret@build.example", "default")
            .is_err());
        assert!(catalog
            .add_ssh("Build", "ssh://dev@[::1]:2222", "default")
            .is_ok());
    }

    #[test]
    fn interactive_bootstrap_matches_only_enabled_target_and_session() {
        let mut catalog = EndpointCatalog::default();
        let id = catalog.add_ssh("Build", "build", "agents").unwrap();
        assert!(catalog.contains_enabled_target_session("build", "agents"));
        assert!(!catalog.contains_enabled_target_session("build", "default"));
        assert!(catalog.set_enabled(&id, false));
        assert!(!catalog.contains_enabled_target_session("build", "agents"));
    }

    #[test]
    fn rename_changes_only_the_machine_label() {
        let mut catalog = EndpointCatalog::default();
        let id = catalog.add_ssh("Old", "build", "agents").unwrap();
        let original = catalog.ssh[0].clone();

        assert!(catalog.rename_ssh(&id, "New").unwrap());
        assert_eq!(catalog.ssh[0].label, "New");
        assert_eq!(catalog.ssh[0].id, original.id);
        assert_eq!(catalog.ssh[0].target, original.target);
        assert_eq!(catalog.ssh[0].session, original.session);
        assert!(catalog.rename_ssh(&id, "\n").is_err());
        assert_eq!(catalog.ssh[0].label, "New");
    }

    #[test]
    fn removal_and_disable_return_selection_to_local() {
        let mut catalog = EndpointCatalog::default();
        let first = catalog.add_ssh("One", "one", "default").unwrap();
        assert!(catalog.select_ssh(&first));
        assert!(catalog.set_enabled(&first, false));
        assert_eq!(catalog.selected_profile, None);

        assert!(catalog.set_enabled(&first, true));
        assert!(catalog.select_ssh(&first));
        assert!(catalog.remove_ssh(&first));
        assert_eq!(catalog.selected_profile, None);
    }

    #[test]
    fn catalog_rejects_unknown_fields_instead_of_retaining_possible_secrets() {
        let path = path("unknown-field");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{
              "version": 1,
              "ssh": [{
                "id": "0123456789abcdef0123456789abcdef",
                "label": "Build",
                "target": "build",
                "session": "default",
                "enabled": true,
                "password": "must-not-be-accepted"
              }]
            }"#,
        )
        .unwrap();
        assert!(EndpointCatalog::load_from_path(&path)
            .unwrap_err()
            .contains("unknown field"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn storing_selection_does_not_rewrite_profile_membership() {
        let catalog_path = path("separate-selection");
        let selection_path = catalog_path.with_file_name("selection.json");
        let _ = std::fs::remove_dir_all(catalog_path.parent().unwrap());
        let mut catalog = EndpointCatalog::default();
        let id = catalog.add_ssh("Build", "build", "agents").unwrap();
        catalog.store_to_path(&catalog_path).unwrap();
        let profiles_before = std::fs::read(&catalog_path).unwrap();

        assert!(catalog.select_ssh(&id));
        catalog.store_selection_to_path(&selection_path).unwrap();

        assert_eq!(std::fs::read(&catalog_path).unwrap(), profiles_before);
        assert_eq!(
            load_selection_from_path(&selection_path)
                .unwrap()
                .unwrap()
                .selected_profile,
            Some(id)
        );
        std::fs::remove_dir_all(catalog_path.parent().unwrap()).unwrap();
    }

    #[test]
    fn malformed_selection_does_not_discard_saved_profiles() {
        let catalog_path = path("malformed-selection");
        let selection_path = catalog_path.with_file_name("selection.json");
        let _ = std::fs::remove_dir_all(catalog_path.parent().unwrap());
        let mut catalog = EndpointCatalog::default();
        let id = catalog.add_ssh("Build", "build", "agents").unwrap();
        catalog.store_to_path(&catalog_path).unwrap();
        std::fs::write(&selection_path, b"not json").unwrap();

        let loaded = EndpointCatalog::load_from_paths(&catalog_path, &selection_path).unwrap();
        assert_eq!(loaded.ssh.len(), 1);
        assert_eq!(loaded.ssh[0].id, id);
        assert_eq!(loaded.selected_profile, None);
        std::fs::remove_dir_all(catalog_path.parent().unwrap()).unwrap();
    }

    #[test]
    fn absent_selected_profile_falls_back_without_discarding_catalog() {
        let catalog_path = path("absent-selection");
        let selection_path = catalog_path.with_file_name("selection.json");
        let _ = std::fs::remove_dir_all(catalog_path.parent().unwrap());
        let mut catalog = EndpointCatalog::default();
        let saved = catalog.add_ssh("Build", "build", "agents").unwrap();
        catalog.store_to_path(&catalog_path).unwrap();
        let missing = ProfileId::parse("fedcba9876543210fedcba9876543210").unwrap();
        store_private_json(
            &selection_path,
            &serde_json::to_vec(&EndpointSelection {
                version: SELECTION_VERSION,
                selected_profile: Some(missing),
            })
            .unwrap(),
            "endpoint selection",
        )
        .unwrap();

        let loaded = EndpointCatalog::load_from_paths(&catalog_path, &selection_path).unwrap();
        assert_eq!(loaded.ssh[0].id, saved);
        assert_eq!(loaded.selected_profile, None);
        std::fs::remove_dir_all(catalog_path.parent().unwrap()).unwrap();
    }

    #[test]
    fn invalid_or_missing_selected_profile_is_rejected() {
        let catalog = EndpointCatalog {
            selected_profile: Some(ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap()),
            ..EndpointCatalog::default()
        };
        assert!(catalog.validate().is_err());
    }

    const V1_FIXTURE: &str = r#"{
      "version": 1,
      "selected_profile": "0123456789abcdef0123456789abcdef",
      "ssh": [
        {"id": "0123456789abcdef0123456789abcdef", "label": "Box", "target": "can@box", "session": "default", "enabled": true},
        {"id": "11111111111111111111111111111111", "label": "build/agents", "target": "build", "session": "agents", "enabled": true},
        {"id": "22222222222222222222222222222222", "label": "Lab", "target": "lab", "session": "default", "enabled": false}
      ]
    }"#;

    fn core_machine(id: &str, name: &str, target: &str, session: Option<&str>) -> CoreMachine {
        CoreMachine {
            id: id.into(),
            name: name.into(),
            target: target.into(),
            via: false,
            temporary: false,
            session: session.map(str::to_owned),
            network: false,
            state: Some("connected".into()),
            why: None,
            version: Some("0.1.23".into()),
        }
    }

    #[test]
    fn version_1_migrates_by_matching_adding_and_recording_failures() {
        let mut catalog = EndpointCatalog::parse(V1_FIXTURE).unwrap();
        assert_eq!(catalog.version, CATALOG_VERSION);
        let listed = [core_machine("m1", "box", "can@box", None)];
        let mut requests = Vec::new();
        let added = catalog.link_to_core(&listed, |request| {
            requests.push(request.clone());
            Some(match request.target.as_str() {
                "build" => Ok(core_machine("m2", "build-agents", "build", Some("agents"))),
                _ => Err("cannot reach lab: herdr-core is not installed here (hc_missing)".into()),
            })
        });

        // Match: same target and session, profile id and selection kept, label follows core.
        let matched = &catalog.ssh[0];
        assert_eq!(matched.id.as_str(), "0123456789abcdef0123456789abcdef");
        assert_eq!(matched.core.as_ref().unwrap().id, "m1");
        assert_eq!(matched.label, "box");
        assert_eq!(
            catalog.selected_profile.as_ref().map(ProfileId::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        // Add: a core-valid name and the non-default session go to core.
        assert_eq!(
            requests[0],
            CoreAddRequest {
                profile: catalog.ssh[1].id.clone(),
                target: "build".into(),
                name: Some("build-agents".into()),
                session: Some("agents".into()),
            }
        );
        assert_eq!(added.len(), 1);
        assert_eq!(catalog.ssh[1].core.as_ref().unwrap().id, "m2");
        assert!(catalog.ssh[1].enabled);
        // Add fails: kept unlinked with the reason, never retried by a later pass.
        let lab = &catalog.ssh[2];
        assert!(lab.core.is_none() && !lab.enabled);
        assert!(lab.core_unlinked.as_deref().unwrap().contains("hc_missing"));
        assert!(catalog
            .link_to_core(&listed, |_| panic!("a recorded failure is not retried"))
            .is_empty());
        assert_eq!(requests.len(), 2);
        catalog.validate().unwrap();
    }

    #[test]
    fn a_version_2_catalog_loads_unchanged_and_needs_no_core_calls() {
        let mut catalog = EndpointCatalog {
            core_id: Some("local-core".into()),
            ..EndpointCatalog::default()
        };
        let machine = core_machine("m1", "box", "can@box", None);
        catalog.save_core_machine(&machine, None).unwrap();
        let encoded = serde_json::to_string(&catalog).unwrap();
        assert!(encoded.contains(r#""version":2"#), "{encoded}");
        let mut loaded = EndpointCatalog::parse(&encoded).unwrap();
        assert_eq!(loaded, catalog);
        assert!(loaded
            .link_to_core(&[machine], |_| panic!(
                "linked profiles are not added again"
            ))
            .is_empty());
        assert_eq!(loaded, catalog);
    }

    #[test]
    fn the_first_version_2_write_keeps_the_version_1_file_beside_it() {
        let path = path("legacy-backup");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, V1_FIXTURE).unwrap();
        let mut catalog = EndpointCatalog::load_from_path(&path).unwrap();
        catalog.core_id = Some("local-core".into());
        catalog.store_to_path(&path).unwrap();
        catalog.store_to_path(&path).unwrap();

        let backup = legacy_backup_path(&path);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), V1_FIXTURE);
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("\"version\": 2"));
        assert_eq!(EndpointCatalog::load_from_path(&path).unwrap(), catalog);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn version_1_files_cannot_carry_version_2_fields() {
        let error = EndpointCatalog::parse(
            r#"{"version": 1, "ssh": [{"id": "0123456789abcdef0123456789abcdef", "label": "Box",
                "target": "box", "session": "default", "enabled": true,
                "core": {"id": "m1", "name": "box"}}]}"#,
        )
        .unwrap_err();
        assert!(error.contains("version 2 fields"), "{error}");
        assert!(EndpointCatalog::parse(r#"{"version": 3, "ssh": []}"#).is_err());
    }

    #[test]
    fn a_machine_herdr_has_not_set_up_stays_disabled_until_setup_succeeds() {
        let mut catalog = EndpointCatalog::default();
        let machine = core_machine("m1", "box", "can@box", None);
        catalog.apply_core_list(std::slice::from_ref(&machine));
        let id = catalog.ssh[0].id.clone();
        assert!(catalog.ssh[0].needs_setup && !catalog.ssh[0].enabled);
        assert!(!catalog.set_enabled(&id, true), "enable is refused");
        assert!(!catalog.select_ssh(&id));
        assert!(catalog.set_enabled(&id, false));

        assert!(catalog.record_setup(&id, Some("remote herdr is missing")));
        assert!(catalog.ssh[0].needs_setup);
        assert!(catalog.record_setup(&id, None));
        assert!(catalog.ssh[0].enabled && !catalog.ssh[0].needs_setup);
        assert!(catalog.select_ssh(&id));

        // Disable and enable are herdr's alone: the link and core state stay as they were.
        let link = catalog.ssh[0].core.clone();
        assert!(catalog.set_enabled(&id, false));
        assert!(catalog.set_enabled(&id, true));
        assert_eq!(catalog.ssh[0].core, link);
        assert_eq!(catalog.ssh[0].core_state.as_deref(), Some("connected"));

        assert!(catalog.forget_setup(&id));
        assert!(catalog.ssh[0].needs_setup && catalog.selected_profile.is_none());
        assert_eq!(catalog.ssh[0].core, link);
    }

    #[test]
    fn a_save_after_the_server_saw_the_machine_reuses_its_profile() {
        let mut catalog = EndpointCatalog::default();
        let machine = core_machine("m1", "box", "can@box", Some("agents"));
        catalog.apply_core_list(std::slice::from_ref(&machine));
        let id = catalog.ssh[0].id.clone();
        assert_eq!(catalog.ssh[0].session, "agents");
        assert_eq!(catalog.save_core_machine(&machine, None).unwrap(), id);
        assert_eq!(catalog.ssh.len(), 1);
        assert!(catalog.ssh[0].enabled);
    }

    #[test]
    fn core_list_changes_rename_drop_and_never_touch_unlinked_profiles() {
        let mut catalog = EndpointCatalog::default();
        let plain = catalog.add_ssh("Plain", "plain", "default").unwrap();
        let machine = core_machine("m1", "box", "can@box", None);
        let linked = catalog.save_core_machine(&machine, None).unwrap();
        assert!(catalog.select_ssh(&linked));

        let mut renamed = machine.clone();
        renamed.name = "vps".into();
        renamed.state = Some("needs_update".into());
        assert!(catalog.apply_core_list(&[renamed]).is_empty());
        assert_eq!(catalog.ssh[1].label, "vps");
        assert_eq!(catalog.ssh[1].core.as_ref().unwrap().name, "vps");
        assert_eq!(catalog.ssh[1].core_state.as_deref(), Some("needs_update"));

        let removed = catalog.apply_core_list(&[]);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, linked);
        assert_eq!(catalog.ssh.len(), 1);
        assert_eq!(catalog.ssh[0].id, plain);
        assert_eq!(catalog.selected_profile, None);
    }

    #[test]
    fn core_only_machines_round_trip_and_bad_ones_are_rejected() {
        let path = path("core-only");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let mut via = core_machine("m7", "wsl", "wsl.exe -d Ubuntu -e sh -c", None);
        via.via = true;
        via.state = Some("connected".into());
        let mut catalog = EndpointCatalog::default();
        catalog.apply_core_list(&[via]);
        assert!(catalog.ssh.is_empty());
        assert_eq!(catalog.core_only.len(), 1);
        assert_eq!(catalog.core_only[0].reach, CoreOnlyReach::Via);
        catalog.store_to_path(&path).unwrap();
        assert_eq!(EndpointCatalog::load_from_path(&path).unwrap(), catalog);

        let mut duplicate = catalog.clone();
        duplicate.core_only.push(duplicate.core_only[0].clone());
        duplicate.store_to_path(&path).unwrap_err();
        let mut control = catalog.clone();
        control.core_only[0].name = "bad\nname".into();
        control.store_to_path(&path).unwrap_err();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
