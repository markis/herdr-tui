use std::io::IsTerminal as _;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, SetAttribute};
use crossterm::{cursor, execute, terminal};
use serde::Serialize;

use crate::client::endpoint::{EndpointCatalog, ProfileId, SavedSshEndpoint, MAX_LABEL_BYTES};
use crate::core_machines::CoreMachine;

const HELP: &str = "Usage:
  herdr machine list [--json]
  herdr machine status [<label-or-id>] [--json]
  herdr machine reconnect <label-or-id>
  herdr machine add <ssh-target> [--label <label>] [--remote-session <name>]
  herdr machine rename <profile-id> --label <label>
  herdr machine remove <profile-id> [--herdr-only]
  herdr machine enable <profile-id>
  herdr machine disable <profile-id>

Add prepares the remote Herdr installation and starts its server before saving.
Missing or incompatible installations require approval in an interactive terminal.
Changes apply automatically to open local Herdr clients.
Removing or disabling a machine leaves its remote sessions running.
Saved machines contain only a label, SSH target, explicit Herdr session, and enabled state.
SSH credentials and key material remain owned by OpenSSH.

When the local server runs on herdr-core, herdr-core's machine list decides which machines
exist and herdr keeps the rest. Add runs `hc machine add` first, rename and remove change the
core machine too (--herdr-only keeps it there), and list shows core machines herdr has not set
up as \"not set up\" and machines its SSH bridge cannot reach as \"core only\".";

#[derive(Debug, Serialize)]
struct MachineListRow {
    id: Option<String>,
    label: String,
    target: String,
    session: String,
    enabled: bool,
    selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    via: bool,
    /// `not set up`, `core only` or `not in core`, when the row is not an ordinary machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    herdr: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

const NOT_SET_UP: &str = "not set up";
const CORE_ONLY: &str = "core only";
const NOT_IN_CORE: &str = "not in core";

impl MachineListRow {
    fn from_profile(catalog: &EndpointCatalog, profile: &SavedSshEndpoint) -> Self {
        Self {
            id: Some(profile.id.to_string()),
            label: profile.label.clone(),
            target: profile.target.clone(),
            session: profile.session.clone(),
            enabled: profile.enabled,
            selected: catalog.selected_profile.as_ref() == Some(&profile.id),
            state: None,
            version: None,
            via: false,
            herdr: None,
            note: None,
        }
    }

    /// A profile as the saved file last recorded it, for when core cannot be asked.
    fn cached(catalog: &EndpointCatalog, profile: &SavedSshEndpoint) -> Self {
        let mut row = Self::from_profile(catalog, profile);
        row.state = profile.core_state.clone();
        row.herdr = if profile.needs_setup {
            Some(NOT_SET_UP)
        } else if profile.core.is_none() {
            Some(NOT_IN_CORE)
        } else {
            None
        };
        row.note = profile
            .setup_error
            .clone()
            .or_else(|| profile.core_unlinked.clone())
            .or_else(|| profile.core_why.clone());
        row
    }
}

/// Core's machines joined with herdr's overlay, then the profiles core does not know.
fn join_rows(catalog: &EndpointCatalog, machines: &[CoreMachine]) -> Vec<MachineListRow> {
    let mut rows = Vec::new();
    for machine in machines {
        let profile = catalog.linked(&machine.id);
        let mut row = match profile {
            Some(profile) => MachineListRow::from_profile(catalog, profile),
            None => MachineListRow {
                id: None,
                label: String::new(),
                target: String::new(),
                session: String::new(),
                enabled: false,
                selected: false,
                state: None,
                version: None,
                via: false,
                herdr: None,
                note: None,
            },
        };
        row.label = machine.name.clone();
        row.target = machine.target.clone();
        row.session = machine.herdr_session().to_owned();
        row.via = machine.via;
        row.state = machine.state.clone();
        row.version = machine.version.clone();
        row.herdr = if !machine.bridgeable() {
            Some(CORE_ONLY)
        } else if profile.is_none_or(|profile| profile.needs_setup) {
            Some(NOT_SET_UP)
        } else {
            None
        };
        row.note = profile
            .and_then(|profile| profile.setup_error.clone())
            .or_else(|| machine.why.clone());
        rows.push(row);
    }
    for profile in &catalog.ssh {
        let listed = profile
            .core
            .as_ref()
            .is_some_and(|link| machines.iter().any(|machine| machine.id == link.id));
        if !listed {
            let mut row = MachineListRow::from_profile(catalog, profile);
            row.herdr = Some(NOT_IN_CORE);
            row.note = profile.core_unlinked.clone();
            rows.push(row);
        }
    }
    rows
}

/// Where machines live for these commands: the saved file alone, or herdr-core's list with the
/// file as herdr's overlay.
enum Backend {
    Pty,
    #[cfg(unix)]
    Core(crate::core_machines::CoreAccess),
    /// The local server uses core, but core cannot be reached from here.
    #[cfg(unix)]
    CoreDown(String),
}

/// The backend of the local server, or of the server `herdr` would start from this environment.
fn backend() -> Backend {
    #[cfg(unix)]
    {
        let running = crate::api::client::ApiClient::local()
            .status()
            .ok()
            .and_then(|status| status.backend);
        let config_enabled = crate::config::Config::load().config.core.enabled;
        match crate::core_machines::CoreAccess::for_local_server(running.as_ref(), config_enabled) {
            Ok(Some(access)) => return Backend::Core(access),
            Ok(None) => {}
            Err(error) => return Backend::CoreDown(error),
        }
    }
    Backend::Pty
}

/// This core's id and machines, checked against the core the catalog links to.
#[cfg(unix)]
fn core_view(
    access: &crate::core_machines::CoreAccess,
    catalog: &EndpointCatalog,
) -> Result<(String, Vec<CoreMachine>), String> {
    let core_id = access.core_id().map_err(|error| error.to_string())?;
    if let Some(other) = catalog.core_id.as_ref().filter(|other| **other != core_id) {
        return Err(format!(
            "saved machines are linked to another herdr-core ({other}), not hc session {}",
            access.session()
        ));
    }
    let machines = access.list().map_err(|error| error.to_string())?;
    Ok((core_id, machines))
}

pub(super) fn run_machine_command(args: &[String]) -> std::io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("list") => list(&args[1..]),
        Some("status") => status(&args[1..]),
        Some("reconnect") => reconnect(&args[1..]),
        Some("add") => add(&args[1..]),
        Some("rename") => rename(&args[1..]),
        Some("remove") => remove(&args[1..]),
        Some("enable") => set_enabled(&args[1..], true),
        Some("disable") => set_enabled(&args[1..], false),
        Some("help" | "--help" | "-h") => {
            println!("{HELP}");
            Ok(0)
        }
        _ => {
            eprintln!("{HELP}");
            Ok(2)
        }
    }
}

fn list(args: &[String]) -> std::io::Result<i32> {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => {
            eprintln!("usage: herdr machine list [--json]");
            return Ok(2);
        }
    };
    let catalog = load_catalog()?;
    let (rows, core) = match backend() {
        Backend::Pty => (
            catalog
                .ssh
                .iter()
                .map(|profile| MachineListRow::from_profile(&catalog, profile))
                .collect::<Vec<_>>(),
            false,
        ),
        #[cfg(unix)]
        Backend::Core(access) => match core_view(&access, &catalog) {
            Ok((_, machines)) => (join_rows(&catalog, &machines), true),
            Err(error) => (cached_rows(&catalog, &error), true),
        },
        #[cfg(unix)]
        Backend::CoreDown(error) => (cached_rows(&catalog, &error), true),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(std::io::Error::other)?
        );
        return Ok(0);
    }
    if rows.is_empty() {
        println!("No saved SSH machines.");
        return Ok(0);
    }
    for row in rows {
        let enabled = if row.enabled { "enabled" } else { "disabled" };
        let id = row.id.as_deref().unwrap_or("-");
        if !core {
            println!(
                "{id}\t{}\t{}\t{}\t{enabled}",
                row.label, row.target, row.session
            );
            continue;
        }
        println!(
            "{id}\t{}\t{}\t{}\t{enabled}\t{}\t{}",
            row.label,
            row.target,
            row.session,
            row.state.as_deref().unwrap_or("-"),
            row.herdr.unwrap_or(""),
        );
        if let Some(note) = &row.note {
            println!("  {}", note.escape_debug());
        }
    }
    Ok(0)
}

#[cfg(unix)]
fn cached_rows(catalog: &EndpointCatalog, error: &str) -> Vec<MachineListRow> {
    eprintln!("herdr-core is unavailable ({error}); showing the saved list");
    let core_only = catalog.core_only.iter().map(|machine| MachineListRow {
        id: None,
        label: machine.name.clone(),
        target: String::new(),
        session: String::new(),
        enabled: false,
        selected: false,
        state: machine.core_state.clone(),
        version: None,
        via: machine.reach == crate::client::endpoint::CoreOnlyReach::Via,
        herdr: Some(CORE_ONLY),
        note: machine.core_why.clone(),
    });
    catalog
        .ssh
        .iter()
        .map(|profile| MachineListRow::cached(catalog, profile))
        .chain(core_only)
        .collect()
}

#[derive(Serialize)]
struct MachineStatusRow<'a> {
    id: &'a str,
    label: &'a str,
    status: &'static str,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    core_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    core_why: Option<String>,
}

fn status(args: &[String]) -> std::io::Result<i32> {
    let mut json = false;
    let mut selector = None;
    for arg in args {
        if arg == "--json" && !json {
            json = true;
        } else if !arg.starts_with('-') && selector.is_none() {
            selector = Some(arg.as_str());
        } else {
            eprintln!("usage: herdr machine status [<label-or-id>] [--json]");
            return Ok(2);
        }
    }
    let catalog = load_catalog()?;
    let profiles = match selector {
        Some(selector) => match super::target::resolve_machine(&catalog.ssh, selector) {
            Ok(profile) => vec![profile],
            Err(error) => {
                eprintln!("{error}");
                return Ok(2);
            }
        },
        None => catalog.ssh.iter().collect(),
    };
    let core_machines = core_machines_for_status(&catalog);
    let rows = profiles
        .into_iter()
        .map(|profile| {
            let (status, error) = if profile.needs_setup {
                ("not set up", profile.setup_error.clone())
            } else if !profile.enabled {
                ("disabled", None)
            } else {
                match crate::remote::check_saved_ssh(&profile.target, &profile.session) {
                    Ok(()) => ("reachable", None),
                    Err(error) => {
                        let message = error.to_string();
                        let status = if crate::remote::ssh_error_requires_authentication(&message) {
                            "auth required"
                        } else {
                            "error"
                        };
                        (status, Some(message))
                    }
                }
            };
            let core = profile.core.as_ref().and_then(|link| {
                core_machines
                    .as_ref()?
                    .iter()
                    .find(|machine| machine.id == link.id)
            });
            MachineStatusRow {
                id: profile.id.as_str(),
                label: &profile.label,
                status,
                error,
                core_state: core
                    .and_then(|machine| machine.state.clone())
                    .or_else(|| profile.core_state.clone()),
                core_why: core
                    .map(|machine| machine.why.clone())
                    .unwrap_or_else(|| profile.core_why.clone()),
            }
        })
        .collect::<Vec<_>>();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(std::io::Error::other)?
        );
    } else {
        for row in &rows {
            match &row.core_state {
                Some(state) => println!("{}\t{}\t{}\tcore: {state}", row.id, row.label, row.status),
                None => println!("{}\t{}\t{}", row.id, row.label, row.status),
            }
            if let Some(why) = &row.core_why {
                println!("  core: {}", why.escape_debug());
            }
            if let Some(error) = &row.error {
                println!("  {}", error.escape_debug());
            }
        }
        if rows.is_empty() {
            println!("No saved SSH machines.");
        }
    }
    Ok(i32::from(rows.iter().any(|row| row.error.is_some())))
}

/// Core's current machines when the core backend is active and reachable.
fn core_machines_for_status(catalog: &EndpointCatalog) -> Option<Vec<CoreMachine>> {
    match backend() {
        Backend::Pty => None,
        #[cfg(unix)]
        Backend::Core(access) => match core_view(&access, catalog) {
            Ok((_, machines)) => Some(machines),
            Err(error) => {
                eprintln!("herdr-core is unavailable ({error}); showing saved core states");
                None
            }
        },
        #[cfg(unix)]
        Backend::CoreDown(error) => {
            eprintln!("herdr-core is unavailable ({error}); showing saved core states");
            None
        }
    }
}

fn reconnect(args: &[String]) -> std::io::Result<i32> {
    use std::io::IsTerminal;
    let [selector] = args else {
        eprintln!("usage: herdr machine reconnect <label-or-id>");
        return Ok(2);
    };
    let catalog = load_catalog()?;
    let profile = match super::target::resolve_machine(&catalog.ssh, selector) {
        Ok(profile) => profile.clone(),
        Err(error) => {
            eprintln!("{error}");
            return Ok(2);
        }
    };
    #[cfg(unix)]
    if let Backend::Core(access) = backend() {
        reconnect_core(&access, &profile);
    }
    if !std::io::stdin().is_terminal() {
        eprintln!("reconnect requires an interactive terminal; use herdr machine status for noninteractive checks");
        return Ok(2);
    }
    if profile.needs_setup {
        return set_up_saved(&profile);
    }
    let mut authentication = crate::remote::ssh_authentication_command(&profile.target)?;
    if !authentication.command.status()?.success() {
        eprintln!("SSH authentication failed; the saved machine was not changed.");
        return Ok(1);
    }
    crate::remote::check_saved_ssh(&profile.target, &profile.session)?;
    println!(
        "Machine {} is reachable. Open Herdr clients retry within 30 seconds.",
        profile.id
    );
    Ok(0)
}

/// Asks core to redial a linked machine, or lets the server retry linking an unlinked one.
#[cfg(unix)]
fn reconnect_core(access: &crate::core_machines::CoreAccess, profile: &SavedSshEndpoint) {
    match &profile.core {
        Some(link) => {
            match access.call("machine.connect", serde_json::json!({"machine": link.name})) {
                Ok(view) => println!(
                    "herdr-core: {} is {}",
                    link.name,
                    view.get("state")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                ),
                Err(error) => eprintln!("herdr-core could not reconnect {}: {error}", link.name),
            }
        }
        None if profile.core_unlinked.is_some() => {
            let retried = load_catalog().and_then(|mut catalog| {
                if catalog.retry_link(&profile.id) {
                    store_catalog(&catalog)?;
                }
                Ok(())
            });
            match retried {
                Ok(()) => println!("The local server retries adding this machine to herdr-core."),
                Err(error) => eprintln!("error: {error}"),
            }
        }
        None => {}
    }
}

/// herdr's preparation of a machine core already has, then the profile is enabled.
fn set_up_saved(profile: &SavedSshEndpoint) -> std::io::Result<i32> {
    let prepared = crate::remote::SavedSshSetup::connect(&profile.target)
        .and_then(|setup| setup.prepare(&profile.session));
    let error = prepared.as_ref().err().map(ToString::to_string);
    let mut catalog = load_catalog()?;
    if !catalog.record_setup(&profile.id, error.as_deref()) {
        eprintln!("machine profile {} was not found", profile.id);
        return Ok(1);
    }
    store_catalog(&catalog)?;
    match prepared {
        Ok(metadata) => {
            if let Some(metadata) = metadata {
                crate::client::endpoint::SshMetadataCache::new(
                    profile.id.as_str(),
                    &profile.target,
                    &profile.session,
                )?
                .store(&metadata);
            }
            println!("Set up SSH machine {}. Remote server is ready.", profile.id);
            Ok(0)
        }
        Err(error) => {
            eprintln!("error: {error}; the machine stays saved but disabled");
            crate::remote::print_saved_ssh_error_hint(&error, &profile.target);
            Ok(1)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AddArgs {
    target: String,
    label: Option<String>,
    session: Option<String>,
}

fn parse_add_args(args: &[String]) -> Result<AddArgs, String> {
    let args = super::expand_equals_args(args, &["--label", "--remote-session"]);
    let mut target = None;
    let mut label = None;
    let mut session = None;
    let mut index = 0;
    while index < args.len() {
        let (name, value) = match args[index].as_str() {
            "--label" | "--remote-session" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("missing value for {}", args[index]));
                };
                index += 2;
                (args[index - 2].as_str(), value.clone())
            }
            positional if !positional.starts_with('-') && target.is_none() => {
                target = Some(positional.to_owned());
                index += 1;
                continue;
            }
            unknown => {
                return Err(format!("unknown machine add option: {unknown}"));
            }
        };
        match name {
            "--label" if label.is_none() => label = Some(value),
            "--remote-session" if session.is_none() => session = Some(value),
            "--remote-session" => {
                return Err("--remote-session can only be specified once".into());
            }
            "--label" => {
                return Err("--label can only be specified once".into());
            }
            _ => unreachable!("validated machine add option"),
        }
    }
    let target = target.ok_or_else(|| {
        "usage: herdr machine add <ssh-target> [--label <label>] [--remote-session <name>]"
            .to_owned()
    })?;
    Ok(AddArgs {
        target,
        label,
        session,
    })
}

/// Names the machine after the SSH host, plus the session when it is not the default.
fn default_label(target: &str, session: &str) -> String {
    let url = target
        .strip_prefix("ssh://")
        .map(|authority| authority.trim_end_matches('/'));
    let authority = url.unwrap_or(target);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match (url, host.strip_prefix('[')) {
        (Some(_), Some(bracketed)) => bracketed.split_once(']').map_or(host, |(ip, _)| ip),
        (Some(_), None) => host.split_once(':').map_or(host, |(host, _)| host),
        (None, _) => host,
    };
    if session == crate::session::DEFAULT_SESSION_NAME {
        host.to_owned()
    } else {
        format!("{host}/{session}")
    }
}

fn check_default_label(catalog: &EndpointCatalog, label: &str) -> Result<(), String> {
    if label.len() > MAX_LABEL_BYTES {
        return Err(format!(
            "default machine name '{label}' is longer than {MAX_LABEL_BYTES} bytes; pass --label to choose a name"
        ));
    }
    if catalog.ssh.iter().any(|profile| profile.label == label) {
        return Err(format!(
            "a machine named '{label}' already exists; pass --label to choose another name"
        ));
    }
    Ok(())
}

fn add(args: &[String]) -> std::io::Result<i32> {
    let AddArgs {
        target,
        label,
        session,
    } = match parse_add_args(args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            return Ok(2);
        }
    };
    let mut setup = None;
    let session =
        if session.is_none() && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
            let discovered = (|| {
                let connection = crate::remote::SavedSshSetup::connect(&target)?;
                let sessions = connection.running_sessions()?;
                let session = select_remote_session(&sessions, &target)?;
                setup = Some(connection);
                Ok::<_, std::io::Error>(session)
            })();
            match discovered {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("error: {error}; machine was not saved");
                    crate::remote::print_saved_ssh_error_hint(&error, &target);
                    return Ok(1);
                }
            }
        } else {
            session.unwrap_or_else(|| crate::session::DEFAULT_SESSION_NAME.to_owned())
        };
    let label_is_default = label.is_none();
    let label = label.unwrap_or_else(|| default_label(&target, &session));
    let mut catalog = load_catalog()?;
    if label_is_default {
        if let Err(error) = check_default_label(&catalog, &label) {
            eprintln!("error: {error}");
            return Ok(2);
        }
    }
    match catalog.add_ssh(label.clone(), &target, session.clone()) {
        Ok(_) => {}
        Err(error) => {
            eprintln!("error: {error}");
            return Ok(2);
        }
    }
    match backend() {
        Backend::Pty => {}
        #[cfg(unix)]
        Backend::Core(access) => return add_core(&access, &target, &label, &session, setup),
        #[cfg(unix)]
        Backend::CoreDown(error) => {
            eprintln!("error: herdr-core is unavailable ({error}); machine was not saved");
            return Ok(1);
        }
    }
    let metadata = match setup
        .map(Ok)
        .unwrap_or_else(|| crate::remote::SavedSshSetup::connect(&target))
        .and_then(|setup| setup.prepare(&session))
    {
        Ok(metadata) => metadata,
        Err(error) => {
            eprintln!("error: {error}; machine was not saved");
            crate::remote::print_saved_ssh_error_hint(&error, &target);
            return Ok(1);
        }
    };
    // Setup can wait for human approval. Do not overwrite catalog edits made meanwhile.
    let mut catalog = load_catalog().map_err(|error| {
        std::io::Error::other(format!(
            "remote prepared, but machine was not saved: {error}"
        ))
    })?;
    if label_is_default {
        if let Err(error) = check_default_label(&catalog, &label) {
            eprintln!("error: {error}; machine was not saved");
            return Ok(2);
        }
    }
    let id = match catalog.add_ssh(label, &target, &session) {
        Ok(id) => id,
        Err(error) => {
            eprintln!("error: {error}");
            return Ok(2);
        }
    };
    store_catalog(&catalog).map_err(|error| {
        std::io::Error::other(format!(
            "remote prepared, but machine was not saved: {error}"
        ))
    })?;
    if let Some(metadata) = metadata {
        crate::client::endpoint::SshMetadataCache::new(id.as_str(), &target, &session)?
            .store(&metadata);
    }
    println!("Saved SSH machine {id}. Remote server is ready.");
    println!("Open Herdr clients connect automatically.");
    Ok(0)
}

/// Core first, through `hc machine add` on this terminal so core can ask to install hc there;
/// then herdr's own setup. A failed herdr setup keeps the core machine and saves it disabled.
#[cfg(unix)]
fn add_core(
    access: &crate::core_machines::CoreAccess,
    target: &str,
    label: &str,
    session: &str,
    setup: Option<crate::remote::SavedSshSetup>,
) -> std::io::Result<i32> {
    let before = match core_view(access, &load_catalog()?) {
        Ok((_, machines)) => machines,
        Err(error) => {
            eprintln!("error: {error}; machine was not saved");
            return Ok(1);
        }
    };
    let name = crate::core_machines::core_name_from_label(label);
    let mut command = access.hc_command();
    command.args(["machine", "add", target]);
    if let Some(name) = &name {
        command.args(["--name", name]);
    }
    if session != crate::session::DEFAULT_SESSION_NAME {
        command.args(["--session", session]);
    }
    if !command.status()?.success() {
        eprintln!("error: hc machine add failed; machine was not saved");
        return Ok(1);
    }
    let after = access.list()?;
    let Some(machine) = find_added(&before, &after, name.as_deref(), target) else {
        eprintln!("error: hc machine add finished, but herdr-core does not list the machine");
        return Ok(1);
    };

    let prepared = setup
        .map(Ok)
        .unwrap_or_else(|| crate::remote::SavedSshSetup::connect(target))
        .and_then(|setup| setup.prepare(session));
    let setup_error = prepared.as_ref().err().map(ToString::to_string);
    // Setup can wait for human approval; save onto a fresh read.
    let mut catalog = load_catalog()?;
    let core_id = access.core_id()?;
    if catalog
        .core_id
        .as_ref()
        .is_some_and(|linked| *linked != core_id)
    {
        eprintln!("error: saved machines are linked to another herdr-core; machine was not saved");
        return Ok(1);
    }
    catalog.core_id = Some(core_id);
    let id = catalog
        .save_core_machine(&machine, setup_error.as_deref())
        .map_err(std::io::Error::other)?;
    store_catalog(&catalog)?;
    match prepared {
        Ok(metadata) => {
            if let Some(metadata) = metadata {
                crate::client::endpoint::SshMetadataCache::new(id.as_str(), target, session)?
                    .store(&metadata);
            }
            println!(
                "Saved SSH machine {id} as herdr-core machine {}. Remote server is ready.",
                machine.name
            );
            println!("Open Herdr clients connect automatically.");
            Ok(0)
        }
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!(
                "herdr-core keeps machine {}; herdr saved it disabled as {id}. Run `herdr machine reconnect {id}` to set it up.",
                machine.name
            );
            crate::remote::print_saved_ssh_error_hint(&error, target);
            Ok(1)
        }
    }
}

/// The machine `hc machine add` created: new since `before`, by name when one was given.
fn find_added(
    before: &[CoreMachine],
    after: &[CoreMachine],
    name: Option<&str>,
    target: &str,
) -> Option<CoreMachine> {
    let mut fresh = after
        .iter()
        .filter(|machine| !before.iter().any(|old| old.id == machine.id));
    let found = match name {
        Some(name) => fresh.find(|machine| machine.name == name),
        None => fresh.find(|machine| machine.target == target),
    };
    found
        .or_else(|| {
            let name = name?;
            after.iter().find(|machine| machine.name == name)
        })
        .cloned()
}

fn select_remote_session(sessions: &[String], target: &str) -> std::io::Result<String> {
    match sessions {
        [] => return Ok(crate::session::DEFAULT_SESSION_NAME.to_owned()),
        [session] => return Ok(session.clone()),
        _ => {}
    }

    let _raw_mode = RawModeGuard::enable()?;
    let mut output = std::io::stderr();
    let mut selected = 0;
    render_remote_session_picker(&mut output, target, sessions, selected, false)?;
    loop {
        let Event::Key(key) = crossterm::event::read()? else {
            continue;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        match key.code {
            KeyCode::Up => selected = selected.checked_sub(1).unwrap_or(sessions.len() - 1),
            KeyCode::Down => selected = (selected + 1) % sessions.len(),
            KeyCode::Enter => return Ok(sessions[selected].clone()),
            KeyCode::Esc => break,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
            _ => continue,
        }
        render_remote_session_picker(&mut output, target, sessions, selected, true)?;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "remote session selection cancelled",
    ))
}

struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

fn render_remote_session_picker(
    output: &mut impl std::io::Write,
    target: &str,
    sessions: &[String],
    selected: usize,
    redraw: bool,
) -> std::io::Result<()> {
    if redraw {
        execute!(output, cursor::MoveUp((sessions.len() + 2) as u16))?;
    }
    execute!(output, terminal::Clear(terminal::ClearType::CurrentLine))?;
    write!(output, "Running sessions on {target}:\r\n")?;
    for (index, session) in sessions.iter().enumerate() {
        execute!(output, terminal::Clear(terminal::ClearType::CurrentLine))?;
        if index == selected {
            execute!(output, SetAttribute(Attribute::Bold))?;
            write!(output, "> {session}")?;
            execute!(output, SetAttribute(Attribute::Reset))?;
            write!(output, "\r\n")?;
        } else {
            write!(output, "  {session}\r\n")?;
        }
    }
    execute!(output, terminal::Clear(terminal::ClearType::CurrentLine))?;
    write!(output, "↑/↓ select · Enter confirm · Esc cancel\r\n")?;
    output.flush()
}

fn rename(args: &[String]) -> std::io::Result<i32> {
    let args = super::expand_equals_args(args, &["--label"]);
    let [raw_id, flag, label] = args.as_slice() else {
        eprintln!("usage: herdr machine rename <profile-id> --label <label>");
        return Ok(2);
    };
    if flag != "--label" {
        eprintln!("usage: herdr machine rename <profile-id> --label <label>");
        return Ok(2);
    }
    let id = match ProfileId::parse(raw_id.clone()) {
        Ok(id) => id,
        Err(error) => {
            eprintln!("error: {error}");
            return Ok(2);
        }
    };
    let mut catalog = load_catalog()?;
    #[cfg(unix)]
    if let Some(link) = catalog
        .ssh
        .iter()
        .find(|profile| profile.id == id)
        .and_then(|profile| profile.core.clone())
    {
        match backend() {
            Backend::Pty => {}
            Backend::Core(access) => return rename_core(&access, catalog, &id, &link, label),
            Backend::CoreDown(error) => {
                eprintln!(
                    "error: herdr-core is unavailable ({error}); the machine was not renamed"
                );
                return Ok(1);
            }
        }
    }
    match catalog.rename_ssh(&id, label) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("machine profile {id} was not found");
            return Ok(1);
        }
        Err(error) => {
            eprintln!("error: {error}");
            return Ok(2);
        }
    }
    store_catalog(&catalog)?;
    println!("Renamed SSH machine {id}.");
    Ok(0)
}

/// Renames the core machine; the label follows core's name.
#[cfg(unix)]
fn rename_core(
    access: &crate::core_machines::CoreAccess,
    catalog: EndpointCatalog,
    id: &ProfileId,
    link: &crate::client::endpoint::CoreMachineLink,
    label: &str,
) -> std::io::Result<i32> {
    let Some(name) = crate::core_machines::core_name_from_label(label) else {
        eprintln!("error: '{label}' has no letters or digits to make a herdr-core machine name");
        return Ok(2);
    };
    if let Err(error) = core_view(access, &catalog) {
        eprintln!("error: {error}; the machine was not renamed");
        return Ok(1);
    }
    let reply = match access.call(
        "machine.rename",
        serde_json::json!({"machine": link.name, "new_name": name}),
    ) {
        Ok(reply) => reply,
        Err(error) => {
            eprintln!("error: herdr-core could not rename {}: {error}", link.name);
            return Ok(1);
        }
    };
    let machine: CoreMachine = serde_json::from_value(reply).map_err(std::io::Error::other)?;
    let mut catalog = load_catalog()?;
    catalog.observe_core_machine(id, &machine);
    store_catalog(&catalog)?;
    println!("Renamed SSH machine {id} to {}.", machine.name);
    Ok(0)
}

fn remove(args: &[String]) -> std::io::Result<i32> {
    let usage = "usage: herdr machine remove <profile-id> [--herdr-only]";
    let (args, herdr_only) = match args {
        [id, flag] | [flag, id] if flag == "--herdr-only" => (std::slice::from_ref(id), true),
        _ => (args, false),
    };
    let Some(id) = one_profile_id(args, usage)? else {
        return Ok(2);
    };
    let mut catalog = load_catalog()?;
    let Some(profile) = catalog.ssh.iter().find(|profile| profile.id == id).cloned() else {
        eprintln!("machine profile {id} was not found");
        return Ok(1);
    };
    #[cfg(unix)]
    if let Some(link) = &profile.core {
        match backend() {
            Backend::Pty => {}
            Backend::Core(access) => {
                if let Err(error) = core_view(&access, &catalog) {
                    eprintln!("error: {error}; the machine was not removed");
                    return Ok(1);
                }
                if herdr_only {
                    return forget_herdr_setup(catalog, &profile);
                }
                if let Err(error) =
                    access.call("machine.rm", serde_json::json!({"machine": link.name}))
                {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        eprintln!("error: herdr-core could not remove {}: {error}", link.name);
                        return Ok(1);
                    }
                }
                catalog = load_catalog()?;
            }
            Backend::CoreDown(error) => {
                eprintln!(
                    "error: herdr-core is unavailable ({error}); the machine was not removed"
                );
                return Ok(1);
            }
        }
    }
    let previous_selection = catalog.selected_profile.clone();
    let metadata_cache = crate::client::endpoint::SshMetadataCache::new(
        id.as_str(),
        &profile.target,
        &profile.session,
    )?;
    if !catalog.remove_ssh(&id) {
        eprintln!("machine profile {id} was not found");
        return Ok(1);
    }
    store_catalog(&catalog)?;
    metadata_cache.invalidate();
    if catalog.selected_profile != previous_selection {
        catalog.store_selection().map_err(std::io::Error::other)?;
    }
    println!("Removed SSH machine {id}.");
    Ok(0)
}

/// `remove --herdr-only` on a core machine: it stays in core and shows as not set up.
#[cfg(unix)]
fn forget_herdr_setup(
    mut catalog: EndpointCatalog,
    profile: &SavedSshEndpoint,
) -> std::io::Result<i32> {
    let previous_selection = catalog.selected_profile.clone();
    catalog.forget_setup(&profile.id);
    store_catalog(&catalog)?;
    crate::client::endpoint::SshMetadataCache::new(
        profile.id.as_str(),
        &profile.target,
        &profile.session,
    )?
    .invalidate();
    if catalog.selected_profile != previous_selection {
        catalog.store_selection().map_err(std::io::Error::other)?;
    }
    println!(
        "Removed herdr's setup of {}. herdr-core keeps the machine; herdr lists it as not set up.",
        profile.id
    );
    Ok(0)
}

fn set_enabled(args: &[String], enabled: bool) -> std::io::Result<i32> {
    let action = if enabled { "enable" } else { "disable" };
    let usage = format!("usage: herdr machine {action} <profile-id>");
    let Some(id) = one_profile_id(args, &usage)? else {
        return Ok(2);
    };
    let mut catalog = load_catalog()?;
    let previous_selection = catalog.selected_profile.clone();
    if enabled
        && catalog
            .ssh
            .iter()
            .any(|profile| profile.id == id && profile.needs_setup)
    {
        eprintln!("machine {id} is not set up for herdr yet; run `herdr machine reconnect {id}`");
        return Ok(1);
    }
    if !catalog.set_enabled(&id, enabled) {
        eprintln!("machine profile {id} was not found");
        return Ok(1);
    }
    store_catalog(&catalog)?;
    if catalog.selected_profile != previous_selection {
        catalog.store_selection().map_err(std::io::Error::other)?;
    }
    println!(
        "{} SSH machine {id}.",
        if enabled { "Enabled" } else { "Disabled" }
    );
    Ok(0)
}

fn one_profile_id(args: &[String], usage: &str) -> std::io::Result<Option<ProfileId>> {
    let [raw] = args else {
        eprintln!("{usage}");
        return Ok(None);
    };
    match ProfileId::parse(raw.clone()) {
        Ok(id) => Ok(Some(id)),
        Err(error) => {
            eprintln!("error: {error}");
            Ok(None)
        }
    }
}

fn load_catalog() -> std::io::Result<EndpointCatalog> {
    EndpointCatalog::load().map_err(std::io::Error::other)
}

fn store_catalog(catalog: &EndpointCatalog) -> std::io::Result<()> {
    catalog.store_profiles().map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_parser_preserves_values_across_argument_orders() {
        for (args, session) in [
            (vec!["--label", "coder", "workstation.coder"], None),
            (vec!["workstation.coder", "--label", "coder"], None),
            (
                vec![
                    "--remote-session",
                    "agents",
                    "workstation.coder",
                    "--label",
                    "coder",
                ],
                Some("agents"),
            ),
            (
                vec![
                    "--label=coder",
                    "--remote-session=agents",
                    "workstation.coder",
                ],
                Some("agents"),
            ),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(
                parse_add_args(&args).unwrap(),
                AddArgs {
                    target: "workstation.coder".into(),
                    label: Some("coder".into()),
                    session: session.map(str::to_owned),
                },
                "{args:?}"
            );
        }
    }

    #[test]
    fn add_parser_leaves_label_unset_without_flag() {
        let parsed = parse_add_args(&["workstation.coder".to_owned()]).unwrap();
        assert_eq!(parsed.label, None);
        assert_eq!(parsed.session, None);
    }

    #[test]
    fn default_label_uses_ssh_host_and_non_default_session() {
        for (target, session, label) in [
            ("workbox", "default", "workbox"),
            ("dev@workbox", "default", "workbox"),
            ("workbox", "agents", "workbox/agents"),
            ("ssh://workbox", "default", "workbox"),
            ("ssh://dev@workbox:2222", "default", "workbox"),
            ("ssh://dev@[::1]:2222", "agents", "::1/agents"),
            ("ssh://dev@workbox/", "default", "workbox"),
            ("ssh://dev@workbox:2222/", "agents", "workbox/agents"),
        ] {
            assert_eq!(default_label(target, session), label, "{target} {session}");
        }
    }

    #[test]
    fn default_label_must_be_unique_and_fit() {
        let mut catalog = EndpointCatalog::default();
        catalog.add_ssh("workbox", "workbox", "default").unwrap();

        assert!(check_default_label(&catalog, "workbox/agents").is_ok());
        let duplicate = check_default_label(&catalog, "workbox").unwrap_err();
        assert!(duplicate.contains("--label"), "{duplicate}");
        let long = check_default_label(&catalog, &"h".repeat(MAX_LABEL_BYTES + 1)).unwrap_err();
        assert!(long.contains("--label"), "{long}");
    }

    #[test]
    fn add_parser_rejects_incomplete_duplicate_and_extra_arguments() {
        for args in [
            vec![],
            vec!["--label", "coder"],
            vec!["workstation.coder", "--label"],
            vec!["workstation.coder", "--label", "coder", "--remote-session"],
            vec!["--label", "coder", "--label", "other", "workstation.coder"],
            vec![
                "workstation.coder",
                "--label",
                "coder",
                "--remote-session",
                "a",
                "--remote-session",
                "b",
            ],
            vec!["--label", "coder", "workstation.coder", "other-host"],
            vec!["--unknown", "workstation.coder", "--label", "coder"],
            vec!["--label", "--remote-session", "agents", "workstation.coder"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(parse_add_args(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn profile_id_parser_rejects_target_text() {
        assert!(one_profile_id(&["build.example".into()], "usage")
            .unwrap()
            .is_none());
    }

    #[test]
    fn list_rows_do_not_have_credential_fields() {
        let mut catalog = EndpointCatalog::default();
        catalog.add_ssh("Build", "dev@build", "agents").unwrap();
        let encoded =
            serde_json::to_string(&MachineListRow::from_profile(&catalog, &catalog.ssh[0]))
                .unwrap();
        assert!(!encoded.contains("password"));
        assert!(!encoded.contains("key"));
    }

    fn core_machine(id: &str, name: &str, target: &str) -> CoreMachine {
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

    #[test]
    fn the_list_joins_core_with_the_overlay_and_marks_what_herdr_cannot_use() {
        let mut catalog = EndpointCatalog::default();
        let ready = core_machine("m1", "box", "can@box");
        let ready_id = catalog.save_core_machine(&ready, None).unwrap();
        let failed = core_machine("m2", "lab", "lab");
        catalog
            .save_core_machine(&failed, Some("no herdr there"))
            .unwrap();
        catalog.add_ssh("Old", "old", "default").unwrap();
        catalog.ssh[2].core_unlinked = Some("cannot reach old".into());
        let mut via = core_machine("m3", "wsl", "wsl.exe -d Ubuntu -e sh -c");
        via.via = true;
        let mut added_elsewhere = core_machine("m4", "app-box", "app@box");
        added_elsewhere.state = Some("needs_login".into());
        added_elsewhere.why = Some("ssh asked for a code".into());

        let rows = join_rows(&catalog, &[ready, failed, via, added_elsewhere]);
        let summary = rows
            .iter()
            .map(|row| (row.label.as_str(), row.herdr, row.id.is_some(), row.enabled))
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                ("box", None, true, true),
                ("lab", Some(NOT_SET_UP), true, false),
                ("wsl", Some(CORE_ONLY), false, false),
                ("app-box", Some(NOT_SET_UP), false, false),
                ("Old", Some(NOT_IN_CORE), true, true),
            ]
        );
        assert_eq!(rows[0].id.as_deref(), Some(ready_id.as_str()));
        assert_eq!(rows[1].note.as_deref(), Some("no herdr there"));
        assert!(rows[2].via);
        assert_eq!(rows[3].state.as_deref(), Some("needs_login"));
        assert_eq!(rows[3].note.as_deref(), Some("ssh asked for a code"));
        assert_eq!(rows[4].note.as_deref(), Some("cannot reach old"));
    }

    #[test]
    fn the_cached_list_keeps_markers_from_the_saved_file() {
        let mut catalog = EndpointCatalog::default();
        let mut machine = core_machine("m1", "box", "can@box");
        machine.state = Some("unreachable".into());
        catalog
            .save_core_machine(&machine, Some("setup failed"))
            .unwrap();
        catalog.add_ssh("Plain", "plain", "default").unwrap();
        let rows = catalog
            .ssh
            .iter()
            .map(|profile| MachineListRow::cached(&catalog, profile))
            .collect::<Vec<_>>();
        assert_eq!(rows[0].herdr, Some(NOT_SET_UP));
        assert_eq!(rows[0].state.as_deref(), Some("unreachable"));
        assert_eq!(rows[0].note.as_deref(), Some("setup failed"));
        assert_eq!(rows[1].herdr, Some(NOT_IN_CORE));
    }

    #[test]
    fn the_added_machine_is_the_new_one_with_the_given_name_or_target() {
        let old = core_machine("m1", "box", "can@box");
        let new = core_machine("m2", "box-2", "can@box");
        let after = [old.clone(), new.clone()];
        assert_eq!(
            find_added(std::slice::from_ref(&old), &after, Some("box-2"), "can@box"),
            Some(new.clone())
        );
        assert_eq!(
            find_added(std::slice::from_ref(&old), &after, None, "can@box"),
            Some(new)
        );
        assert_eq!(find_added(&after, &after, None, "can@box"), None);
    }
}
