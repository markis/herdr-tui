//! herdr-core's machine list as herdr sees it: the records `machine.list` returns, and (Unix) a
//! short-lived connection to the core the local herdr server uses, for `herdr machine` commands.

use serde::Deserialize;

/// One machine of core's `machine.list` (`MachineView`) or a `machine.add` reply.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct CoreMachine {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) target: String,
    #[serde(default)]
    pub(crate) via: bool,
    #[serde(default)]
    pub(crate) temporary: bool,
    /// The hc session there; `None` is its default.
    #[serde(default)]
    pub(crate) session: Option<String>,
    #[serde(default)]
    pub(crate) network: bool,
    /// Absent in a `machine.add` reply.
    #[serde(default)]
    pub(crate) state: Option<String>,
    #[serde(default)]
    pub(crate) why: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<String>,
}

impl CoreMachine {
    /// Whether herdr's SSH bridge can reach it: network and `via` machines are core's alone.
    pub(crate) fn bridgeable(&self) -> bool {
        !self.via && !self.network
    }

    /// The herdr session on that machine, which shares the hc session's name.
    pub(crate) fn herdr_session(&self) -> &str {
        self.session
            .as_deref()
            .unwrap_or(crate::session::DEFAULT_SESSION_NAME)
    }
}

/// The `machines` of a `machine.list` reply.
pub(crate) fn parse_machine_list(reply: &serde_json::Value) -> Result<Vec<CoreMachine>, String> {
    let machines = reply
        .get("machines")
        .cloned()
        .ok_or("herdr-core machine.list returned no machines")?;
    serde_json::from_value(machines)
        .map_err(|error| format!("herdr-core machine.list is not understood: {error}"))
}

/// Core's view of its line to a machine (`core:src/remote.rs` `MachineView.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoreMachineState {
    Connecting,
    Connected,
    NeedsLogin,
    NeedsUpdate,
    Unreachable,
    Blocked,
    InboundOnly,
    Unknown,
}

impl CoreMachineState {
    pub(crate) fn parse(value: &str) -> Self {
        match value {
            "connecting" => Self::Connecting,
            "connected" => Self::Connected,
            "needs_login" => Self::NeedsLogin,
            "needs_update" => Self::NeedsUpdate,
            "unreachable" => Self::Unreachable,
            "blocked" => Self::Blocked,
            "inbound_only" => Self::InboundOnly,
            _ => Self::Unknown,
        }
    }
}

/// Turns a label into a valid core machine name: 1-32 of `a-z 0-9 - _ .`, starting with a
/// letter or digit (`core:src/addr.rs` `check_name`). `None` when nothing usable is left.
pub(crate) fn core_name_from_label(label: &str) -> Option<String> {
    let cleaned = label
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>();
    let name = cleaned
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .chars()
        .take(32)
        .collect::<String>();
    let id_shaped = name
        .strip_prefix('t')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
    (!name.is_empty() && !id_shaped).then_some(name)
}

#[cfg(unix)]
pub(crate) use access::CoreAccess;

#[cfg(unix)]
mod access {
    use std::io;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use serde_json::Value;

    use crate::core_client::{ClientOptions, CoreClient};

    // machine.add and machine.connect wait on ssh (core uses ConnectTimeout=10).
    const CALL_TIMEOUT: Duration = Duration::from_secs(60);

    /// The core the local herdr server uses, reached from a CLI process.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct CoreAccess {
        target: crate::core_backend::CoreTarget,
    }

    impl CoreAccess {
        /// The core when the local server runs (or would start) on the core backend; `None` on PTYs.
        /// A running server's own hc session wins over this process's mapping.
        pub(crate) fn for_local_server(
            running_server: Option<&crate::api::schema::ServerBackend>,
            config_enabled: bool,
        ) -> Result<Option<Self>, String> {
            let session = match running_server {
                Some(backend) if backend.kind == "core" => backend.core_session.clone(),
                Some(_) => return Ok(None),
                None if crate::core_backend::requested(config_enabled) => None,
                None => return Ok(None),
            };
            let mut target = crate::core_backend::CoreTarget::from_env()?;
            if let Some(session) = session {
                target.session = session;
            }
            Ok(Some(Self { target }))
        }

        pub(crate) fn session(&self) -> &str {
            &self.target.session
        }

        /// `hc` aimed at this core, for commands that talk to the user's terminal.
        pub(crate) fn hc_command(&self) -> Command {
            let mut command = Command::new(&self.target.bin);
            command.env("HC_SESSION", &self.target.session);
            if let Some(state_home) = &self.target.state_home {
                command.env("XDG_STATE_HOME", state_home);
            }
            command
        }

        /// One JSON-RPC call over a fresh `hc connect`.
        pub(crate) fn call(&self, method: &str, params: Value) -> io::Result<Value> {
            let mut child = self
                .hc_command()
                .args(["connect", "--session", &self.target.session])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "cannot start herdr-core ({}): {error}",
                            self.target.bin.display()
                        ),
                    )
                })?;
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other("hc connect has no stdin or stdout"));
            };
            let result = CoreClient::connect(
                Box::new(stdout),
                Box::new(stdin),
                ClientOptions {
                    call_timeout: CALL_TIMEOUT,
                },
            )
            .and_then(|client| client.call(method, params));
            let _ = child.kill();
            let _ = child.wait();
            result
        }

        /// This core's permanent id.
        pub(crate) fn core_id(&self) -> io::Result<String> {
            let status = self.call("server.status", serde_json::json!({}))?;
            status
                .pointer("/core/id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("herdr-core server.status returned no core id"))
        }

        pub(crate) fn list(&self) -> io::Result<Vec<super::CoreMachine>> {
            let reply = self.call("machine.list", serde_json::json!({}))?;
            super::parse_machine_list(&reply).map_err(io::Error::other)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_become_valid_core_names() {
        for (label, name) in [
            ("workbox", Some("workbox")),
            ("workbox/agents", Some("workbox-agents")),
            ("My Box", Some("my-box")),
            ("-x", Some("x")),
            ("t7", None),
            ("///", None),
            (
                "a-very-long-label-that-goes-past-the-core-limit",
                Some("a-very-long-label-that-goes-past"),
            ),
        ] {
            assert_eq!(core_name_from_label(label).as_deref(), name, "{label}");
        }
    }

    #[test]
    fn a_machine_list_reply_parses_with_fields_herdr_does_not_use() {
        let reply = serde_json::json!({"machines": [{
            "name": "box", "target": "can@box", "via": false, "temporary": false,
            "session": null, "id": "abc", "host": "box.lan", "version": "0.1.23",
            "keeps_running_after_logout": null, "state": "needs_login", "since_ms": 5,
        }]});
        let machines = parse_machine_list(&reply).unwrap();
        assert_eq!(machines[0].herdr_session(), "default");
        assert_eq!(
            machines[0].state.as_deref().map(CoreMachineState::parse),
            Some(CoreMachineState::NeedsLogin)
        );
        assert!(machines[0].bridgeable());
        assert_eq!(
            CoreMachineState::parse("something_new"),
            CoreMachineState::Unknown
        );
    }
}
