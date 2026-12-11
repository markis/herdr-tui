use super::*;
use crate::api::schema::{Method, TerminalPlaceParams};
use crate::protocol::endpoint::{EndpointUnplacedTerminal, EndpointUnplacedTerminals};
use crossterm::event::{MouseButton, MouseEventKind};

fn terminals(boot_id: &str, count: usize) -> EndpointUnplacedTerminals {
    EndpointUnplacedTerminals {
        boot_id: boot_id.into(),
        revision: 1,
        terminals: (1..=count)
            .map(|index| EndpointUnplacedTerminal {
                address: format!("t{index}"),
                label: format!("job{index}"),
                cwd: Some(format!("/srv/proj{index}")),
                status: Some("working".into()),
                lost: false,
            })
            .collect(),
    }
}

fn state_with(projection: Option<EndpointUnplacedTerminals>) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    if let Some(projection) = projection {
        state.set_endpoint_unplaced_terminals(&ClientEndpointId::Local, projection);
    }
    state
}

fn rows(state: &mut ClientShellState, cols: u16, rows: u16) -> Vec<String> {
    frame_rows(&state.compose(cols, rows).unwrap())
}

fn place_request(outcome: &ClientShellInput) -> Option<TerminalPlaceParams> {
    outcome.actions.iter().find_map(|action| match action {
        ClientShellAction::Endpoint { request, .. } => match &request.method {
            Method::TerminalPlace(params) => Some(params.clone()),
            _ => None,
        },
        _ => None,
    })
}

#[test]
fn the_group_lists_each_terminal_with_status_label_and_folder() {
    let mut state = state_with(Some(terminals("boot-1", 2)));
    let text = rows(&mut state, 106, 30);
    let header = text
        .iter()
        .position(|row| row.contains(" unassigned"))
        .expect("group header");
    assert!(text[header + 1].contains("job1  proj1"), "{text:#?}");
    assert!(text[header + 2].contains("job2  proj2"), "{text:#?}");
    assert!(text[header + 1].contains('◐') || text[header + 1].contains('●'));
    let addresses: Vec<_> = state
        .hits
        .unplaced
        .iter()
        .map(|(_, a)| a.as_str())
        .collect();
    assert_eq!(addresses, ["t1", "t2"]);
    let workspace_rows = state.hits.workspace_body;
    assert!(
        state
            .hits
            .unplaced
            .iter()
            .all(|(rect, _)| rect.y >= workspace_rows.bottom()),
        "the group sits below the spaces list"
    );
}

#[test]
fn the_group_is_hidden_when_empty_stale_or_never_sent() {
    for projection in [
        None,
        Some(terminals("boot-1", 0)),
        Some(terminals("an-older-boot", 2)),
    ] {
        let mut state = state_with(projection);
        let text = rows(&mut state, 106, 30);
        assert!(!text.iter().any(|row| row.contains("unassigned")));
        assert!(state.hits.unplaced.is_empty());
    }
    let mut without = state_with(None);
    rows(&mut without, 106, 30);
    let mut with = state_with(Some(terminals("boot-1", 0)));
    rows(&mut with, 106, 30);
    assert_eq!(without.hits.workspace_body, with.hits.workspace_body);
}

#[test]
fn a_long_list_takes_at_most_half_the_spaces_panel() {
    let mut state = state_with(Some(terminals("boot-1", 40)));
    let text = rows(&mut state, 106, 30);
    assert!(text.iter().any(|row| row.contains("more")), "{text:#?}");
    assert!(state.hits.workspace_body.height >= 3);
    assert!(state.hits.unplaced.len() < 40);
}

#[test]
fn collapsed_and_mobile_layouts_leave_the_group_out() {
    let mut collapsed = state_with(Some(terminals("boot-1", 2)));
    collapsed.sidebar_collapsed = true;
    let text = rows(&mut collapsed, 106, 30);
    assert!(!text.iter().any(|row| row.contains("unassigned")));
    assert!(collapsed.navigable_unplaced_terminals().is_empty());

    let mut mobile = state_with(Some(terminals("boot-1", 2)));
    let text = rows(&mut mobile, 44, 30);
    assert!(!text.iter().any(|row| row.contains("unassigned")));
    assert!(mobile.hits.unplaced.is_empty());
}

#[test]
fn clicking_an_entry_places_it_beside_the_focused_pane() {
    let mut state = state_with(Some(terminals("boot-1", 2)));
    rows(&mut state, 106, 30);
    let (rect, _) = state.hits.unplaced[1];
    let outcome =
        state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 4,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })]);
    assert_eq!(
        place_request(&outcome),
        Some(TerminalPlaceParams {
            address: "t2".into(),
            pane_id: Some("pane_1".into()),
            tab_id: None,
            direction: None,
            focus: true,
        })
    );
}

#[test]
fn navigation_reaches_the_group_after_the_last_space_and_enter_places() {
    let mut state = state_with(Some(terminals("boot-1", 2)));
    rows(&mut state, 106, 30);
    state.handle_input_bytes(&[0x02]);
    state.handle_input_bytes(b"w");
    assert_eq!(state.mode, ClientShellMode::Navigate);
    // One space, then the two terminals; up from the first space wraps to the last terminal.
    state.handle_input_bytes(b"\x1b[B");
    assert!(state.navigate_workspace_id.is_none());
    assert_eq!(state.navigate_unplaced.as_deref(), Some("t1"));
    let text = rows(&mut state, 106, 30);
    assert!(text.iter().any(|row| row.contains("job1")));
    state.handle_input_bytes(b"\x1b[B");
    assert_eq!(state.navigate_unplaced.as_deref(), Some("t2"));
    state.handle_input_bytes(b"\x1b[B");
    assert!(state.navigate_workspace_id.is_some(), "wraps to the space");
    state.handle_input_bytes(b"\x1b[A");
    assert_eq!(state.navigate_unplaced.as_deref(), Some("t2"));

    let outcome = state.handle_input_bytes(b"\r");
    let request = place_request(&outcome).expect("place request");
    assert_eq!(request.address, "t2");
    assert!(request.focus);
    assert_eq!(state.mode, ClientShellMode::Terminal);
}
