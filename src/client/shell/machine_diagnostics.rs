use super::*;
use crate::core_machines::CoreMachineState;
use crate::raw_input::RawInputEvent;
use crossterm::event::{MouseButton, MouseEventKind};

/// herdr-core's view of a saved machine, as the local server last wrote it to the catalog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CoreMachineFacts {
    pub(crate) name: Option<String>,
    pub(crate) state: Option<CoreMachineState>,
    pub(crate) why: Option<String>,
    pub(crate) needs_setup: bool,
}

impl CoreMachineFacts {
    pub(crate) fn of(profile: &crate::client::endpoint::SavedSshEndpoint) -> Self {
        Self {
            name: profile.core.as_ref().map(|link| link.name.clone()),
            state: profile.core_machine_state(),
            why: profile
                .core_why
                .clone()
                .or_else(|| profile.setup_error.clone()),
            needs_setup: profile.needs_setup,
        }
    }
}

/// The sidebar badge core's state gives a machine, when it says more than the bridge status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CoreMachineSignal {
    pub(super) text: &'static str,
    /// Drawn as an error rather than as a muted note.
    pub(super) attention: bool,
}

pub(super) fn core_machine_signal(
    facts: &CoreMachineFacts,
    status: ClientEndpointStatus,
) -> Option<CoreMachineSignal> {
    let signal = |text, attention| Some(CoreMachineSignal { text, attention });
    if facts.needs_setup {
        return signal("· not set up", false);
    }
    match facts.state? {
        CoreMachineState::NeedsLogin => signal("! auth", true),
        CoreMachineState::NeedsUpdate => signal("! update", true),
        CoreMachineState::Blocked => signal("! blocked", true),
        // The bridge is a separate SSH session; only its failure makes core's reason the news.
        CoreMachineState::Unreachable if status != ClientEndpointStatus::Online => {
            signal("! unreachable", true)
        }
        CoreMachineState::Unreachable
        | CoreMachineState::Connecting
        | CoreMachineState::Connected
        | CoreMachineState::InboundOnly
        | CoreMachineState::Unknown => None,
    }
}

/// The command a diagnostic suggests, from herdr's own error or else core's state.
fn diagnostic_command(
    profile_id: &impl std::fmt::Display,
    herdr_error: Option<&str>,
    facts: &CoreMachineFacts,
) -> String {
    let needs_login = match herdr_error {
        Some(error) => crate::remote::ssh_error_requires_authentication(error),
        None => facts.state == Some(CoreMachineState::NeedsLogin) || facts.needs_setup,
    };
    if needs_login {
        format!("herdr machine reconnect {profile_id}")
    } else {
        format!("herdr machine status {profile_id}")
    }
}

/// Body text for a machine whose only problem is the one core reports.
fn core_diagnostic(facts: &CoreMachineFacts) -> Option<String> {
    if facts.needs_setup {
        return Some(match &facts.why {
            Some(why) => format!("herdr is not set up on this machine: {why}"),
            None => "herdr is not set up on this machine yet".into(),
        });
    }
    let state = match facts.state? {
        CoreMachineState::NeedsLogin => "needs a login",
        CoreMachineState::NeedsUpdate => "needs an hc update",
        CoreMachineState::Blocked => "is blocked",
        CoreMachineState::Unreachable => "cannot be reached",
        _ => return None,
    };
    Some(match &facts.why {
        Some(why) => format!("herdr-core: this machine {state}: {why}"),
        None => format!("herdr-core: this machine {state}"),
    })
}

#[derive(Default)]
pub(super) struct MachineDiagnostics {
    errors: HashMap<ClientEndpointId, String>,
    hover: Option<ClientEndpointId>,
    /// Retries the client loop has not yet handed to the endpoint supervisors.
    retry_requests: Vec<ClientEndpointId>,
    /// Requested retries whose failure should reopen the fresh diagnostic.
    retry_reports: HashSet<ClientEndpointId>,
}

impl MachineDiagnostics {
    pub(super) fn required_for(&self, endpoint: &ClientShellEndpoint) -> bool {
        self.errors
            .get(&endpoint.endpoint_id)
            .is_some_and(|message| crate::remote::ssh_error_requires_authentication(message))
            || endpoint.core_machine.state == Some(CoreMachineState::NeedsLogin)
    }

    pub(super) fn badge_style(
        &self,
        endpoint: &ClientShellEndpoint,
        palette: &Palette,
        style: Style,
    ) -> Style {
        if self.hover.as_ref() == Some(&endpoint.endpoint_id) && machine_retryable(endpoint) {
            style
                .bg(palette.active_row_bg)
                .add_modifier(Modifier::REVERSED)
        } else {
            style
        }
    }
}

/// Saved machines wait out a reconnect backoff whenever they are not online or disabled.
fn machine_retryable(endpoint: &ClientShellEndpoint) -> bool {
    !endpoint.endpoint_id.is_local()
        && matches!(
            endpoint.status,
            ClientEndpointStatus::Connecting
                | ClientEndpointStatus::Reconnecting
                | ClientEndpointStatus::Attention
        )
}

fn machine_diagnostic_code(profile_id: &impl std::fmt::Display) -> String {
    format!("machine-diagnostic:{profile_id}")
}

impl ClientShellState {
    pub(crate) fn receive_machine_unavailable(
        &mut self,
        id: &ClientEndpointId,
        message: String,
    ) -> bool {
        self.push_endpoint_notice(
            ClientEndpointNoticeKind::Unavailable,
            format!("machine-unavailable:{}:{message}", id.storage_key()),
            "Endpoint unavailable",
            message,
        )
    }

    pub(crate) fn set_machine_diagnostic(&mut self, id: &ClientEndpointId, message: String) {
        if !id.is_local() {
            self.machine_diagnostics.errors.insert(
                id.clone(),
                message
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .take(4096)
                    .collect(),
            );
        }
    }

    pub(super) fn clear_machine_diagnostic(&mut self, id: &ClientEndpointId) {
        self.machine_diagnostics.errors.remove(id);
        self.machine_diagnostics.retry_reports.remove(id);
    }

    /// Asks for an immediate connection attempt instead of waiting out the backoff.
    /// Returns false when the machine has no pending reconnect to bring forward.
    pub(super) fn retry_machine(&mut self, id: &ClientEndpointId) -> bool {
        let ClientEndpointId::Ssh(profile_id) = id else {
            return false;
        };
        if !self
            .endpoints
            .iter()
            .any(|endpoint| &endpoint.endpoint_id == id && machine_retryable(endpoint))
        {
            return false;
        }
        // Clear the selected machine's diagnostic or active disconnect notice.
        let code = machine_diagnostic_code(profile_id);
        let unavailable = format!("machine-unavailable:{}:", id.storage_key());
        if self.visible_endpoint_notice.as_ref().is_some_and(|notice| {
            notice.key.code == code || notice.key.code.starts_with(&unavailable)
        }) {
            self.visible_endpoint_notice = None;
        }
        if !self.machine_diagnostics.retry_requests.contains(id) {
            self.machine_diagnostics.retry_requests.push(id.clone());
        }
        self.machine_diagnostics.retry_reports.insert(id.clone());
        self.set_endpoint_status(id, ClientEndpointStatus::Connecting);
        true
    }

    pub(crate) fn take_machine_retries(&mut self) -> Vec<ClientEndpointId> {
        std::mem::take(&mut self.machine_diagnostics.retry_requests)
    }

    /// Reports a failed connection attempt when the user asked for it.
    pub(crate) fn report_machine_retry(&mut self, id: &ClientEndpointId) -> bool {
        let requested = self.machine_diagnostics.retry_reports.remove(id);
        if requested {
            self.show_machine_diagnostic(id);
        }
        requested
    }

    pub(super) fn handle_machine_badge_event(
        &mut self,
        event: &RawInputEvent,
        outcome: &mut ClientShellInput,
    ) -> bool {
        let RawInputEvent::Mouse(mouse) = event else {
            return false;
        };
        if self.overlay.is_some()
            || self.popup_pending
            || self.hits.popup.is_some()
            || contains(self.hits.notification_toast, (mouse.column, mouse.row))
        {
            return false;
        }
        let hit = self
            .hits
            .machines
            .iter()
            .find(|hit| contains(hit.status_badge, (mouse.column, mouse.row)))
            .filter(|hit| {
                self.endpoints.iter().any(|endpoint| {
                    endpoint.endpoint_id == hit.endpoint_id && machine_retryable(endpoint)
                })
            })
            .map(|hit| hit.endpoint_id.clone());
        if mouse.kind == MouseEventKind::Moved {
            if self.machine_diagnostics.hover != hit {
                self.machine_diagnostics.hover = hit;
                outcome.repaint = true;
            }
            return false;
        }
        let Some(id) = hit else {
            return false;
        };
        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
            return true;
        }
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        outcome.repaint |= self.retry_machine(&id);
        true
    }

    fn show_machine_diagnostic(&mut self, id: &ClientEndpointId) {
        let ClientEndpointId::Ssh(profile_id) = id else {
            return;
        };
        let facts = self
            .endpoints
            .iter()
            .find(|endpoint| &endpoint.endpoint_id == id)
            .map(|endpoint| endpoint.core_machine.clone())
            .unwrap_or_default();
        let herdr_error = self.machine_diagnostics.errors.get(id).cloned();
        let command = diagnostic_command(profile_id, herdr_error.as_deref(), &facts);
        let Some(error) = herdr_error.or_else(|| core_diagnostic(&facts)) else {
            return;
        };
        let code = machine_diagnostic_code(profile_id);
        // A requested retry can report its diagnostic, but must not replace another notice.
        if self
            .visible_endpoint_notice
            .as_ref()
            .is_some_and(|notice| notice.key.code != code)
        {
            return;
        }
        self.visible_endpoint_notice = Some(ClientVisibleEndpointNotice {
            key: ClientEndpointNoticeKey {
                boot_id: "machine".into(),
                kind: ClientEndpointNoticeKind::Unavailable,
                code,
            },
            title: format!("{}: {command}", self.endpoint_label(id)),
            body: error,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(15),
        });
    }
}

#[cfg(test)]
mod core_state_tests {
    use super::*;

    fn facts(state: Option<CoreMachineState>, needs_setup: bool) -> CoreMachineFacts {
        CoreMachineFacts {
            name: Some("box".into()),
            state,
            why: Some("ssh said no".into()),
            needs_setup,
        }
    }

    #[test]
    fn every_core_state_maps_to_a_badge_or_to_the_bridge_status() {
        use ClientEndpointStatus::{Online, Reconnecting};
        let text = |state, status| {
            core_machine_signal(&facts(Some(state), false), status).map(|signal| signal.text)
        };
        for status in [Online, Reconnecting] {
            assert_eq!(text(CoreMachineState::NeedsLogin, status), Some("! auth"));
            assert_eq!(
                text(CoreMachineState::NeedsUpdate, status),
                Some("! update")
            );
            assert_eq!(text(CoreMachineState::Blocked, status), Some("! blocked"));
            assert_eq!(text(CoreMachineState::Connecting, status), None);
            assert_eq!(text(CoreMachineState::Connected, status), None);
            assert_eq!(text(CoreMachineState::InboundOnly, status), None);
            assert_eq!(text(CoreMachineState::Unknown, status), None);
        }
        assert_eq!(text(CoreMachineState::Unreachable, Online), None);
        assert_eq!(
            text(CoreMachineState::Unreachable, Reconnecting),
            Some("! unreachable")
        );
        assert_eq!(core_machine_signal(&facts(None, false), Reconnecting), None);
        let not_set_up =
            core_machine_signal(&facts(Some(CoreMachineState::NeedsLogin), true), Online).unwrap();
        assert_eq!(not_set_up.text, "· not set up");
        assert!(!not_set_up.attention);
    }

    #[test]
    fn core_diagnostics_suggest_reconnect_for_a_login_and_status_otherwise() {
        let login = facts(Some(CoreMachineState::NeedsLogin), false);
        assert_eq!(
            diagnostic_command(&"p1", None, &login),
            "herdr machine reconnect p1"
        );
        assert!(core_diagnostic(&login)
            .unwrap()
            .contains("needs a login: ssh said no"));
        let update = facts(Some(CoreMachineState::NeedsUpdate), false);
        assert_eq!(
            diagnostic_command(&"p1", None, &update),
            "herdr machine status p1"
        );
        assert_eq!(
            core_diagnostic(&facts(Some(CoreMachineState::Connected), false)),
            None
        );
        assert!(core_diagnostic(&facts(None, true))
            .unwrap()
            .contains("not set up"));
        assert_eq!(
            diagnostic_command(&"p1", Some("Permission denied (publickey)"), &update),
            "herdr machine reconnect p1"
        );
    }
}
