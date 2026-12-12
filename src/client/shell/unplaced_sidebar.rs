//! The "unassigned" group: a server's live terminals that no pane shows. The single-server
//! sidebar shows it at the foot of the spaces panel, the multi-machine sidebar under each
//! machine's spaces; activating an entry places it on that machine.

use super::render::{put_segment, put_text};
use super::*;
use crate::protocol::endpoint::{EndpointUnplacedTerminal, EndpointUnplacedTerminals};

/// Rows the group never takes from the spaces list beyond: half of it.
const MAX_SHARE_DIVISOR: u16 = 2;
/// Entries one machine's group shows in the multi-machine sidebar before `+N more`.
pub(super) const MAX_MACHINE_ENTRIES: usize = 5;

/// One unassigned terminal on one machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnplacedTarget {
    pub(crate) endpoint_id: ClientEndpointId,
    pub(crate) address: String,
}

/// An endpoint's unplaced terminals that belong to `snapshot`'s server boot.
pub(super) fn endpoint_entries<'a>(
    endpoint: &'a ClientShellEndpoint,
    snapshot: &ClientShellSnapshot,
) -> &'a [EndpointUnplacedTerminal] {
    endpoint
        .unplaced_terminals
        .as_ref()
        .filter(|projection| projection.boot_id == snapshot.boot_id)
        .map_or(&[], |projection| projection.terminals.as_slice())
}

/// The unplaced terminals to show for the active endpoint's current snapshot.
pub(super) fn entries<'a>(
    endpoints: &'a [ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    snapshot: &ClientShellSnapshot,
) -> &'a [EndpointUnplacedTerminal] {
    endpoints
        .iter()
        .find(|endpoint| &endpoint.endpoint_id == active_endpoint_id)
        .map_or(&[], |endpoint| endpoint_entries(endpoint, snapshot))
}

/// What one machine's section in the multi-machine sidebar shows: its entries while it is
/// online and expanded, at most `MAX_MACHINE_ENTRIES` of them, then how many are left out.
pub(super) fn machine_entries(
    endpoint: &ClientShellEndpoint,
    collapsed: bool,
) -> (&[EndpointUnplacedTerminal], usize) {
    if collapsed || endpoint.status != ClientEndpointStatus::Online {
        return (&[], 0);
    }
    let Some(snapshot) = endpoint.snapshot.as_deref() else {
        return (&[], 0);
    };
    let terminals = endpoint_entries(endpoint, snapshot);
    if terminals.len() > MAX_MACHINE_ENTRIES {
        let shown = MAX_MACHINE_ENTRIES - 1;
        (&terminals[..shown], terminals.len() - shown)
    } else {
        (terminals, 0)
    }
}

/// Rows the group takes at the bottom of a spaces body `body_height` tall: a gap, the header,
/// then one row per terminal. Nothing when it is empty or there is no room for one row.
pub(super) fn group_height(count: usize, body_height: u16) -> u16 {
    if count == 0 {
        return 0;
    }
    let wanted = u16::try_from(count).unwrap_or(u16::MAX).saturating_add(2);
    let room = body_height / MAX_SHARE_DIVISOR;
    if room < 3 {
        return 0;
    }
    wanted.min(room)
}

pub(super) fn status(terminal: &EndpointUnplacedTerminal) -> crate::api::schema::AgentStatus {
    use crate::api::schema::AgentStatus;
    if terminal.lost {
        return AgentStatus::Unknown;
    }
    match terminal.status.as_deref() {
        Some("working") => AgentStatus::Working,
        Some("blocked") => AgentStatus::Blocked,
        Some("done") => AgentStatus::Done,
        Some("idle") => AgentStatus::Idle,
        _ => AgentStatus::Unknown,
    }
}

/// A folder as the sidebar shows it: the home directory as `~`, else its last component.
pub(super) fn folder_label(cwd: &str, home: Option<&str>) -> String {
    let cwd = cwd.trim_end_matches('/');
    if cwd.is_empty() {
        return "/".into();
    }
    if home.is_some_and(|home| home.trim_end_matches('/') == cwd) {
        return "~".into();
    }
    cwd.rsplit('/').next().unwrap_or(cwd).to_owned()
}

/// The row's text: `<label>  <folder>`, the folder dropped first when space runs out.
pub(super) fn row_text(
    terminal: &EndpointUnplacedTerminal,
    home: Option<&str>,
    width: usize,
) -> (String, Option<String>) {
    let label = crate::ui::truncate_end(&terminal.label, width);
    let folder = terminal
        .cwd
        .as_deref()
        .map(|cwd| folder_label(cwd, home))
        .filter(|folder| {
            UnicodeWidthStr::width(label.as_str()) + 2 + UnicodeWidthStr::width(folder.as_str())
                <= width
        });
    (label, folder)
}

pub(super) fn render_header(buffer: &mut Buffer, rect: Rect, config: &ClientShellConfig) {
    put_text(
        buffer,
        rect.x,
        rect.y,
        rect.width,
        " unassigned",
        Style::default()
            .fg(config.palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
}

pub(super) fn render_more(
    buffer: &mut Buffer,
    rect: Rect,
    count: usize,
    config: &ClientShellConfig,
) {
    put_text(
        buffer,
        rect.x.saturating_add(3),
        rect.y,
        rect.width.saturating_sub(3),
        &format!("+{count} more"),
        Style::default().fg(config.palette.overlay0),
    );
}

/// One entry row: status icon, label, folder. Records the hit that places it.
pub(super) fn render_entry(
    buffer: &mut Buffer,
    rect: Rect,
    endpoint_id: &ClientEndpointId,
    terminal: &EndpointUnplacedTerminal,
    selected: Option<&UnplacedTarget>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    let target = UnplacedTarget {
        endpoint_id: endpoint_id.clone(),
        address: terminal.address.clone(),
    };
    if selected == Some(&target) {
        buffer.set_style(rect, Style::default().bg(palette.selection_bg));
    }
    let status = status(terminal);
    put_text(
        buffer,
        rect.x.saturating_add(1),
        rect.y,
        rect.width.saturating_sub(1),
        status_icon(status, config.status_indicators),
        Style::default().fg(status_color(status, palette)),
    );
    let text_x = rect.x.saturating_add(3);
    let text_width = usize::from(rect.width.saturating_sub(3));
    let home = std::env::var("HOME").ok();
    let (label, folder) = row_text(terminal, home.as_deref(), text_width);
    let label_style = if terminal.lost {
        Style::default().fg(palette.overlay0)
    } else {
        Style::default().fg(palette.text)
    };
    let next = put_segment(buffer, text_x, rect.y, rect.right(), &label, label_style);
    if let Some(folder) = folder {
        put_segment(
            buffer,
            next.saturating_add(2),
            rect.y,
            rect.right(),
            &folder,
            Style::default().fg(palette.overlay0),
        );
    }
    hits.unplaced.push((rect, target));
}

/// The single-server group at the foot of the spaces panel.
pub(super) fn render_group(
    buffer: &mut Buffer,
    area: Rect,
    endpoint_id: &ClientEndpointId,
    terminals: &[EndpointUnplacedTerminal],
    selected: Option<&UnplacedTarget>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    if area.height < 3 || terminals.is_empty() {
        return;
    }
    let header_y = area.y + 1;
    render_header(buffer, Rect::new(area.x, header_y, area.width, 1), config);
    let rows = usize::from(area.height - 2);
    let shown = if terminals.len() > rows {
        rows.saturating_sub(1)
    } else {
        rows
    };
    for (index, terminal) in terminals.iter().take(shown).enumerate() {
        let rect = Rect::new(area.x, header_y + 1 + index as u16, area.width, 1);
        render_entry(buffer, rect, endpoint_id, terminal, selected, config, hits);
    }
    if shown < terminals.len() {
        render_more(
            buffer,
            Rect::new(area.x, header_y + 1 + shown as u16, area.width, 1),
            terminals.len() - shown,
            config,
        );
    }
}

impl ClientShellState {
    /// The unplaced terminals keyboard navigation can reach on one machine, in sidebar order:
    /// only where the group is drawn.
    pub(super) fn navigable_unplaced_for(
        &self,
        endpoint: &ClientShellEndpoint,
    ) -> Vec<UnplacedTarget> {
        if self.sidebar_collapsed || self.mobile_layout_active() {
            return Vec::new();
        }
        let terminals = if self.multi_endpoint_active() {
            machine_entries(
                endpoint,
                self.collapsed_endpoints.contains(&endpoint.endpoint_id),
            )
            .0
        } else {
            match self.snapshot.as_deref() {
                Some(snapshot) if endpoint.endpoint_id == self.active_endpoint_id => {
                    endpoint_entries(endpoint, snapshot)
                }
                _ => &[],
            }
        };
        terminals
            .iter()
            .map(|terminal| UnplacedTarget {
                endpoint_id: endpoint.endpoint_id.clone(),
                address: terminal.address.clone(),
            })
            .collect()
    }

    /// Every navigable unplaced terminal, machine by machine.
    pub(super) fn navigable_unplaced_terminals(&self) -> Vec<UnplacedTarget> {
        self.endpoints
            .iter()
            .flat_map(|endpoint| self.navigable_unplaced_for(endpoint))
            .collect()
    }

    /// Places `target` on its machine beside that machine's focused pane, focused. A machine
    /// that is not the active one is activated first and the placement follows.
    pub(super) fn place_unplaced_terminal(
        &mut self,
        target: UnplacedTarget,
        outcome: &mut ClientShellInput,
    ) {
        self.navigate_unplaced = None;
        self.mode = ClientShellMode::Terminal;
        outcome.repaint = true;
        if target.endpoint_id != self.active_endpoint_id {
            if self.activate_endpoint(target.endpoint_id.clone(), outcome) {
                self.deferred_unplaced_place = Some(target);
            }
            return;
        }
        self.deferred_unplaced_place = None;
        let pane_id = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.focused_pane_id.clone());
        self.push_endpoint_method(
            crate::api::schema::Method::TerminalPlace(crate::api::schema::TerminalPlaceParams {
                address: target.address,
                pane_id,
                tab_id: None,
                direction: None,
                focus: true,
            }),
            outcome,
        );
    }

    /// The placement waiting for its machine's activation, once that machine is active.
    pub(crate) fn take_deferred_unplaced_place(&mut self) -> Vec<ClientShellAction> {
        let Some(target) = self.deferred_unplaced_place.take() else {
            return Vec::new();
        };
        if target.endpoint_id != self.active_endpoint_id {
            return Vec::new();
        }
        let mut outcome = ClientShellInput::default();
        self.place_unplaced_terminal(target, &mut outcome);
        outcome.actions
    }

    pub(crate) fn set_endpoint_unplaced_terminals(
        &mut self,
        endpoint_id: &ClientEndpointId,
        projection: EndpointUnplacedTerminals,
    ) {
        if let Some(endpoint) = self
            .endpoints
            .iter_mut()
            .find(|endpoint| &endpoint.endpoint_id == endpoint_id)
        {
            endpoint.unplaced_terminals = Some(projection);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(label: &str, cwd: Option<&str>, status: Option<&str>) -> EndpointUnplacedTerminal {
        EndpointUnplacedTerminal {
            address: format!("t-{label}"),
            label: label.into(),
            cwd: cwd.map(str::to_owned),
            status: status.map(str::to_owned),
            lost: false,
        }
    }

    #[test]
    fn each_endpoint_projects_only_its_own_current_list() {
        let mut endpoint = super::super::endpoints::local_endpoint();
        let mut snapshot = super::super::tests::snapshot();
        snapshot.boot_id = "boot-b".into();
        endpoint.snapshot = Some(Box::new(snapshot.clone()));
        assert!(
            endpoint_entries(&endpoint, &snapshot).is_empty(),
            "never sent"
        );
        endpoint.unplaced_terminals = Some(EndpointUnplacedTerminals {
            boot_id: "boot-b".into(),
            revision: 3,
            terminals: (0..7)
                .map(|index| terminal(&format!("j{index}"), None, None))
                .collect(),
        });
        assert_eq!(endpoint_entries(&endpoint, &snapshot).len(), 7);
        let (shown, more) = machine_entries(&endpoint, false);
        assert_eq!((shown.len(), more), (MAX_MACHINE_ENTRIES - 1, 3));
        assert_eq!(machine_entries(&endpoint, true).0.len(), 0, "collapsed");

        let mut restarted = snapshot.clone();
        restarted.boot_id = "boot-c".into();
        assert!(endpoint_entries(&endpoint, &restarted).is_empty(), "stale");
        endpoint.status = ClientEndpointStatus::Reconnecting;
        assert_eq!(machine_entries(&endpoint, false), (&[][..], 0), "offline");
    }

    #[test]
    fn the_group_takes_rows_only_when_it_has_terminals_and_room() {
        assert_eq!(group_height(0, 40), 0);
        assert_eq!(group_height(2, 40), 4);
        assert_eq!(group_height(30, 40), 20, "at most half the spaces list");
        assert_eq!(group_height(1, 5), 0, "too short for a gap, header and row");
        assert_eq!(group_height(1, 6), 3);
    }

    #[test]
    fn rows_show_the_label_then_the_folder_while_it_fits() {
        let entry = terminal("claude", Some("/home/me/src/api"), Some("working"));
        assert_eq!(
            row_text(&entry, Some("/home/me"), 20),
            ("claude".into(), Some("api".into()))
        );
        assert_eq!(row_text(&entry, None, 9), ("claude".into(), None));
        let home = terminal("sh", Some("/home/me/"), None);
        assert_eq!(
            row_text(&home, Some("/home/me"), 20).1.as_deref(),
            Some("~")
        );
        assert_eq!(folder_label("/", None), "/");
    }

    #[test]
    fn status_words_map_to_sidebar_states_and_lost_is_unknown() {
        use crate::api::schema::AgentStatus;
        assert_eq!(
            status(&terminal("a", None, Some("blocked"))),
            AgentStatus::Blocked
        );
        assert_eq!(
            status(&terminal("a", None, Some("error"))),
            AgentStatus::Unknown
        );
        let mut lost = terminal("a", None, Some("working"));
        lost.lost = true;
        assert_eq!(status(&lost), AgentStatus::Unknown);
    }
}
