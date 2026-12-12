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
        .map(|(_, a)| a.address.as_str())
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
    assert_eq!(
        state
            .navigate_unplaced
            .as_ref()
            .map(|target| target.address.as_str()),
        Some("t1")
    );
    let text = rows(&mut state, 106, 30);
    assert!(text.iter().any(|row| row.contains("job1")));
    state.handle_input_bytes(b"\x1b[B");
    assert_eq!(
        state
            .navigate_unplaced
            .as_ref()
            .map(|target| target.address.as_str()),
        Some("t2")
    );
    state.handle_input_bytes(b"\x1b[B");
    assert!(state.navigate_workspace_id.is_some(), "wraps to the space");
    state.handle_input_bytes(b"\x1b[A");
    assert_eq!(
        state
            .navigate_unplaced
            .as_ref()
            .map(|target| target.address.as_str()),
        Some("t2")
    );

    let outcome = state.handle_input_bytes(b"\r");
    let request = place_request(&outcome).expect("place request");
    assert_eq!(request.address, "t2");
    assert!(request.focus);
    assert_eq!(state.mode, ClientShellMode::Terminal);
}

mod machines {
    use super::*;
    use crate::client::endpoint::{ClientEndpointStatus, ProfileId, SavedSshEndpoint};
    use crate::client::shell::unplaced_sidebar::UnplacedTarget;

    fn remote_profile() -> SavedSshEndpoint {
        let mut profile =
            SavedSshEndpoint::new("box", "dev@box.example", "default").expect("valid profile");
        profile.id = ProfileId::parse("00112233445566778899aabbccddeeff").unwrap();
        profile
    }

    fn remote_terminals(count: usize) -> EndpointUnplacedTerminals {
        let mut projection = terminals("remote-boot", count);
        for terminal in &mut projection.terminals {
            terminal.address = format!("r{}", &terminal.address[1..]);
            terminal.label = format!("remote-{}", terminal.label);
        }
        projection
    }

    /// Local plus one online remote machine "box", each with `local` and `remote` unplaced
    /// terminals.
    fn two_machines(local: usize, remote: usize) -> (ClientShellState, ClientEndpointId) {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        let profile = remote_profile();
        let remote_id = ClientEndpointId::Ssh(profile.id.clone());
        state.set_endpoint_catalog(&[profile]);
        state.set_endpoint_status(&remote_id, ClientEndpointStatus::Online);
        state.set_snapshot(Box::new(snapshot()));
        state.set_pane_surface(surface());
        let mut remote_snapshot = snapshot();
        remote_snapshot.boot_id = "remote-boot".into();
        remote_snapshot.workspaces[0].label = "remote-space".into();
        state.set_endpoint_snapshot(&remote_id, Box::new(remote_snapshot));
        state.set_endpoint_unplaced_terminals(&ClientEndpointId::Local, terminals("boot-1", local));
        state.set_endpoint_unplaced_terminals(&remote_id, remote_terminals(remote));
        (state, remote_id)
    }

    fn header_rows(text: &[String]) -> Vec<usize> {
        text.iter()
            .enumerate()
            .filter(|(_, row)| row.contains("unassigned"))
            .map(|(index, _)| index)
            .collect()
    }

    #[test]
    fn each_machine_shows_its_own_group_under_its_spaces() {
        let (mut state, remote) = two_machines(0, 2);
        let text = rows(&mut state, 106, 30);
        let headers = header_rows(&text);
        assert_eq!(headers.len(), 1, "{text:#?}");
        let box_row = text.iter().position(|row| row.contains("box")).unwrap();
        assert!(headers[0] > box_row, "under the remote machine: {text:#?}");
        assert!(
            text[headers[0] + 1].contains("remote-job1  proj1"),
            "{text:#?}"
        );
        assert!(text[headers[0] + 2].contains("remote-job2"), "{text:#?}");
        let targets: Vec<_> = state.hits.unplaced.iter().map(|(_, t)| t.clone()).collect();
        assert_eq!(
            targets,
            [
                UnplacedTarget {
                    endpoint_id: remote.clone(),
                    address: "r1".into()
                },
                UnplacedTarget {
                    endpoint_id: remote,
                    address: "r2".into()
                },
            ]
        );

        let (mut state, _) = two_machines(1, 2);
        let text = rows(&mut state, 106, 30);
        let headers = header_rows(&text);
        assert_eq!(headers.len(), 2, "{text:#?}");
        let box_row = text.iter().position(|row| row.contains("box")).unwrap();
        assert!(headers[0] < box_row && headers[1] > box_row, "{text:#?}");
        assert!(text[headers[0] + 1].contains("job1"));
        assert_eq!(
            state.hits.unplaced[0].1.endpoint_id,
            ClientEndpointId::Local
        );
    }

    #[test]
    fn a_machine_without_terminals_or_offline_or_collapsed_shows_no_group() {
        let (mut state, remote) = two_machines(0, 0);
        assert!(header_rows(&rows(&mut state, 106, 30)).is_empty());

        let (mut state, remote_offline) = two_machines(0, 2);
        state.set_endpoint_status(&remote_offline, ClientEndpointStatus::Reconnecting);
        assert!(header_rows(&rows(&mut state, 106, 30)).is_empty());
        assert!(state.navigable_unplaced_terminals().is_empty());

        let (mut state, _) = two_machines(0, 2);
        state.collapsed_endpoints.insert(remote);
        assert!(header_rows(&rows(&mut state, 106, 30)).is_empty());
        assert!(state.navigable_unplaced_terminals().is_empty());

        let (mut state, _) = two_machines(0, 2);
        state.sidebar_collapsed = true;
        assert!(header_rows(&rows(&mut state, 106, 30)).is_empty());
        assert!(state.navigable_unplaced_terminals().is_empty());
    }

    #[test]
    fn a_long_machine_list_is_cut_with_a_count() {
        let (mut state, _) = two_machines(0, 9);
        let text = rows(&mut state, 106, 40);
        assert!(text.iter().any(|row| row.contains("+5 more")), "{text:#?}");
        assert_eq!(state.hits.unplaced.len(), 4);
    }

    #[test]
    fn clicking_another_machines_entry_activates_it_then_places_there() {
        let (mut state, remote) = two_machines(0, 2);
        rows(&mut state, 106, 30);
        let (rect, target) = state.hits.unplaced[1].clone();
        assert_eq!(target.address, "r2");
        let outcome =
            state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 4,
                row: rect.y,
                modifiers: KeyModifiers::empty(),
            })]);
        assert!(
            place_request(&outcome).is_none(),
            "not sent to the active machine"
        );
        assert!(outcome.actions.iter().any(|action| matches!(
            action,
            ClientShellAction::ActivateEndpoint { endpoint_id, target: None } if *endpoint_id == remote
        )));
        assert!(
            state.take_deferred_unplaced_place().is_empty(),
            "waits while another machine is active"
        );

        let (mut state, remote) = two_machines(0, 2);
        rows(&mut state, 106, 30);
        let (rect, _) = state.hits.unplaced[1].clone();
        state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 4,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })]);
        assert!(state.activate_endpoint_projection(&remote));
        let actions = state.take_deferred_unplaced_place();
        let [ClientShellAction::Endpoint {
            endpoint_id,
            request,
            ..
        }] = actions.as_slice()
        else {
            panic!("one placement: {actions:?}");
        };
        assert_eq!(*endpoint_id, remote);
        let Method::TerminalPlace(params) = &request.method else {
            panic!("{request:?}");
        };
        assert_eq!(params.address, "r2");
        assert!(params.focus);
        assert!(state.take_deferred_unplaced_place().is_empty(), "sent once");
    }

    #[test]
    fn navigation_visits_each_machines_group_after_its_spaces() {
        let (mut state, remote) = two_machines(1, 1);
        rows(&mut state, 106, 30);
        state.handle_input_bytes(&[0x02]);
        state.handle_input_bytes(b"w");
        assert_eq!(state.mode, ClientShellMode::Navigate);
        let mut seen = Vec::new();
        for _ in 0..4 {
            state.handle_input_bytes(b"\x1b[B");
            seen.push(
                match (&state.navigate_workspace_id, &state.navigate_unplaced) {
                    (Some(target), None) => format!("space:{}", target.endpoint_id == remote),
                    (None, Some(target)) => {
                        format!("{}:{}", target.address, target.endpoint_id == remote)
                    }
                    other => panic!("{other:?}"),
                },
            );
        }
        // Starts after the focused local space.
        assert_eq!(seen, ["t1:false", "space:true", "r1:true", "space:false"]);
    }
}
