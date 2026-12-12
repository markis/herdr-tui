use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
pub struct PingParams {}

// Kept for the published method shape; the server always rejects the request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerLiveHandoffParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_exe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_protocol: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerSshAgentRegisterParams {
    /// Absolute remote-host agent socket. Registration lasts until this API connection closes.
    pub socket_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerCapabilities {
    pub live_handoff: bool,
    #[serde(default)]
    pub detached_server_daemon: bool,
    /// Stable client-owned endpoint generation supported by this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_protocol_generation: Option<u32>,
    /// Whether this server supports explicit client-shell surface interest.
    #[serde(default)]
    pub surface_interest: bool,
    /// Whether this server supports endpoint health probes.
    #[serde(default)]
    pub health_check: bool,
    /// Supports connection-scoped `server.ssh_agent.register` on the local JSON API.
    #[serde(default)]
    pub ssh_agent_registration: bool,
    /// Which build this server is; absent on upstream herdr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildIdentity>,
    /// Whether pane programs run in herdr-core terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_backend: Option<bool>,
    /// Whether workspaces live in herdr-app's shared layout document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_layout: Option<bool>,
}

/// A build of the herdr-tui fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BuildIdentity {
    /// Always `herdr-tui`.
    pub fork: String,
    /// The git commit it was built from, or `unknown`.
    pub commit: String,
}

/// Where this server runs pane programs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServerBackend {
    /// `pty` (local pseudo-terminals) or `core` (herdr-core terminals).
    pub kind: String,
    /// The herdr-core version from its `hello` reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_version: Option<String>,
    /// The herdr-core session this server's panes run in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_session: Option<String>,
    /// Why the core backend was requested but not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl ServerBackend {
    pub fn pty(warning: Option<String>) -> Self {
        Self {
            kind: "pty".into(),
            core_version: None,
            core_session: None,
            warning,
        }
    }
}
