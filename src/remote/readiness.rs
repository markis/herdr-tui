//! What this fork requires of a remote herdr before it attaches, as pure decisions.

/// Mirrors `core_backend::BACKEND_ENV_VAR`; this module also builds commands on non-Unix clients.
pub(crate) const CORE_BACKEND_ENV: &str = "HERDR_CORE_BACKEND";
pub(crate) const SHARE_LAYOUT_ENV: &str = "HERDR_SHARE_LAYOUT";
pub(crate) const CORE_SESSION_ENV: &str = "HERDR_CORE_SESSION";
pub(crate) const CORE_REQUIRED_ENV: &str = "HERDR_CORE_REQUIRED";

/// Where this fork installs and first looks for itself on a remote, relative to `$HOME`.
/// Off PATH on purpose: it never shadows or replaces an upstream `herdr` there.
pub(crate) const FORK_INSTALL_SUFFIX: &str = ".local/share/herdr-tui/bin/herdr";

/// How a remote server must run for herdr-app to see the same layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerExpectation {
    pub(crate) core: bool,
    pub(crate) shared_layout: bool,
    pub(crate) core_session: Option<String>,
}

impl ServerExpectation {
    /// A remote machine's server: core, sharing, and the hc session named like the herdr session
    /// without the debug `-dev` suffix, because herdr-app reads that session.
    pub(crate) fn for_remote_session(session: &str) -> Self {
        Self {
            core: true,
            shared_layout: true,
            core_session: Some(session.to_owned()),
        }
    }

    /// What the bridge was asked for through its environment; unset means "not checked".
    pub(crate) fn from_env() -> Self {
        let on = |name: &str| std::env::var_os(name).is_some_and(|value| value == "1");
        Self {
            core: on(CORE_BACKEND_ENV),
            shared_layout: on(SHARE_LAYOUT_ENV),
            core_session: std::env::var_os(CORE_SESSION_ENV)
                .filter(|session| !session.is_empty())
                .and_then(|_| expected_core_session()),
        }
    }

    /// The environment that makes a freshly started server meet this expectation.
    pub(crate) fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = Vec::new();
        if self.core {
            env.push((CORE_BACKEND_ENV, "1".to_owned()));
            env.push((CORE_REQUIRED_ENV, "1".to_owned()));
        }
        if self.shared_layout {
            env.push((SHARE_LAYOUT_ENV, "1".to_owned()));
        }
        if let Some(session) = &self.core_session {
            env.push((CORE_SESSION_ENV, session.clone()));
        }
        env
    }
}

/// The session `HERDR_CORE_SESSION` selects once core's own rules (test isolation) apply.
#[cfg(unix)]
fn expected_core_session() -> Option<String> {
    Some(crate::core_backend::session_from_env())
}

#[cfg(not(unix))]
fn expected_core_session() -> Option<String> {
    std::env::var(CORE_SESSION_ENV).ok()
}

/// What a running server reports about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ObservedServer {
    pub(crate) version: Option<String>,
    pub(crate) fork: Option<String>,
    pub(crate) commit: Option<String>,
    pub(crate) core_backend: Option<bool>,
    pub(crate) backend_kind: Option<String>,
    pub(crate) shared_layout: Option<bool>,
    pub(crate) core_session: Option<String>,
}

impl ObservedServer {
    /// A fork marker, or a `backend` report, which only this fork's servers have ever sent.
    pub(crate) fn is_fork(&self) -> bool {
        match &self.fork {
            Some(fork) => fork == crate::build_info::FORK,
            None => self.backend_kind.is_some(),
        }
    }

    pub(crate) fn runs_on_core(&self) -> bool {
        self.core_backend
            .unwrap_or_else(|| self.backend_kind.as_deref() == Some("core"))
    }

    pub(crate) fn restart_command(&self) -> RestartCommand {
        if self.runs_on_core() {
            RestartCommand::Detach
        } else {
            RestartCommand::Stop
        }
    }
}

/// How to restart a remote server: detach keeps a core server's programs running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartCommand {
    Detach,
    Stop,
}

impl RestartCommand {
    pub(crate) fn args(self) -> [&'static str; 2] {
        match self {
            Self::Detach => ["server", "detach"],
            Self::Stop => ["server", "stop"],
        }
    }
}

/// Whether a client binary's reported build is this fork's.
pub(crate) fn is_fork_build(fork: Option<&str>) -> bool {
    fork == Some(crate::build_info::FORK)
}

/// Whether this fork may attach to a running server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Readiness {
    Ready,
    /// A fork server that has not yet decided its layout sharing; probe it again.
    Starting,
    Mismatch(String),
}

/// Why this fork must not attach to the running server, with what to do; `None` when it may.
/// A server still starting is a problem here; callers that can wait use `running_server_readiness`.
pub(crate) fn running_server_problem(
    expected: &ServerExpectation,
    observed: &ObservedServer,
    session: &str,
    herdr: &str,
) -> Option<String> {
    match running_server_readiness(expected, observed, session, herdr) {
        Readiness::Ready => None,
        Readiness::Starting => Some(format!(
            "the herdr-tui server running session `{session}` is still starting and has not decided on layout sharing; reconnect once it has started"
        )),
        Readiness::Mismatch(problem) => Some(problem),
    }
}

/// `herdr` is how the user runs this fork's binary on that host.
pub(crate) fn running_server_readiness(
    expected: &ServerExpectation,
    observed: &ObservedServer,
    session: &str,
    herdr: &str,
) -> Readiness {
    if sharing_undecided(expected, observed) {
        return Readiness::Starting;
    }
    running_server_mismatch(expected, observed, session, herdr)
        .map_or(Readiness::Ready, Readiness::Mismatch)
}

/// A marked fork build reports sharing once decided, so its absence there means "not yet".
fn sharing_undecided(expected: &ServerExpectation, observed: &ObservedServer) -> bool {
    expected.shared_layout
        && observed.shared_layout.is_none()
        && is_fork_build(observed.fork.as_deref())
        && (!expected.core || observed.runs_on_core())
}

fn running_server_mismatch(
    expected: &ServerExpectation,
    observed: &ObservedServer,
    session: &str,
    herdr: &str,
) -> Option<String> {
    let version = observed.version.as_deref().unwrap_or("unknown");
    if !observed.is_fork() {
        return Some(format!(
            "the herdr server running session `{session}` is not herdr-tui (version {version}, no fork marker); it was left running. Stop it yourself, or use another session name for this machine"
        ));
    }
    let detach = format!("{herdr} --session {session} server detach");
    if expected.core && !observed.runs_on_core() {
        let kind = observed.backend_kind.as_deref().unwrap_or("local PTYs");
        return Some(format!(
            "the herdr-tui server running session `{session}` runs panes on {kind}, not herdr-core, so herdr-app cannot share them; run `{herdr} --session {session} server stop` on that host (this ends its programs) and reconnect"
        ));
    }
    if expected.shared_layout && observed.shared_layout != Some(true) {
        let state = match observed.shared_layout {
            Some(false) => "was started without layout sharing",
            _ => "does not report layout sharing (an older herdr-tui build)",
        };
        return Some(format!(
            "the herdr-tui server running session `{session}` {state}; run `{detach}` on that host (its programs keep running) and reconnect"
        ));
    }
    if let Some(expected_session) = &expected.core_session {
        if observed.core_session.as_deref() != Some(expected_session.as_str()) {
            let actual = observed.core_session.as_deref().unwrap_or("unknown");
            return Some(format!(
                "the herdr-tui server running session `{session}` uses hc session `{actual}`, but herdr-app reads `{expected_session}`; run `{detach}` on that host and reconnect (programs already in `{actual}` stay there)"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fork_core_server() -> ObservedServer {
        ObservedServer {
            version: Some("0.9.5".into()),
            fork: Some("herdr-tui".into()),
            commit: Some("abc".into()),
            core_backend: Some(true),
            backend_kind: Some("core".into()),
            shared_layout: Some(true),
            core_session: Some("default".into()),
        }
    }

    fn problem(observed: &ObservedServer) -> Option<String> {
        running_server_problem(
            &ServerExpectation::for_remote_session("default"),
            observed,
            "default",
            "herdr",
        )
    }

    #[test]
    fn a_matching_fork_server_is_accepted() {
        assert_eq!(problem(&fork_core_server()), None);
    }

    #[test]
    fn an_upstream_server_is_rejected_and_left_running() {
        let upstream = ObservedServer {
            version: Some("0.9.5".into()),
            ..Default::default()
        };
        let message = problem(&upstream).unwrap();
        assert!(message.contains("not herdr-tui"), "{message}");
        assert!(message.contains("left running"), "{message}");
        let other_fork = ObservedServer {
            fork: Some("someone-else".into()),
            ..fork_core_server()
        };
        assert!(problem(&other_fork).unwrap().contains("not herdr-tui"));
    }

    #[test]
    fn a_fork_server_older_than_the_marker_is_known_by_its_backend_report() {
        let older = ObservedServer {
            fork: None,
            commit: None,
            core_backend: None,
            shared_layout: None,
            ..fork_core_server()
        };
        assert!(older.is_fork());
        let message = problem(&older).unwrap();
        assert!(message.contains("older herdr-tui build"), "{message}");
        assert!(message.contains("server detach"), "{message}");
    }

    #[test]
    fn mismatched_backend_sharing_or_core_session_is_reported_with_the_fix() {
        let pty = ObservedServer {
            core_backend: Some(false),
            backend_kind: Some("pty".into()),
            ..fork_core_server()
        };
        let message = problem(&pty).unwrap();
        assert!(message.contains("runs panes on pty"), "{message}");
        assert!(message.contains("server stop"), "{message}");

        let unshared = ObservedServer {
            shared_layout: Some(false),
            ..fork_core_server()
        };
        let message = problem(&unshared).unwrap();
        assert!(message.contains("without layout sharing"), "{message}");
        assert!(
            message.contains("herdr --session default server detach"),
            "{message}"
        );

        let dev_session = ObservedServer {
            core_session: Some("default-dev".into()),
            ..fork_core_server()
        };
        let message = problem(&dev_session).unwrap();
        assert!(message.contains("hc session `default-dev`"), "{message}");
        assert!(message.contains("reads `default`"), "{message}");
    }

    #[test]
    fn an_undecided_fork_server_is_starting_until_it_decides_on_sharing() {
        let readiness = |shared_layout| {
            running_server_readiness(
                &ServerExpectation::for_remote_session("default"),
                &ObservedServer {
                    shared_layout,
                    ..fork_core_server()
                },
                "default",
                "herdr",
            )
        };
        assert_eq!(readiness(None), Readiness::Starting);
        let Readiness::Mismatch(message) = readiness(Some(false)) else {
            panic!("decided-off sharing must be a mismatch");
        };
        assert!(message.contains("without layout sharing"), "{message}");
        assert_eq!(readiness(Some(true)), Readiness::Ready);

        let pty = ObservedServer {
            core_backend: Some(false),
            backend_kind: Some("pty".into()),
            shared_layout: None,
            ..fork_core_server()
        };
        assert!(problem(&pty).unwrap().contains("runs panes on pty"));
        let message = problem(&ObservedServer {
            shared_layout: None,
            ..fork_core_server()
        })
        .unwrap();
        assert!(message.contains("still starting"), "{message}");
    }

    #[test]
    fn only_requested_properties_are_checked() {
        let pty = ObservedServer {
            core_backend: Some(false),
            backend_kind: Some("pty".into()),
            shared_layout: Some(false),
            core_session: None,
            ..fork_core_server()
        };
        let nothing = ServerExpectation {
            core: false,
            shared_layout: false,
            core_session: None,
        };
        assert_eq!(running_server_problem(&nothing, &pty, "s", "herdr"), None);
    }

    #[test]
    fn a_core_server_restarts_with_detach_and_any_other_with_stop() {
        assert_eq!(fork_core_server().restart_command(), RestartCommand::Detach);
        assert_eq!(
            fork_core_server().restart_command().args(),
            ["server", "detach"]
        );
        let pty = ObservedServer {
            core_backend: Some(false),
            backend_kind: Some("pty".into()),
            ..fork_core_server()
        };
        assert_eq!(pty.restart_command(), RestartCommand::Stop);
        let older_core = ObservedServer {
            core_backend: None,
            ..fork_core_server()
        };
        assert_eq!(older_core.restart_command(), RestartCommand::Detach);
        assert_eq!(
            ObservedServer::default().restart_command(),
            RestartCommand::Stop
        );
    }

    #[test]
    fn the_remote_start_environment_forces_core_sharing_and_the_session() {
        let env = ServerExpectation::for_remote_session("work").env();
        assert_eq!(
            env,
            vec![
                (CORE_BACKEND_ENV, "1".to_owned()),
                (CORE_REQUIRED_ENV, "1".to_owned()),
                (SHARE_LAYOUT_ENV, "1".to_owned()),
                (CORE_SESSION_ENV, "work".to_owned()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn environment_names_match_the_core_backend() {
        assert_eq!(CORE_BACKEND_ENV, crate::core_backend::BACKEND_ENV_VAR);
        assert_eq!(SHARE_LAYOUT_ENV, crate::core_backend::SHARE_LAYOUT_ENV_VAR);
        assert_eq!(CORE_SESSION_ENV, crate::core_backend::SESSION_ENV_VAR);
        assert_eq!(CORE_REQUIRED_ENV, crate::core_backend::REQUIRED_ENV_VAR);
    }

    #[test]
    fn only_the_fork_marker_makes_a_fork_build() {
        assert!(is_fork_build(Some("herdr-tui")));
        assert!(!is_fork_build(Some("herdr")));
        assert!(!is_fork_build(None));
    }
}
