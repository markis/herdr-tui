//! The "unassigned" group at the foot of the spaces panel: the server's live terminals that no
//! pane shows. Shown only in the expanded single-server sidebar; activating one places it.

use super::render::{put_segment, put_text};
use super::*;
use crate::protocol::endpoint::{EndpointUnplacedTerminal, EndpointUnplacedTerminals};

/// Rows the group never takes from the spaces list beyond: half of it.
const MAX_SHARE_DIVISOR: u16 = 2;

/// The unplaced terminals to show for the active endpoint's current snapshot.
pub(super) fn entries<'a>(
    endpoints: &'a [ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    snapshot: &ClientShellSnapshot,
) -> &'a [EndpointUnplacedTerminal] {
    endpoints
        .iter()
        .find(|endpoint| &endpoint.endpoint_id == active_endpoint_id)
        .and_then(|endpoint| endpoint.unplaced_terminals.as_ref())
        .filter(|projection| projection.boot_id == snapshot.boot_id)
        .map_or(&[], |projection| projection.terminals.as_slice())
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

pub(super) fn render_group(
    buffer: &mut Buffer,
    area: Rect,
    terminals: &[EndpointUnplacedTerminal],
    selected: Option<&str>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    if area.height < 3 || terminals.is_empty() {
        return;
    }
    let palette = &config.palette;
    let header_y = area.y + 1;
    put_text(
        buffer,
        area.x,
        header_y,
        area.width,
        " unassigned",
        Style::default()
            .fg(palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
    let rows = usize::from(area.height - 2);
    let shown = if terminals.len() > rows {
        rows.saturating_sub(1)
    } else {
        rows
    };
    let home = std::env::var("HOME").ok();
    for (index, terminal) in terminals.iter().take(shown).enumerate() {
        let rect = Rect::new(area.x, header_y + 1 + index as u16, area.width, 1);
        let is_selected = selected == Some(terminal.address.as_str());
        if is_selected {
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
        hits.unplaced.push((rect, terminal.address.clone()));
    }
    if shown < terminals.len() {
        put_text(
            buffer,
            area.x.saturating_add(3),
            header_y + 1 + shown as u16,
            area.width.saturating_sub(3),
            &format!("+{} more", terminals.len() - shown),
            Style::default().fg(palette.overlay0),
        );
    }
}

impl ClientShellState {
    /// The unplaced terminals keyboard navigation can reach: only where the group is drawn.
    pub(super) fn navigable_unplaced_terminals(&self) -> Vec<String> {
        if self.endpoints.len() != 1 || self.sidebar_collapsed || self.mobile_layout_active() {
            return Vec::new();
        }
        let Some(snapshot) = self.snapshot.as_deref() else {
            return Vec::new();
        };
        entries(&self.endpoints, &self.active_endpoint_id, snapshot)
            .iter()
            .map(|terminal| terminal.address.clone())
            .collect()
    }

    /// Asks the server to place `address` beside the focused pane, focused.
    pub(super) fn place_unplaced_terminal(
        &mut self,
        address: String,
        outcome: &mut ClientShellInput,
    ) {
        let pane_id = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.focused_pane_id.clone());
        self.navigate_unplaced = None;
        self.push_endpoint_method(
            crate::api::schema::Method::TerminalPlace(crate::api::schema::TerminalPlaceParams {
                address,
                pane_id,
                tab_id: None,
                direction: None,
                focus: true,
            }),
            outcome,
        );
        self.mode = ClientShellMode::Terminal;
        outcome.repaint = true;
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
