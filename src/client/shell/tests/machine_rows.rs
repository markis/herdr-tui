//! Machine rows whose state comes from herdr-core: core-only machines herdr cannot attach to,
//! machines herdr has not set up, and core's line states, in every sidebar.

use super::*;
use crate::client::endpoint::{
    ClientEndpointStatus, CoreOnlyMachine, CoreOnlyReach, ProfileId, SavedSshEndpoint,
};
use crossterm::event::{MouseButton, MouseEventKind};

const CORE_ONLY_ID: &str = "ffeeddccbbaa99887766554433221100";
const SAVED_ID: &str = "0123456789abcdef0123456789abcdef";

fn saved(needs_setup: bool, core_state: Option<&str>) -> SavedSshEndpoint {
    let mut profile = SavedSshEndpoint::new("box", "dev@box.example", "default").unwrap();
    profile.id = ProfileId::parse(SAVED_ID).unwrap();
    profile.enabled = !needs_setup;
    profile.needs_setup = needs_setup;
    profile.core_state = core_state.map(str::to_owned);
    profile
}

fn core_only() -> CoreOnlyMachine {
    CoreOnlyMachine {
        id: ProfileId::parse(CORE_ONLY_ID).unwrap(),
        core_id: "m9".into(),
        name: "wsl".into(),
        reach: CoreOnlyReach::Via,
        core_state: Some("connected".into()),
        core_why: None,
    }
}

fn state_with(profile: SavedSshEndpoint, online: bool) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let id = ClientEndpointId::Ssh(profile.id.clone());
    state.set_endpoint_catalog(&[profile]);
    state.set_core_only_machines(&[core_only()]);
    if online {
        state.set_endpoint_status(&id, ClientEndpointStatus::Online);
    }
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state
}

fn text(state: &mut ClientShellState, cols: u16, rows: u16) -> Vec<String> {
    frame_rows(&state.compose(cols, rows).unwrap())
}

fn row_with<'a>(rows: &'a [String], needle: &str) -> &'a str {
    rows.iter()
        .find(|row| row.contains(needle))
        .unwrap_or_else(|| panic!("no row with {needle}: {rows:#?}"))
}

fn click(state: &mut ClientShellState, rect: Rect) -> ClientShellInput {
    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + rect.width.saturating_sub(1).min(3),
        row: rect.y,
        modifiers: KeyModifiers::empty(),
    })])
}

fn machine_rect(state: &ClientShellState, id: &str) -> Rect {
    let id = ClientEndpointId::Ssh(ProfileId::parse(id).unwrap());
    state
        .hits
        .machines
        .iter()
        .find(|hit| hit.endpoint_id == id)
        .map(|hit| hit.rect)
        .expect("machine row")
}

fn no_activation(outcome: &ClientShellInput) -> bool {
    !outcome.actions.iter().any(|action| {
        matches!(
            action,
            ClientShellAction::ActivateEndpoint { .. } | ClientShellAction::Endpoint { .. }
        )
    })
}

#[test]
fn a_core_only_machine_is_listed_with_its_reason_and_never_attached() {
    let mut state = state_with(saved(false, Some("connected")), true);
    let rows = text(&mut state, 106, 30);
    assert!(row_with(&rows, "wsl").contains("· core only"), "{rows:#?}");
    assert!(state.endpoints.len() == 3, "Local, box and wsl");

    let rect = machine_rect(&state, CORE_ONLY_ID);
    let outcome = click(&mut state, rect);
    assert!(no_activation(&outcome));
    let notice = state
        .visible_endpoint_notice
        .as_ref()
        .expect("refusal notice");
    assert_eq!(notice.title, "wsl: herdr machine list");
    assert!(notice.body.contains("--via"), "{}", notice.body);
    assert!(notice.body.contains("herdr-app"), "{}", notice.body);

    // The collapse marker is refused too, so nothing on the row changes silently.
    state.visible_endpoint_notice = None;
    text(&mut state, 106, 30);
    let toggle = state
        .hits
        .machines
        .iter()
        .find(|hit| hit.rect == machine_rect(&state, CORE_ONLY_ID))
        .map(|hit| hit.collapse_toggle)
        .unwrap();
    let outcome = click(&mut state, Rect::new(toggle.x, toggle.y, 1, 1));
    assert!(no_activation(&outcome));
    assert!(state.visible_endpoint_notice.is_some());
    assert!(state.collapsed_endpoints.is_empty());

    // Programmatic activation, as the navigator and mobile switcher use, is refused the same way.
    state.visible_endpoint_notice = None;
    let mut outcome = ClientShellInput::default();
    let id = ClientEndpointId::Ssh(ProfileId::parse(CORE_ONLY_ID).unwrap());
    assert!(!state.activate_endpoint(id.clone(), &mut outcome));
    assert!(no_activation(&outcome));
    assert!(state
        .visible_endpoint_notice
        .as_ref()
        .is_some_and(|notice| notice.title.starts_with("wsl:")));
    assert!(!state.focus_or_activate(
        id,
        ClientEndpointFocusTarget::Workspace("ws_1".into()),
        &mut outcome
    ));
}

#[test]
fn core_only_rows_follow_the_catalog_and_survive_saved_machine_reloads() {
    let mut state = state_with(saved(false, None), true);
    state.set_endpoint_catalog(&[saved(false, None)]);
    assert!(state
        .endpoints
        .iter()
        .any(|endpoint| endpoint.label == "wsl"));
    state.set_core_only_machines(&[]);
    assert_eq!(state.endpoints.len(), 2);
    let mut network = core_only();
    network.reach = CoreOnlyReach::Network;
    network.name = "phone".into();
    state.set_core_only_machines(&[network]);
    let rows = text(&mut state, 106, 30);
    assert!(row_with(&rows, "phone").contains("core only"));
}

#[test]
fn a_connected_machine_herdr_has_not_set_up_reads_not_set_up_and_shows_the_setup_command() {
    let mut state = state_with(saved(true, Some("connected")), false);
    let rows = text(&mut state, 106, 30);
    assert!(
        row_with(&rows, " box").contains("· not set up"),
        "{rows:#?}"
    );

    let rect = machine_rect(&state, SAVED_ID);
    let outcome = click(&mut state, rect);
    assert!(no_activation(&outcome));
    let notice = state.visible_endpoint_notice.as_ref().expect("diagnostic");
    assert_eq!(
        notice.title,
        format!("box: herdr machine reconnect {SAVED_ID}")
    );
    assert!(notice.body.contains("not set up"), "{}", notice.body);
}

/// Core's line state as each sidebar shows it, per the remote design's state table.
#[test]
fn core_states_read_the_same_in_the_expanded_collapsed_and_mobile_sidebars() {
    use ClientEndpointStatus::{Disabled, Online, Reconnecting};
    // (needs_setup, core state, bridge status, expanded badge, collapsed glyph, mobile words)
    let table = [
        (
            true,
            Some("connected"),
            Disabled,
            "· not set up",
            "·",
            "not set up",
        ),
        (
            false,
            Some("needs_login"),
            Reconnecting,
            "! auth",
            "!",
            "auth",
        ),
        (
            false,
            Some("needs_update"),
            Online,
            "! update",
            "!",
            "update",
        ),
        (
            false,
            Some("blocked"),
            Reconnecting,
            "! blocked",
            "!",
            "blocked",
        ),
        (
            false,
            Some("unreachable"),
            Reconnecting,
            "! unreachable",
            "!",
            "unreachable",
        ),
        (false, Some("unreachable"), Online, "●", "●", "online"),
        (false, Some("connected"), Online, "●", "●", "online"),
        (
            false,
            Some("connecting"),
            Reconnecting,
            "◐ reconnecting",
            "◐",
            "reconnecting",
        ),
        (false, Some("inbound_only"), Online, "●", "●", "online"),
        (
            false,
            None,
            Reconnecting,
            "◐ reconnecting",
            "◐",
            "reconnecting",
        ),
    ];
    for (needs_setup, core_state, status, expanded, collapsed, mobile) in table {
        let case = format!("{core_state:?} setup={needs_setup} {status:?}");
        let mut state = state_with(saved(needs_setup, core_state), false);
        let id = ClientEndpointId::Ssh(ProfileId::parse(SAVED_ID).unwrap());
        state.set_endpoint_status(&id, status);

        let rows = text(&mut state, 106, 30);
        let row = row_with(&rows, " box").trim_end_matches(['│', ' ']);
        assert!(row.ends_with(expanded), "{case}: {row:?}");

        state.sidebar_collapsed = true;
        let rows = text(&mut state, 106, 30);
        let rect = machine_rect(&state, SAVED_ID);
        let row: String = rows[usize::from(rect.y)]
            .chars()
            .skip(usize::from(rect.x))
            .take(usize::from(rect.width))
            .collect();
        assert!(row.trim_end().ends_with(collapsed), "{case}: {row:?}");
        state.sidebar_collapsed = false;

        state.mode = ClientShellMode::Navigate;
        let rows = text(&mut state, 44, 40);
        let label = rows
            .iter()
            .position(|row| row.contains(" box"))
            .unwrap_or_else(|| panic!("{case}: {rows:#?}"));
        assert_eq!(rows[label + 1].trim(), mobile, "{case}");
        state.mode = ClientShellMode::Terminal;
    }
}
