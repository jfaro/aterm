//! Pure rendering: draws a [`View`] and never mutates it.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::Margin;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Block;
use ratatui::widgets::BorderType;
use ratatui::widgets::Borders;
use ratatui::widgets::Clear;
use ratatui::widgets::Paragraph;

use super::hyperlinks::LinkGrid;
use super::hyperlinks::ResolvedLink;
use super::keybindings::PREFIX_BINDINGS;
use super::keybindings::RESIZE_BINDINGS;
use super::selection::Selection;
use super::view::Areas;
use super::view::Mode;
use super::view::Row;
use super::view::SidebarPosition;
use super::view::View;
use super::view::areas;
use crate::detect::AgentState;
use crate::protocol::FolderInfo;
use crate::protocol::PaneId;
use crate::protocol::PaneInfo;
use crate::protocol::unix_millis;

/// Muted text and borders use this gray rather than the terminal's ANSI bright-
/// black, which some themes map to the same color as the background
const MUTED: Color = Color::Rgb(120, 120, 120);

/// Background tint for the sidebar's selected row, so the selection is
/// visible at a glance rather than just the thin marker bar.
const SELECTED_BG: Color = Color::Rgb(40, 48, 64);

/// One-line summary for the status bar, built from [`PREFIX_BINDINGS`] so it can't drift
/// from the actual keys. Shown only while the prefix key is held down, since
/// [`HELP`] is the full reference otherwise.
static HINTS: LazyLock<String> = LazyLock::new(|| {
    let items: Vec<&str> = PREFIX_BINDINGS.iter().filter_map(|b| b.hint).collect();
    format!(" ctrl-b  {}", items.join(" · "))
});

/// Idle status-bar hint pointing at the full key reference, rather than
/// restating every command.
const HELP_HINT: &str = " ctrl-b ?  help";

/// Resize-mode status bar summary, built from [`RESIZE_BINDINGS`].
static RESIZE_HINTS: LazyLock<String> = LazyLock::new(|| {
    let items: Vec<&str> = RESIZE_BINDINGS.iter().filter_map(|b| b.hint).collect();
    format!(" resize  {} · esc done", items.join(" · "))
});

/// A help row's keys and description.
type HelpRow = (&'static str, &'static str);

/// A help section's heading and rows.
type HelpSection = (&'static str, Vec<HelpRow>);

/// Sections of the help popup: a heading, then (keys, action) rows. Built from
/// [`PREFIX_BINDINGS`] and [`RESIZE_BINDINGS`] so it can't drift from the actual keys.
static HELP: LazyLock<Vec<HelpSection>> = LazyLock::new(|| {
    let prefix_rows = PREFIX_BINDINGS
        .iter()
        .filter(|b| !b.help_keys.is_empty())
        .map(|b| (b.help_keys, b.help_desc))
        .collect();
    let mut resize_rows: Vec<_> = RESIZE_BINDINGS
        .iter()
        .filter(|b| !b.help_keys.is_empty())
        .map(|b| (b.help_keys, b.help_desc))
        .collect();
    resize_rows.push(("any other key", "done"));
    vec![("ctrl-b, then", prefix_rows), ("resize mode", resize_rows)]
});

/// Draws `view` as of `now`, which dates the sidebar's status durations.
pub fn render(frame: &mut Frame, view: &View, now: SystemTime, links: &mut LinkGrid) {
    let area = frame.area();
    let Areas {
        sidebar,
        pane,
        status,
    } = areas(area, &view.sidebar);

    // Render the sidebar.
    if !sidebar.is_empty() {
        render_sidebar(frame, sidebar, view, unix_millis(now));
    }

    // Render the pane and status areas.
    render_pane(frame, pane, view, links);
    render_status(frame, status, view);

    // Render sidebar junction.
    if !sidebar.is_empty() && view.sidebar.position == SidebarPosition::Left {
        let junction = Position::new(sidebar.right() - 1, status.y);
        if let Some(cell) = frame.buffer_mut().cell_mut(junction) {
            cell.set_symbol("┴");
        }
    }

    // Render active toast.
    if let Some(toast) = &view.toast
        && now < toast.until
    {
        render_toast(frame, pane, &toast.text, links);
    }

    // Render help modal.
    if matches!(view.mode, Mode::Help) {
        render_help(frame, area, links);
    }

    // Render confirm modal. Its background can change under the dialog (e.g.
    // focus jumping to another pane as the one it asks about closes), so the
    // backdrop hides the screen entirely rather than competing with it.
    if let Mode::Confirm { name, .. } = &view.mode {
        render_backdrop(frame, area, links);
        render_confirm(frame, area, name);
    }
}

/// Blanks `area` to a solid dark fill, hiding whatever was drawn there.
fn render_backdrop(frame: &mut Frame, area: Rect, links: &mut LinkGrid) {
    links.clear_rect(area);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Block::new().style(Style::new().bg(Color::Rgb(20, 20, 24))),
        area,
    );
}

/// Draws `text` in a small bordered box in the bottom-right corner of `area`,
/// or nothing if `area` is too small to hold it.
fn render_toast(frame: &mut Frame, area: Rect, text: &str, links: &mut LinkGrid) {
    let width = text.chars().count() as u16 + 4;
    let height = 3;
    if area.width < width || area.height < height {
        return;
    }
    let popup = Rect::new(area.right() - width, area.bottom() - height, width, height);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().green());
    let message = Paragraph::new(text).green().centered().block(block);
    links.clear_rect(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(message, popup);
}

/// Draws [`HELP`] in a bordered popup centered on `area`, clipped if `area` is too small.
fn render_help(frame: &mut Frame, area: Rect, links: &mut LinkGrid) {
    let key_width = HELP
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .map(|(keys, _)| keys.chars().count())
        .max()
        .unwrap_or(0);

    let mut lines = Vec::new();
    for (index, (heading, rows)) in HELP.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(*heading, Style::new().bold())));
        for (keys, action) in rows.iter() {
            lines.push(Line::from(vec![
                Span::styled(format!("  {keys:<key_width$}  "), Style::new().cyan()),
                Span::raw(*action),
            ]));
        }
    }

    let content_width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let block = Block::bordered()
        .border_style(Style::new().fg(MUTED))
        .title(format!(" help  v{} ", env!("CARGO_PKG_VERSION")).bold())
        .title_bottom(Span::styled(" any key to close ", Style::new().fg(MUTED)));
    let width = (content_width + 4).min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };

    let inner = block.inner(popup).inner(Margin::new(1, 0));
    links.clear_rect(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Draws a yes/no popup centered on `area`, asking to delete the now-empty
/// folder `name`.
fn render_confirm(frame: &mut Frame, area: Rect, name: &str) {
    let bg = SELECTED_BG;
    let question = format!("Delete folder \"{name}\"?");
    let answer_style = Style::new().bg(bg);
    let answers = Line::from(vec![
        Span::styled("Enter", answer_style.fg(Color::Yellow).bold()),
        Span::styled(" delete   ", answer_style.fg(Color::White)),
        Span::styled("Esc", answer_style.fg(MUTED).bold()),
        Span::styled(" cancel", answer_style.fg(Color::White)),
    ]);
    let lines = vec![
        Line::styled(question.clone(), answer_style.fg(Color::White).bold()),
        Line::default(),
        answers.clone(),
    ];

    let width = (question.chars().count().max(answers.width()) as u16 + 4).min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::bordered()
        .border_style(Style::new().fg(Color::Yellow).bg(bg))
        .style(Style::new().bg(bg))
        .title(" confirm ".bold());
    let message = Paragraph::new(lines).centered().block(block);
    frame.render_widget(Clear, popup);
    frame.render_widget(message, popup);
}

fn render_sidebar(frame: &mut Frame, area: Rect, view: &View, now_ms: u64) {
    let border = match view.sidebar.position {
        SidebarPosition::Left => Borders::RIGHT,
        SidebarPosition::Bottom => Borders::TOP,
    };
    let block = Block::new()
        .borders(border)
        .border_style(Style::new().fg(MUTED));
    let inner = super::view::sidebar_inner(area, view.sidebar.position);
    frame.render_widget(block, area);

    let selected = view.selected_row();
    // Pane numbers skip folder rows, matching `ctrl-b 1`–`9`.
    let mut pane_number = 0;
    let mut lines: Vec<Line> = Vec::new();
    for row in view.rows() {
        match row {
            Row::Folder(id) => {
                let Some(folder) = view.folders.iter().find(|folder| folder.id == id) else {
                    continue;
                };
                let count = view
                    .panes
                    .iter()
                    .filter(|pane| view.group_of(pane) == Some(id))
                    .count();
                // Blank line between folder groups, but not before the first row.
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                lines.push(folder_row(
                    folder,
                    count,
                    selected == Some(row),
                    inner.width,
                ));
            }
            Row::Pane(id) => {
                let Some(pane) = view.panes.iter().find(|pane| pane.id == id) else {
                    continue;
                };
                pane_number += 1;
                lines.push(sidebar_row(
                    pane_number,
                    pane,
                    PaneRowStyle {
                        selected: selected == Some(row),
                        focused: view.focused == Some(id),
                        indented: view.group_of(pane).is_some(),
                    },
                    inner.width,
                    now_ms,
                ));
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn folder_row(folder: &FolderInfo, pane_count: usize, selected: bool, width: u16) -> Line<'static> {
    let marker = if selected { "▌" } else { " " };
    let bg = if selected { SELECTED_BG } else { Color::Reset };
    let disclosure = if folder.collapsed { "▸ " } else { "▾ " };
    let count = pane_count.to_string();
    let name_width = (width as usize).saturating_sub(1 + 2 + 1 + count.len());
    let name: String = folder.name.chars().take(name_width).collect();

    Line::from(vec![
        Span::styled(marker, Style::new().cyan().bg(bg)),
        Span::styled(disclosure, Style::new().fg(MUTED).bg(bg)),
        Span::styled(format!("{name:<name_width$} "), Style::new().bold().bg(bg)),
        Span::styled(count, Style::new().fg(MUTED).bg(bg)),
    ])
}

struct PaneRowStyle {
    /// The row has the sidebar's selection marker.
    selected: bool,

    /// The pane is the one on screen.
    focused: bool,

    /// The pane is inside a folder.
    indented: bool,
}

fn sidebar_row(
    number: usize,
    pane: &PaneInfo,
    style: PaneRowStyle,
    width: u16,
    now_ms: u64,
) -> Line<'static> {
    let (icon, color) = status_icon(pane.status, pane.archived, now_ms);
    let label = match pane.status {
        AgentState::Unknown => String::new(),
        _ => format_elapsed(Duration::from_millis(
            now_ms.saturating_sub(pane.status_since),
        )),
    };
    let marker = if style.selected { "▌" } else { " " };
    let bg = if style.selected {
        SELECTED_BG
    } else {
        Color::Reset
    };
    let indent = if style.indented { " " } else { "" };
    let name_width = (width as usize).saturating_sub(4 + indent.len() + 1 + label.len() + 1);
    let name: String = format!("{number} {}", pane.name)
        .chars()
        .take(name_width)
        .collect();
    let row_style = if style.focused {
        Style::new().add_modifier(Modifier::BOLD).bg(bg)
    } else {
        Style::new().bg(bg)
    };

    Line::from(vec![
        Span::styled(marker, Style::new().cyan().bg(bg)),
        Span::styled(indent, Style::new().bg(bg)),
        Span::styled(format!("{icon} "), Style::new().fg(color).bg(bg)),
        Span::styled(format!("{name:<name_width$} "), row_style),
        Span::styled(label, Style::new().fg(color).bg(bg)),
    ])
}

/// Spinner frames for a working agent, advanced every [`ANIMATION_FRAME`].
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// How often animated status icons advance.
pub const ANIMATION_FRAME: Duration = Duration::from_millis(100);

/// Blocked agents blink, toggling once per this many animation frames.
const BLINK_FRAMES: u64 = 5;

/// Whether `state` is drawn with an animated icon, so the sidebar needs
/// redrawing every [`ANIMATION_FRAME`].
pub fn is_animated(state: AgentState) -> bool {
    matches!(state, AgentState::Working | AgentState::Blocked)
}

/// One-column icon for `state`, animated off the wall clock so every pane in
/// the same state moves in step. `archived` mutes only the calm states: an
/// archived pane that starts working or blocks on a prompt still shows it.
fn status_icon(state: AgentState, archived: bool, now_ms: u64) -> (&'static str, Color) {
    let frame = now_ms / ANIMATION_FRAME.as_millis() as u64;
    match state {
        AgentState::Idle | AgentState::Unknown if archived => ("☾", MUTED),
        AgentState::Working => (
            SPINNER[(frame % SPINNER.len() as u64) as usize],
            Color::Yellow,
        ),
        AgentState::Blocked if (frame / BLINK_FRAMES).is_multiple_of(2) => ("●", Color::Red),
        AgentState::Blocked => ("○", Color::Red),
        AgentState::Idle => ("●", Color::Green),
        AgentState::Unknown => ("○", MUTED),
    }
}

/// Compact elapsed time in the largest whole unit: `42s`, `5m`, `3h`, `2d`.
fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn render_pane(frame: &mut Frame, area: Rect, view: &View, links: &mut LinkGrid) {
    if view.focused.is_none() {
        let hint =
            Paragraph::new("no panes — press ctrl-b c for a shell, ctrl-b a to run a command")
                .fg(MUTED)
                .centered();
        let middle = Rect {
            y: area.y + area.height / 2,
            height: 1,
            ..area
        };
        frame.render_widget(hint, middle);
        return;
    }

    let screen = view.screen.screen();
    let pane_id = view.screen_pane.or(view.focused).unwrap_or(0);
    render_screen(frame, area, screen, pane_id, links);
    if let Some(selection) = view.selection {
        highlight_selection(frame, area, selection);
    }

    if matches!(view.mode, Mode::Normal)
        && view.scrollback == 0
        && view.selected_folder.is_none()
        && !screen.hide_cursor()
    {
        let (row, col) = screen.cursor_position();
        if row < area.height && col < area.width {
            frame.set_cursor_position(Position::new(area.x + col, area.y + row));
        }
    }
}

/// Draws `screen`'s visible cells into `area` without rendering a software cursor.
fn render_screen(
    frame: &mut Frame,
    area: Rect,
    screen: &vt100::Screen,
    pane_id: PaneId,
    links: &mut LinkGrid,
) {
    frame.render_widget(Clear, area);
    let buffer = frame.buffer_mut();
    let mut resolved_cache: HashMap<u16, Rc<ResolvedLink>> = HashMap::new();
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(screen_cell) = screen.cell(row, col) else {
                continue;
            };
            let x = area.x + col;
            let y = area.y + row;
            let Some(buf_cell) = buffer.cell_mut(Position::new(x, y)) else {
                continue;
            };
            let clipped_wide = screen_cell.is_wide() && col + 1 >= area.width;
            if screen_cell.has_contents() && !clipped_wide {
                buf_cell.set_symbol(screen_cell.contents());
            }
            let mut modifier = Modifier::empty();
            if screen_cell.bold() {
                modifier |= Modifier::BOLD;
            }
            if screen_cell.dim() {
                modifier |= Modifier::DIM;
            }
            if screen_cell.italic() {
                modifier |= Modifier::ITALIC;
            }
            if screen_cell.underline() {
                modifier |= Modifier::UNDERLINED;
            }
            if screen_cell.inverse() {
                modifier |= Modifier::REVERSED;
            }
            let fg = map_vt_color(screen_cell.fgcolor());
            let bg = map_vt_color(screen_cell.bgcolor());
            buf_cell.set_style(Style::reset().fg(fg).bg(bg).add_modifier(modifier));

            let link_id = screen_cell.hyperlink_id();
            if link_id != 0 {
                let link = resolved_cache.get(&link_id).cloned().or_else(|| {
                    let link = Rc::new(ResolvedLink::for_pane(
                        pane_id,
                        screen.hyperlink_by_id(link_id)?,
                    ));
                    resolved_cache.insert(link_id, Rc::clone(&link));
                    Some(link)
                });
                if let Some(link) = link {
                    // Outer terminals stamp the wide glyph's hyperlink onto its trailing column.
                    if screen_cell.is_wide() && col + 1 < area.width {
                        links.set(x + 1, y, Some(Rc::clone(&link)));
                    }
                    links.set(x, y, Some(link));
                }
            }
        }
    }
}

fn map_vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Reverses the cells of `area` that `selection`, in `area`-relative cells, covers.
fn highlight_selection(frame: &mut Frame, area: Rect, selection: Selection) {
    let buffer = frame.buffer_mut();
    for row in 0..area.height {
        for col in 0..area.width {
            if !selection.contains(Position::new(col, row)) {
                continue;
            }
            if let Some(cell) = buffer.cell_mut(Position::new(area.x + col, area.y + row)) {
                cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
            }
        }
    }
}

fn render_status(frame: &mut Frame, area: Rect, view: &View) {
    let block = Block::new()
        .borders(Borders::TOP)
        .border_style(Style::new().fg(MUTED));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    render_status_line(frame, inner, view);
}

fn render_status_line(frame: &mut Frame, area: Rect, view: &View) {
    let line = match &view.mode {
        Mode::Prompt { kind, input } => {
            let prefix = format!(" {}: ", kind.label());
            let cursor_x = area.x + (prefix.chars().count() + input.chars().count()) as u16;
            frame.set_cursor_position(Position::new(
                cursor_x.min(area.right().saturating_sub(1)),
                area.y,
            ));
            let mut spans = vec![
                Span::styled(prefix, Style::new().cyan()),
                Span::raw(input.clone()),
            ];
            if let Some(message) = &view.message {
                spans.push(Span::styled(format!("  {message}"), Style::new().red()));
            }
            Line::from(spans)
        }
        Mode::Prefix => Line::from(Span::styled(HINTS.as_str(), Style::new().black().on_cyan())),
        Mode::Help => Line::from(Span::styled(HELP_HINT, Style::new().fg(MUTED))),
        Mode::Confirm { .. } => Line::from(Span::styled(
            " y/enter delete · n/esc keep ",
            Style::new().fg(MUTED),
        )),
        Mode::Resize => {
            let (label, size) = match view.sidebar.position {
                SidebarPosition::Left => ("width", view.sidebar.width),
                SidebarPosition::Bottom => ("height", view.sidebar.width),
            };
            Line::from(vec![
                Span::styled(RESIZE_HINTS.as_str(), Style::new().black().on_cyan()),
                Span::styled(format!("  {label} {size}"), Style::new().cyan()),
            ])
        }
        Mode::Normal => match &view.message {
            Some(message) => Line::from(Span::styled(format!(" {message}"), Style::new().red())),
            None => match view.selected_folder() {
                Some(folder) => Line::from(vec![
                    Span::styled(
                        format!(" folder {} ", folder.name),
                        Style::new().black().on_cyan(),
                    ),
                    Span::styled(
                        "  ctrl-b r rename · x delete (keeps its panes) · c new pane in it",
                        Style::new().cyan(),
                    ),
                ]),
                None if view.scrollback > 0 => Line::from(Span::styled(
                    format!(
                        " scrolled back {} lines · scroll down or type to return",
                        view.scrollback
                    ),
                    Style::new().black().on_yellow(),
                )),
                None => Line::from(Span::styled(HELP_HINT, Style::new().fg(MUTED))),
            },
        },
    };
    frame.render_widget(Paragraph::new(line), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_uses_largest_whole_unit() {
        let format = |secs| format_elapsed(Duration::from_secs(secs));
        assert_eq!(format(0), "0s");
        assert_eq!(format(59), "59s");
        assert_eq!(format(60), "1m");
        assert_eq!(format(3_599), "59m");
        assert_eq!(format(3_600), "1h");
        assert_eq!(format(86_399), "23h");
        assert_eq!(format(86_400 * 3), "3d");
    }

    fn draw_help(width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        let mut links = LinkGrid::default();
        terminal
            .draw(|frame| render_help(frame, frame.area(), &mut links))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn help_lists_every_action_and_fits_tiny_screens() {
        let screen = draw_help(80, 30);
        for (_, rows) in HELP.iter() {
            for (_, action) in rows.iter() {
                assert!(screen.contains(action), "{action} missing from:\n{screen}");
            }
        }
        draw_help(3, 2);
    }

    #[test]
    fn toast_sits_in_the_bottom_right_corner() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 4)).unwrap();
        let mut links = LinkGrid::default();
        terminal
            .draw(|frame| render_toast(frame, frame.area(), "copied", &mut links))
            .unwrap();
        let lines: Vec<String> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(12)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        assert_eq!(
            lines,
            [
                "            ",
                "  ╭────────╮",
                "  │ copied │",
                "  ╰────────╯",
            ]
        );

        // Too small to fit: draws nothing rather than a clipped box.
        terminal
            .draw(|frame| render_toast(frame, Rect::new(0, 0, 6, 4), "copied", &mut links))
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .all(|c| c.symbol() == " ")
        );
    }

    #[test]
    fn selection_reverses_only_the_cells_it_covers() {
        let area = Rect::new(2, 1, 4, 3);
        let selection = Selection {
            anchor: Position::new(3, 0),
            head: Position::new(1, 1),
            dragging: false,
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(8, 5)).unwrap();
        terminal
            .draw(|frame| highlight_selection(frame, area, selection))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let reversed: Vec<(u16, u16)> = (0..5)
            .flat_map(|y| (0..8).map(move |x| (x, y)))
            .filter(|&(x, y)| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(reversed, [(5, 1), (2, 2), (3, 2)]);
    }

    #[test]
    fn sidebar_shows_folders_after_top_level_panes() {
        let pane = |id, folder| PaneInfo {
            id,
            name: format!("p{id}"),
            auto_named: true,
            command: "sh".into(),
            cwd: "/".into(),
            rows: 1,
            cols: 1,
            agent: None,
            status: AgentState::Unknown,
            status_since: 0,
            rule: None,
            folder,
            archived: false,
            agent_session: None,
            agent_args: None,
        };
        let folder = |id, name: &str| FolderInfo {
            id,
            name: name.into(),
            collapsed: false,
        };
        let mut view = View::new(super::super::view::Sidebar::default());
        view.set_panes(
            vec![pane(1, None), pane(2, Some(10)), pane(3, Some(10))],
            vec![folder(10, "backend"), folder(20, "frontend")],
        );
        view.cycle_focus(1);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(16, 6)).unwrap();
        terminal
            .draw(|frame| render_sidebar(frame, frame.area(), &view, 0))
            .unwrap();
        let lines: Vec<String> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(16)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        assert_eq!(
            lines,
            [
                " ○ 1 p1        │",
                "▌▾ backend    2│",
                "  ○ 2 p2       │",
                "  ○ 3 p3       │",
                " ▾ frontend   0│",
                "               │",
            ]
        );
    }

    #[test]
    fn archived_mutes_idle_but_not_blocked() {
        let pane = |id, status, archived| PaneInfo {
            id,
            name: format!("p{id}"),
            auto_named: true,
            command: "claude".into(),
            cwd: "/".into(),
            rows: 1,
            cols: 1,
            agent: Some("claude".into()),
            status,
            status_since: 0,
            rule: None,
            folder: None,
            archived,
            agent_session: None,
            agent_args: None,
        };
        let mut view = View::new(super::super::view::Sidebar::default());
        view.set_panes(
            vec![
                pane(1, AgentState::Idle, false),
                pane(2, AgentState::Idle, true),
                pane(3, AgentState::Blocked, true),
            ],
            vec![],
        );

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(16, 3)).unwrap();
        terminal
            .draw(|frame| render_sidebar(frame, frame.area(), &view, 0))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let icon = |row| {
            let cell = &buffer[(1, row)];
            (cell.symbol().to_owned(), cell.fg)
        };
        assert_eq!(icon(0), ("●".to_owned(), Color::Green));
        assert_eq!(icon(1), ("☾".to_owned(), MUTED));
        assert_eq!(icon(2), ("●".to_owned(), Color::Red));
    }

    /// Verifies that direct vt100 rendering preserves RGB/indexed/default colors, SGR modifiers,
    /// and wide characters without leaving stray diff cells on trailing columns.
    #[test]
    fn render_pane_draws_styles_colors_and_wide_chars_from_vt100_screen() {
        let mut view = View::new(super::super::view::Sidebar::default());
        view.set_panes(
            vec![PaneInfo {
                id: 1,
                name: "p1".into(),
                auto_named: true,
                command: "sh".into(),
                cwd: "/".into(),
                rows: 4,
                cols: 20,
                agent: None,
                status: AgentState::Unknown,
                status_since: 0,
                rule: None,
                folder: None,
                archived: false,
                agent_session: None,
                agent_args: None,
            }],
            vec![],
        );
        view.screen = vt100::Parser::new(crate::non_zero(4), crate::non_zero(20), 0);
        view.screen.process(
            b"\x1b[38;2;12;34;56;48;2;78;90;123mR\
              \x1b[0;38;5;196;48;5;21mI\
              \x1b[0mP\r\n\
              \x1b[1;3;4;7mB\x1b[0;2mD\x1b[0mN\r\n\
              a\xe6\x9e\x84x",
        );

        let area = Rect::new(2, 1, 20, 4);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 6)).unwrap();
        let mut links = LinkGrid::new(24, 6);
        terminal
            .draw(|frame| render_pane(frame, area, &view, &mut links))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let rgb = &buffer[(2, 1)];
        assert_eq!(rgb.symbol(), "R");
        assert_eq!(rgb.fg, Color::Rgb(12, 34, 56));
        assert_eq!(rgb.bg, Color::Rgb(78, 90, 123));

        let indexed = &buffer[(3, 1)];
        assert_eq!(indexed.symbol(), "I");
        assert_eq!(indexed.fg, Color::Indexed(196));
        assert_eq!(indexed.bg, Color::Indexed(21));

        let plain = &buffer[(4, 1)];
        assert_eq!(plain.symbol(), "P");
        assert_eq!(plain.fg, Color::Reset);
        assert_eq!(plain.bg, Color::Reset);
        assert_eq!(plain.modifier, Modifier::empty());

        let styled = &buffer[(2, 2)];
        assert_eq!(styled.symbol(), "B");
        assert_eq!(
            styled.modifier,
            Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED | Modifier::REVERSED
        );

        let dim = &buffer[(3, 2)];
        assert_eq!(dim.symbol(), "D");
        assert_eq!(dim.modifier, Modifier::DIM);

        let normal = &buffer[(4, 2)];
        assert_eq!(normal.symbol(), "N");
        assert_eq!(normal.modifier, Modifier::empty());

        assert_eq!(buffer[(2, 3)].symbol(), "a");
        assert_eq!(buffer[(3, 3)].symbol(), "构");
        assert_eq!(buffer[(4, 3)].symbol(), " ");
        assert_eq!(buffer[(5, 3)].symbol(), "x");

        let empty = ratatui::buffer::Buffer::empty(buffer.area);
        let wide_row_diff: Vec<(u16, &str)> = empty
            .diff(buffer)
            .into_iter()
            .filter(|&(_, y, _)| y == 3)
            .map(|(x, _, cell)| (x, cell.symbol()))
            .collect();
        assert_eq!(wide_row_diff, vec![(2, "a"), (3, "构"), (5, "x")]);

        // A wide glyph at the rightmost column of a narrowed pane area must not
        // overflow into column 0 of the next row during a resize race.
        let narrowed = Rect::new(2, 1, 2, 4);
        let mut narrow_term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(4, 6)).unwrap();
        narrow_term
            .draw(|frame| render_pane(frame, narrowed, &view))
            .unwrap();
        let narrow_buf = narrow_term.backend().buffer();
        assert_eq!(narrow_buf[(2, 3)].symbol(), "a");
        assert_eq!(narrow_buf[(3, 3)].symbol(), " ");
    }
}
