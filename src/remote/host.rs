//! Remote-host side of the SSH stdio bridge.

use std::io;
use std::time::Duration;

pub(crate) fn run_remote_client_bridge(args: &[String]) -> io::Result<()> {
    let idle_timeout = match args {
        [] => false,
        [option]
            if option == "--idle-timeout-v1"
                && crate::platform::REMOTE_BRIDGE_IDLE_TIMEOUT_SUPPORTED =>
        {
            true
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported remote client bridge option",
            ))
        }
    };
    ensure_remote_server_running()?;
    #[cfg(unix)]
    let _ssh_agent = super::ssh_agent::Registration::start();

    let socket_path = crate::server::socket_paths::client_socket_path();
    let stream = crate::ipc::connect_local_stream(&socket_path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "failed to connect to remote Herdr client socket {}: {err}",
                socket_path.display()
            ),
        )
    })?;

    crate::platform::forward_remote_bridge_stdio(stream, idle_timeout)
}

const SERVER_START_TIMEOUT: Duration = Duration::from_secs(5);
// A core-backed first start may launch core (30 s call timeout) and restore the shared layout
// before it binds the client socket.
pub(super) const CORE_SERVER_START_TIMEOUT: Duration = Duration::from_secs(60);

fn ensure_remote_server_running() -> io::Result<()> {
    let socket_path = crate::server::socket_paths::client_socket_path();
    let expected = super::readiness::ServerExpectation::from_env();
    if crate::server::autodetect::is_server_listening()? {
        let status = crate::api::read_runtime_status_at(
            &crate::api::socket_path(),
            Duration::from_millis(500),
        )?
        .ok_or_else(|| io::Error::other("remote server status API is unavailable"))?;
        if let Some(problem) = super::readiness::running_server_problem(
            &expected,
            &observed_server(&status),
            &crate::session::active_name()
                .unwrap_or_else(|| crate::session::DEFAULT_SESSION_NAME.to_owned()),
            &current_exe_label(),
        ) {
            return Err(io::Error::other(problem));
        }
        if status
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.endpoint_protocol_generation)
            == Some(crate::protocol::endpoint::ENDPOINT_PROTOCOL_GENERATION)
        {
            return Ok(());
        }
        return Err(io::Error::other(
            "remote herdr server needs one final update before this bridge can attach; rerun `herdr --remote` from an interactive terminal to approve it",
        ));
    }

    if expected.core {
        #[cfg(unix)]
        if crate::core_backend::resolve_core_bin().is_none() {
            return Err(io::Error::other(format!(
                "cannot start the remote herdr server on herdr-core: {}",
                crate::core_backend::core_bin_missing()
            )));
        }
    }
    let timeout = if expected.core {
        CORE_SERVER_START_TIMEOUT
    } else {
        SERVER_START_TIMEOUT
    };
    crate::server::autodetect::spawn_server_and_wait(&socket_path, timeout)
}

fn observed_server(status: &crate::api::RuntimeStatus) -> super::readiness::ObservedServer {
    let capabilities = status.capabilities.as_ref();
    let build = capabilities.and_then(|capabilities| capabilities.build.as_ref());
    super::readiness::ObservedServer {
        version: status.version.clone(),
        fork: build.map(|build| build.fork.clone()),
        commit: build.map(|build| build.commit.clone()),
        core_backend: capabilities.and_then(|capabilities| capabilities.core_backend),
        backend_kind: status.backend.as_ref().map(|backend| backend.kind.clone()),
        shared_layout: capabilities.and_then(|capabilities| capabilities.shared_layout),
        core_session: status
            .backend
            .as_ref()
            .and_then(|backend| backend.core_session.clone()),
    }
}

fn current_exe_label() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "herdr".to_owned())
}
