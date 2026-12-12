//! OSC 8 hyperlink tracking and ratatui backend emission.

use std::fmt;
use std::io::Write;
use std::io::{self};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use crossterm::Command;
use crossterm::cursor::Hide;
use crossterm::cursor::MoveTo;
use crossterm::cursor::Show;
use crossterm::execute;
use crossterm::queue;
use crossterm::style::Attribute as CrosstermAttribute;
use crossterm::style::Color as CrosstermColor;
use crossterm::style::Colors as CrosstermColors;
use crossterm::style::Print;
use crossterm::style::SetAttribute;
use crossterm::style::SetBackgroundColor;
use crossterm::style::SetColors;
use crossterm::style::SetForegroundColor;
use crossterm::style::SetUnderlineColor;
use crossterm::terminal::Clear;
use crossterm::terminal::{self};
use ratatui::Frame;
use ratatui::backend::Backend;
use ratatui::backend::ClearType;
use ratatui::backend::WindowSize;
use ratatui::buffer::Buffer;
use ratatui::buffer::Cell;
use ratatui::buffer::CellDiffOption;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Color;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

use crate::protocol::PaneId;

const CLOSE_HYPERLINK_SEQ: &str = "\x1b]8;;\x1b\\";

/// Crossterm command that closes any active OSC 8 hyperlink in the outer terminal.
pub struct CloseHyperlink;

impl Command for CloseHyperlink {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str(CLOSE_HYPERLINK_SEQ)
    }
}

/// An OSC 8 hyperlink with its pane-scoped identifier and target URI.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResolvedLink {
    id: String,
    uri: String,
}

impl ResolvedLink {
    /// Creates a resolved hyperlink from an explicit `id` and `uri`.
    pub fn new(id: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            uri: uri.into(),
        }
    }

    /// Scopes a pane cell's hyperlink identifier to `pane_id` so links never merge across panes.
    pub fn for_pane(pane_id: PaneId, link: &vt100::Hyperlink) -> Self {
        Self::new(format!("p{pane_id}-{}", link.id()), link.uri())
    }

    /// Returns the hyperlink identifier.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the hyperlink target URI.
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

/// Per-cell OSC 8 hyperlink map matching the terminal screen dimensions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkGrid {
    width: u16,
    height: u16,
    cells: Vec<Option<Arc<ResolvedLink>>>,
}

impl LinkGrid {
    /// Creates an empty hyperlink grid of `width` by `height` cells.
    #[cfg(test)]
    pub fn new(width: u16, height: u16) -> Self {
        let len = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            cells: vec![None; len],
        }
    }

    /// Resizes the grid and clears every cell to `None`, reusing existing capacity when possible.
    pub fn resize_clear(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        let len = usize::from(width) * usize::from(height);
        self.cells.clear();
        self.cells.resize(len, None);
    }

    /// Clears every cell in the grid to `None` without changing its dimensions.
    pub fn clear(&mut self) {
        self.cells.fill(None);
    }

    /// Clears all hyperlink entries covering `area`.
    pub fn clear_rect(&mut self, area: Rect) {
        let x_start = area.left().min(self.width);
        let x_end = area.right().min(self.width);
        let y_start = area.top().min(self.height);
        let y_end = area.bottom().min(self.height);
        if x_start >= x_end || y_start >= y_end {
            return;
        }
        let stride = usize::from(self.width);
        for y in y_start..y_end {
            let row_start = usize::from(y) * stride;
            self.cells[row_start + usize::from(x_start)..row_start + usize::from(x_end)].fill(None);
        }
    }

    /// Assigns `link` to cell `(x, y)` if within bounds.
    pub fn set(&mut self, x: u16, y: u16, link: Option<Arc<ResolvedLink>>) {
        if x < self.width && y < self.height {
            let idx = self.index(x, y);
            self.cells[idx] = link;
        }
    }

    /// Returns the hyperlink attached to cell `(x, y)`, if any.
    pub fn get(&self, x: u16, y: u16) -> Option<&ResolvedLink> {
        if x < self.width && y < self.height {
            self.cells[self.index(x, y)].as_deref()
        } else {
            None
        }
    }

    /// Marks cells whose hyperlink changed relative to `previous` with
    /// [`CellDiffOption::AlwaysUpdate`] so ratatui's buffer diff emits link-only updates.
    pub fn mark_changed_cells(&self, previous: &Self, buffer: &mut Buffer) {
        let same_size = self.width == previous.width && self.height == previous.height;
        let area = buffer.area;
        for y in area.top()..area.bottom() {
            let mut x = area.left();
            while x < area.right() {
                let Some(cell) = buffer.cell_mut(Position::new(x, y)) else {
                    x += 1;
                    continue;
                };
                match cell.diff_option {
                    CellDiffOption::Skip => {
                        x += 1;
                    }
                    CellDiffOption::ForcedWidth(width) => {
                        x = x.saturating_add(width.get());
                    }
                    CellDiffOption::AlwaysUpdate => {
                        let cell_width = cell.symbol().width().max(1) as u16;
                        x = x.saturating_add(cell_width);
                    }
                    CellDiffOption::None => {
                        let cell_width = cell.symbol().width().max(1) as u16;
                        let span_end = x.saturating_add(cell_width).min(area.right());
                        let changed = (x..span_end).any(|col| {
                            let prev = if same_size {
                                previous.get(col, y)
                            } else {
                                None
                            };
                            self.get(col, y) != prev
                        });
                        if changed {
                            cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                        }
                        x = x.saturating_add(cell_width);
                    }
                }
            }
        }
    }

    fn index(&self, x: u16, y: u16) -> usize {
        usize::from(y) * usize::from(self.width) + usize::from(x)
    }
}

#[derive(Default)]
struct LinkState {
    prev: LinkGrid,
    next: LinkGrid,
}

/// Shared handle linking a frame's rendered [`LinkGrid`] to [`HyperlinkBackend`].
#[derive(Clone, Default)]
pub struct LinkBuffer {
    state: Arc<Mutex<LinkState>>,
}

impl LinkBuffer {
    /// Renders a frame while collecting its [`LinkGrid`] and marking link-changed buffer cells.
    pub fn render_frame(
        &self,
        frame: &mut Frame,
        render_fn: impl FnOnce(&mut Frame, &mut LinkGrid),
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let area = frame.area();
        state.next.resize_clear(area.right(), area.bottom());
        render_fn(frame, &mut state.next);
        let LinkState { prev, next } = &*state;
        next.mark_changed_cells(prev, frame.buffer_mut());
    }
}

/// Ratatui [`Backend`] writing Crossterm escape sequences plus OSC 8 hyperlinks.
pub struct HyperlinkBackend<W: Write> {
    writer: W,
    links: LinkBuffer,
    fixed_size: Option<Size>,
}

impl<W: Write> HyperlinkBackend<W> {
    /// Creates a new backend writing to `writer` and querying the live terminal for size.
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            links: LinkBuffer::default(),
            fixed_size: None,
        }
    }

    /// Creates a new backend with a fixed terminal size for headless tests.
    #[cfg(test)]
    pub fn with_size(writer: W, width: u16, height: u16) -> Self {
        Self {
            writer,
            links: LinkBuffer::default(),
            fixed_size: Some(Size::new(width, height)),
        }
    }

    /// Returns a reference to the underlying writer.
    #[cfg(test)]
    pub fn writer(&self) -> &W {
        &self.writer
    }

    /// Returns a cloned handle to the shared [`LinkBuffer`].
    pub fn link_buffer(&self) -> LinkBuffer {
        self.links.clone()
    }
}

impl<W: Write> Backend for HyperlinkBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut state = self
            .links
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut fg = Color::Reset;
        let mut bg = Color::Reset;
        let mut underline_color = Color::Reset;
        let mut modifier = Modifier::empty();
        let mut last_pos: Option<Position> = None;
        let mut active_link: Option<&ResolvedLink> = None;

        let write_result = (|| -> io::Result<()> {
            for (x, y, cell) in content {
                let desired_link = state.next.get(x, y);
                if desired_link != active_link {
                    active_link =
                        write_hyperlink_transition(&mut self.writer, active_link, desired_link)?;
                }

                if !matches!(last_pos, Some(p) if x == p.x + 1 && y == p.y) {
                    queue!(self.writer, MoveTo(x, y))?;
                }
                last_pos = Some(Position { x, y });

                if cell.modifier != modifier {
                    queue_modifier_diff(&mut self.writer, modifier, cell.modifier)?;
                    modifier = cell.modifier;
                }
                if cell.fg != fg || cell.bg != bg {
                    queue!(
                        self.writer,
                        SetColors(CrosstermColors::new(
                            to_crossterm_color(cell.fg),
                            to_crossterm_color(cell.bg),
                        ))
                    )?;
                    fg = cell.fg;
                    bg = cell.bg;
                }
                if cell.underline_color != underline_color {
                    queue!(
                        self.writer,
                        SetUnderlineColor(to_crossterm_color(cell.underline_color))
                    )?;
                    underline_color = cell.underline_color;
                }

                queue!(self.writer, Print(cell.symbol()))?;
            }

            if active_link.is_some() {
                queue!(self.writer, CloseHyperlink)?;
            }

            queue!(
                self.writer,
                SetForegroundColor(CrosstermColor::Reset),
                SetBackgroundColor(CrosstermColor::Reset),
                SetUnderlineColor(CrosstermColor::Reset),
                SetAttribute(CrosstermAttribute::Reset),
            )
        })();

        if write_result.is_ok() {
            let LinkState { prev, next } = &mut *state;
            std::mem::swap(prev, next);
            next.clear();
        }
        write_result
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        execute!(self.writer, Hide)
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        execute!(self.writer, Show)
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        crossterm::cursor::position()
            .map(|(x, y)| Position { x, y })
            .map_err(io::Error::other)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let Position { x, y } = position.into();
        execute!(self.writer, MoveTo(x, y))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.links
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prev
            .clear();
        execute!(
            self.writer,
            CloseHyperlink,
            Clear(match clear_type {
                ClearType::All => crossterm::terminal::ClearType::All,
                ClearType::AfterCursor => crossterm::terminal::ClearType::FromCursorDown,
                ClearType::BeforeCursor => crossterm::terminal::ClearType::FromCursorUp,
                ClearType::CurrentLine => crossterm::terminal::ClearType::CurrentLine,
                ClearType::UntilNewLine => crossterm::terminal::ClearType::UntilNewLine,
            })
        )
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        for _ in 0..n {
            queue!(self.writer, Print("\n"))?;
        }
        self.writer.flush()
    }

    fn size(&self) -> io::Result<Size> {
        if let Some(size) = self.fixed_size {
            return Ok(size);
        }
        let (width, height) = terminal::size()?;
        Ok(Size { width, height })
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        if let Some(size) = self.fixed_size {
            return Ok(WindowSize {
                columns_rows: size,
                pixels: Size::ZERO,
            });
        }
        let crossterm::terminal::WindowSize {
            columns,
            rows,
            width,
            height,
        } = terminal::window_size()?;
        Ok(WindowSize {
            columns_rows: Size {
                width: columns,
                height: rows,
            },
            pixels: Size { width, height },
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn write_hyperlink_transition<'a, W: Write>(
    writer: &mut W,
    current: Option<&'a ResolvedLink>,
    desired: Option<&'a ResolvedLink>,
) -> io::Result<Option<&'a ResolvedLink>> {
    match desired {
        Some(link) => {
            if !link.uri().chars().any(|c| !c.is_control()) {
                if current.is_some() {
                    queue!(writer, CloseHyperlink)?;
                }
                return Ok(None);
            }
            write_open_hyperlink(writer, link)?;
            Ok(Some(link))
        }
        None => {
            if current.is_some() {
                queue!(writer, CloseHyperlink)?;
            }
            Ok(None)
        }
    }
}

fn write_open_hyperlink<W: Write>(writer: &mut W, link: &ResolvedLink) -> io::Result<()> {
    writer.write_all(b"\x1b]8;")?;
    if link
        .id()
        .chars()
        .any(|c| !c.is_control() && c != ';' && c != ':')
    {
        writer.write_all(b"id=")?;
        write_sanitized(writer, link.id(), |c| {
            !c.is_control() && c != ';' && c != ':'
        })?;
    }
    writer.write_all(b";")?;
    write_sanitized(writer, link.uri(), |c| !c.is_control())?;
    writer.write_all(b"\x1b\\")
}

fn write_sanitized<W: Write>(
    writer: &mut W,
    text: &str,
    keep: impl Fn(char) -> bool,
) -> io::Result<()> {
    if text.chars().all(&keep) {
        return writer.write_all(text.as_bytes());
    }
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        if keep(ch) {
            writer.write_all(ch.encode_utf8(&mut buf).as_bytes())?;
        }
    }
    Ok(())
}

fn to_crossterm_color(color: Color) -> CrosstermColor {
    match color {
        Color::Reset => CrosstermColor::Reset,
        Color::Black => CrosstermColor::Black,
        Color::Red => CrosstermColor::DarkRed,
        Color::Green => CrosstermColor::DarkGreen,
        Color::Yellow => CrosstermColor::DarkYellow,
        Color::Blue => CrosstermColor::DarkBlue,
        Color::Magenta => CrosstermColor::DarkMagenta,
        Color::Cyan => CrosstermColor::DarkCyan,
        Color::Gray => CrosstermColor::Grey,
        Color::DarkGray => CrosstermColor::DarkGrey,
        Color::LightRed => CrosstermColor::Red,
        Color::LightGreen => CrosstermColor::Green,
        Color::LightBlue => CrosstermColor::Blue,
        Color::LightYellow => CrosstermColor::Yellow,
        Color::LightMagenta => CrosstermColor::Magenta,
        Color::LightCyan => CrosstermColor::Cyan,
        Color::White => CrosstermColor::White,
        Color::Indexed(i) => CrosstermColor::AnsiValue(i),
        Color::Rgb(r, g, b) => CrosstermColor::Rgb { r, g, b },
    }
}

fn queue_modifier_diff<W: Write>(writer: &mut W, from: Modifier, to: Modifier) -> io::Result<()> {
    let removed = from - to;
    if removed.contains(Modifier::REVERSED) {
        queue!(writer, SetAttribute(CrosstermAttribute::NoReverse))?;
    }

    let reset_intensity = removed.contains(Modifier::BOLD) || removed.contains(Modifier::DIM);
    if reset_intensity {
        queue!(writer, SetAttribute(CrosstermAttribute::NormalIntensity))?;
        if to.contains(Modifier::DIM) {
            queue!(writer, SetAttribute(CrosstermAttribute::Dim))?;
        }
        if to.contains(Modifier::BOLD) {
            queue!(writer, SetAttribute(CrosstermAttribute::Bold))?;
        }
    }

    if removed.contains(Modifier::ITALIC) {
        queue!(writer, SetAttribute(CrosstermAttribute::NoItalic))?;
    }
    if removed.contains(Modifier::UNDERLINED) {
        queue!(writer, SetAttribute(CrosstermAttribute::NoUnderline))?;
    }
    if removed.contains(Modifier::CROSSED_OUT) {
        queue!(writer, SetAttribute(CrosstermAttribute::NotCrossedOut))?;
    }
    if removed.contains(Modifier::HIDDEN) {
        queue!(writer, SetAttribute(CrosstermAttribute::NoHidden))?;
    }
    if removed.contains(Modifier::SLOW_BLINK) || removed.contains(Modifier::RAPID_BLINK) {
        queue!(writer, SetAttribute(CrosstermAttribute::NoBlink))?;
    }

    let added = to - from;
    if added.contains(Modifier::REVERSED) {
        queue!(writer, SetAttribute(CrosstermAttribute::Reverse))?;
    }
    if added.contains(Modifier::BOLD) && !reset_intensity {
        queue!(writer, SetAttribute(CrosstermAttribute::Bold))?;
    }
    if added.contains(Modifier::ITALIC) {
        queue!(writer, SetAttribute(CrosstermAttribute::Italic))?;
    }
    if added.contains(Modifier::UNDERLINED) {
        queue!(writer, SetAttribute(CrosstermAttribute::Underlined))?;
    }
    if added.contains(Modifier::DIM) && !reset_intensity {
        queue!(writer, SetAttribute(CrosstermAttribute::Dim))?;
    }
    if added.contains(Modifier::CROSSED_OUT) {
        queue!(writer, SetAttribute(CrosstermAttribute::CrossedOut))?;
    }
    if added.contains(Modifier::HIDDEN) {
        queue!(writer, SetAttribute(CrosstermAttribute::Hidden))?;
    }
    if added.contains(Modifier::SLOW_BLINK) {
        queue!(writer, SetAttribute(CrosstermAttribute::SlowBlink))?;
    }
    if added.contains(Modifier::RAPID_BLINK) {
        queue!(writer, SetAttribute(CrosstermAttribute::RapidBlink))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;
    use std::time::Duration;
    use std::time::SystemTime;

    use ratatui::Terminal;

    use super::*;
    use crate::client::render;
    use crate::client::view::Mode;
    use crate::client::view::Sidebar;
    use crate::client::view::Toast;
    use crate::client::view::View;
    use crate::client::view::areas;
    use crate::detect::AgentState;
    use crate::protocol::PaneInfo;
    use crate::protocol::PaneState;

    fn nz(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }

    fn make_pane(id: PaneId, state: PaneState) -> PaneInfo {
        PaneInfo {
            id,
            name: format!("p{id}"),
            auto_named: true,
            command: "sh".into(),
            cwd: "/".into(),
            rows: 10,
            cols: 40,
            agent: None,
            status: AgentState::Unknown,
            status_since: 0,
            rule: None,
            folder: None,
            state,
            agent_session: None,
            agent_args: None,
            resume_command: None,
        }
    }

    fn draw_view(
        terminal: &mut Terminal<HyperlinkBackend<Vec<u8>>>,
        links: &LinkBuffer,
        view: &View,
        now: SystemTime,
    ) {
        terminal
            .draw(|frame| {
                links.render_frame(frame, |frame, grid| {
                    render::render(frame, view, now, grid);
                });
            })
            .unwrap();
    }

    /// Verifies that wrapped OSC 8 hyperlinks keep one shared id and full URI across rows
    /// beside a left sidebar, close before non-linked cells, and close at frame end.
    #[test]
    fn wrapped_osc8_beside_left_sidebar_preserves_id_and_closes_cleanly() {
        let width = 40;
        let height = 6;
        let sidebar = Sidebar::new(16);
        let screen_rect = Rect::new(0, 0, width, height);
        let layout = areas(screen_rect, &sidebar);
        assert!(layout.pane.x > 0, "expected left sidebar offset");

        let mut view = View::new(sidebar);
        view.set_panes(vec![make_pane(1, PaneState::Active)], vec![]);
        view.screen_pane = Some(1);
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);

        let uri = "https://github.com/jfaro/aterm/pull/42";
        // Wrap a 30-char link across two rows inside the 24-column pane.
        let label = "https://github.com/jfaro/aterm";
        view.screen
            .process(format!("\x1b]8;id=wrap7;{uri}\x1b\\{label}\x1b]8;;\x1b\\").as_bytes());

        let backend = HyperlinkBackend::with_size(Vec::new(), width, height);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);

        let emitted = terminal.backend().writer().clone();
        let mut outer = vt100::Parser::new(nz(height), nz(width), 0);
        outer.process(&emitted);

        assert_eq!(outer.screen().active_hyperlink(), None);
        let expected = vt100::Hyperlink {
            id: "p1-wrap7".into(),
            uri: uri.into(),
        };

        // Sidebar columns on both rows must have zero hyperlink bleed.
        for row in 0..height {
            for col in 0..layout.sidebar.right() {
                assert_eq!(
                    outer.screen().hyperlink(row, col),
                    None,
                    "sidebar cell ({row}, {col}) must not have a hyperlink"
                );
            }
        }

        // First row of the pane is filled with the first `pane.width` chars of the link.
        let pane_w = layout.pane.width;
        for col in 0..pane_w {
            assert_eq!(
                outer.screen().hyperlink(0, layout.pane.x + col),
                Some(&expected),
                "missing hyperlink on row 0 col {col}"
            );
        }
        // Wrapped continuation on row 1 holds the remaining chars with the exact same id.
        let rem = label.len() as u16 - pane_w;
        for col in 0..rem {
            assert_eq!(
                outer.screen().hyperlink(1, layout.pane.x + col),
                Some(&expected),
                "missing hyperlink on wrapped row 1 col {col}"
            );
        }
        assert_eq!(outer.screen().hyperlink(1, layout.pane.x + rem), None);
    }

    /// Verifies that a link-only change with identical symbol and colors triggers a redraw
    /// via `AlwaysUpdate`, updating the URL and then clearing it on removal.
    #[test]
    fn link_only_change_and_removal_emit_updates() {
        let width = 30;
        let height = 5;
        let mut sidebar = Sidebar::new(16);
        sidebar.visible = false;

        let mut view = View::new(sidebar);
        view.set_panes(vec![make_pane(1, PaneState::Active)], vec![]);
        view.screen_pane = Some(1);
        let layout = areas(Rect::new(0, 0, width, height), &view.sidebar);
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);

        let backend = HyperlinkBackend::with_size(Vec::new(), width, height);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();
        let mut outer = vt100::Parser::new(nz(height), nz(width), 0);

        // Frame 1: "click me" (including space) linked to URL A.
        view.screen
            .process(b"\x1b]8;id=a;https://a.example\x1b\\click me\x1b]8;;\x1b\\");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        let frame1_len = terminal.backend().writer().len();
        outer.process(terminal.backend().writer());
        for col in 0..8 {
            assert_eq!(
                outer.screen().hyperlink(0, col),
                Some(&vt100::Hyperlink {
                    id: "p1-a".into(),
                    uri: "https://a.example".into(),
                }),
                "frame 1 mismatch at col {col}"
            );
        }

        // Frame 2: exact same text and colors, different URL B.
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);
        view.screen
            .process(b"\x1b]8;id=b;https://b.example\x1b\\click me\x1b]8;;\x1b\\");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&terminal.backend().writer()[frame1_len..]);
        let frame2_len = terminal.backend().writer().len();
        for col in 0..8 {
            assert_eq!(
                outer.screen().hyperlink(0, col),
                Some(&vt100::Hyperlink {
                    id: "p1-b".into(),
                    uri: "https://b.example".into(),
                }),
                "frame 2 mismatch at col {col}"
            );
        }

        // Frame 3: exact same text and colors, hyperlink removed.
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);
        view.screen.process(b"click me");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&terminal.backend().writer()[frame2_len..]);
        for col in 0..8 {
            assert_eq!(
                outer.screen().hyperlink(0, col),
                None,
                "frame 3 should have cleared hyperlink at col {col}"
            );
        }
        assert_eq!(outer.screen().active_hyperlink(), None);
    }

    /// Verifies that wide characters inside a hyperlink preserve `CellDiffOption::Skip` on
    /// trailing cells and emit valid OSC 8 without duplicating characters.
    #[test]
    fn wide_character_in_hyperlink_preserves_skip_and_renders_once() {
        // Direct LinkGrid::mark_changed_cells test with an explicit Skip trailing cell.
        let mut prev = LinkGrid::new(4, 1);
        let mut next = LinkGrid::new(4, 1);
        let link = Arc::new(ResolvedLink::new("p1-w", "https://wide.example"));
        next.set(0, 0, Some(Arc::clone(&link)));
        next.set(1, 0, Some(Arc::clone(&link)));

        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        buf[(0, 0)].set_symbol("构");
        buf[(1, 0)].set_diff_option(CellDiffOption::Skip);
        buf[(2, 0)].set_symbol("x");

        next.mark_changed_cells(&prev, &mut buf);
        assert_eq!(buf[(0, 0)].diff_option, CellDiffOption::AlwaysUpdate);
        assert_eq!(buf[(1, 0)].diff_option, CellDiffOption::Skip);
        assert_eq!(buf[(2, 0)].diff_option, CellDiffOption::None);

        // Switching link on wide char when previous also had a different link keeps Skip intact.
        prev.set(
            0,
            0,
            Some(Arc::new(ResolvedLink::new("p1-old", "https://old.example"))),
        );
        prev.set(
            1,
            0,
            Some(Arc::new(ResolvedLink::new("p1-old", "https://old.example"))),
        );
        buf[(0, 0)].set_diff_option(CellDiffOption::None);
        buf[(1, 0)].set_diff_option(CellDiffOption::Skip);
        next.mark_changed_cells(&prev, &mut buf);
        assert_eq!(buf[(0, 0)].diff_option, CellDiffOption::AlwaysUpdate);
        assert_eq!(buf[(1, 0)].diff_option, CellDiffOption::Skip);

        // Full render + HyperlinkBackend round-trip for a linked wide character.
        let width = 20;
        let height = 4;
        let mut sidebar = Sidebar::new(16);
        sidebar.visible = false;
        let mut view = View::new(sidebar);
        view.set_panes(vec![make_pane(1, PaneState::Active)], vec![]);
        view.screen_pane = Some(1);
        let layout = areas(Rect::new(0, 0, width, height), &view.sidebar);
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);
        view.screen
            .process("a\x1b]8;id=cjk;https://cjk.example\x1b\\构\x1b]8;;\x1b\\z".as_bytes());

        let backend = HyperlinkBackend::with_size(Vec::new(), width, height);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);

        let mut outer = vt100::Parser::new(nz(height), nz(width), 0);
        outer.process(terminal.backend().writer());

        assert_eq!(outer.screen().cell(0, 0).unwrap().contents(), "a");
        assert_eq!(outer.screen().cell(0, 1).unwrap().contents(), "构");
        assert!(outer.screen().cell(0, 1).unwrap().is_wide());
        assert!(outer.screen().cell(0, 2).unwrap().is_wide_continuation());
        assert_eq!(outer.screen().cell(0, 3).unwrap().contents(), "z");
        assert_eq!(outer.screen().hyperlink(0, 0), None);
        assert_eq!(
            outer.screen().hyperlink(0, 1),
            Some(&vt100::Hyperlink {
                id: "p1-cjk".into(),
                uri: "https://cjk.example".into(),
            })
        );
        assert_eq!(outer.screen().hyperlink(0, 3), None);
        assert_eq!(outer.screen().active_hyperlink(), None);

        // Replacing the linked wide char (default style) with a narrow char clears both columns.
        let frame1_len = terminal.backend().writer().len();
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);
        view.screen.process(b"ab z");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&terminal.backend().writer()[frame1_len..]);
        for col in 0..4 {
            assert_eq!(
                outer.screen().hyperlink(0, col),
                None,
                "shrinking wide char must clear hyperlink at col {col}"
            );
        }
    }

    /// Verifies that clearing the terminal resets previous link state so linked blank cells
    /// are redrawn with OSC 8 on the next frame.
    #[test]
    fn clear_resets_previous_links_for_linked_spaces() {
        let width = 12;
        let height = 2;
        let backend = HyperlinkBackend::with_size(Vec::new(), width, height);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();
        let link = Arc::new(ResolvedLink::new("p1-sp", "https://space.example"));

        let draw_space_link = |terminal: &mut Terminal<HyperlinkBackend<Vec<u8>>>| {
            terminal
                .draw(|frame| {
                    links.render_frame(frame, |frame, grid| {
                        frame.buffer_mut()[(0, 0)].set_symbol(" ");
                        grid.set(0, 0, Some(Arc::clone(&link)));
                    });
                })
                .unwrap();
        };

        let mut outer = vt100::Parser::new(nz(height), nz(width), 0);
        draw_space_link(&mut terminal);
        let after_first = terminal.backend().writer().len();
        outer.process(terminal.backend().writer());
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::uri),
            Some("https://space.example")
        );

        // Simulate a fullscreen resize clear (calls clear_region(All) and resets back buffer).
        terminal.resize(Rect::new(0, 0, width, height)).unwrap();
        draw_space_link(&mut terminal);
        outer.process(&terminal.backend().writer()[after_first..]);
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::uri),
            Some("https://space.example")
        );
    }

    /// Verifies that overlays (toast, help modal, confirm dialog, archived card, sidebar,
    /// status bar) clear underlying pane links over their areas.
    #[test]
    fn overlays_and_chrome_clear_underlying_pane_links() {
        let width = 80;
        let height = 24;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let sidebar = Sidebar::new(20);
        let layout = areas(Rect::new(0, 0, width, height), &sidebar);

        let fill_linked_pane = |view: &mut View| {
            view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);
            let line = "X".repeat(usize::from(layout.pane.width));
            let mut seq = String::from("\x1b]8;id=bg;https://bg.example\x1b\\");
            for r in 0..layout.pane.height {
                seq.push_str(&format!("\x1b[{};1H{line}", r + 1));
            }
            seq.push_str("\x1b]8;;\x1b\\");
            view.screen.process(seq.as_bytes());
        };

        let render_to_outer = |view: &View| -> vt100::Parser {
            let backend = HyperlinkBackend::with_size(Vec::new(), width, height);
            let links = backend.link_buffer();
            let mut terminal = Terminal::new(backend).unwrap();
            draw_view(&mut terminal, &links, view, now);
            let mut outer = vt100::Parser::new(nz(height), nz(width), 0);
            outer.process(terminal.backend().writer());
            assert_eq!(outer.screen().active_hyperlink(), None);
            outer
        };

        // 1. Toast in bottom-right corner of pane, plus sidebar & status bar.
        let mut view = View::new(Sidebar::new(20));
        view.set_panes(vec![make_pane(1, PaneState::Active)], vec![]);
        view.screen_pane = Some(1);
        fill_linked_pane(&mut view);
        view.toast = Some(Toast {
            text: "copied".into(),
            until: now + Duration::from_secs(5),
        });
        let outer = render_to_outer(&view);
        // Sidebar and status bar must have no links.
        for y in layout.sidebar.top()..layout.sidebar.bottom() {
            for x in layout.sidebar.left()..layout.sidebar.right() {
                assert_eq!(outer.screen().hyperlink(y, x), None);
            }
        }
        for y in layout.status.top()..layout.status.bottom() {
            for x in layout.status.left()..layout.status.right() {
                assert_eq!(outer.screen().hyperlink(y, x), None);
            }
        }
        // Toast occupies bottom-right 10x3 of pane; its cells must have no links, while
        // top-left of pane remains linked.
        let toast_w = "copied".len() as u16 + 4;
        let toast_h = 3;
        for y in (layout.pane.bottom() - toast_h)..layout.pane.bottom() {
            for x in (layout.pane.right() - toast_w)..layout.pane.right() {
                assert_eq!(
                    outer.screen().hyperlink(y, x),
                    None,
                    "toast cell ({x}, {y}) leaked underlying hyperlink"
                );
            }
        }
        assert!(
            outer
                .screen()
                .hyperlink(layout.pane.y, layout.pane.x)
                .is_some()
        );

        // 2. Help modal centered over the screen clears links in its popup area.
        view.toast = None;
        view.mode = Mode::Help;
        let outer = render_to_outer(&view);
        assert_eq!(outer.screen().hyperlink(height / 2, width / 2), None);

        // 3. Confirm modal backdrop hides the entire screen: zero links anywhere.
        view.mode = Mode::Confirm {
            folder: 1,
            name: "work".into(),
        };
        let outer = render_to_outer(&view);
        for y in 0..height {
            for x in 0..width {
                assert_eq!(outer.screen().hyperlink(y, x), None);
            }
        }

        // 4. Archived pane clears the entire pane area: zero links anywhere.
        view.mode = Mode::Normal;
        view.set_panes(vec![make_pane(1, PaneState::Archived)], vec![]);
        let outer = render_to_outer(&view);
        for y in 0..height {
            for x in 0..width {
                assert_eq!(outer.screen().hyperlink(y, x), None);
            }
        }
    }

    /// Verifies that switching between panes changes the pane-scoped id (`p1-...` vs `p2-...`)
    /// even when text and raw OSC 8 parameters are identical.
    #[test]
    fn pane_switch_scopes_hyperlink_ids_per_pane() {
        let width = 30;
        let height = 5;
        let mut sidebar = Sidebar::new(16);
        sidebar.visible = false;
        let layout = areas(Rect::new(0, 0, width, height), &sidebar);

        let mut view = View::new(sidebar);
        view.set_panes(
            vec![
                make_pane(1, PaneState::Active),
                make_pane(2, PaneState::Active),
            ],
            vec![],
        );
        view.screen = vt100::Parser::new(nz(layout.pane.height), nz(layout.pane.width), 0);
        view.screen
            .process(b"\x1b]8;id=same;https://example.com\x1b\\link\x1b]8;;\x1b\\");
        view.screen_pane = Some(1);

        let backend = HyperlinkBackend::with_size(Vec::new(), width, height);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();
        let mut outer = vt100::Parser::new(nz(height), nz(width), 0);

        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        let frame1_len = terminal.backend().writer().len();
        outer.process(terminal.backend().writer());
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::id),
            Some("p1-same")
        );

        // Switch to pane 2 with identical text and raw id=same.
        view.focused = Some(2);
        view.screen_pane = Some(2);
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&terminal.backend().writer()[frame1_len..]);
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::id),
            Some("p2-same")
        );
    }

    /// Verifies defense-in-depth sanitization strips control bytes and parameter separators
    /// before writing OSC 8 to the outer terminal.
    #[test]
    fn backend_sanitizes_control_bytes_at_write_boundary() {
        let backend = HyperlinkBackend::with_size(Vec::new(), 10, 2);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();

        let dirty = Arc::new(ResolvedLink::new(
            "p1-\x1b[31m;bad:\x07id\n",
            "https://example.com/\x1b]0;pwn\x07path\nok;q=1",
        ));
        let control_only_uri = Arc::new(ResolvedLink::new("p1-empty", "\x1b\x07\n"));

        terminal
            .draw(|frame| {
                links.render_frame(frame, |frame, grid| {
                    frame.buffer_mut()[(0, 0)].set_symbol("A");
                    grid.set(0, 0, Some(Arc::clone(&dirty)));
                    frame.buffer_mut()[(1, 0)].set_symbol("B");
                    grid.set(1, 0, Some(Arc::clone(&control_only_uri)));
                });
            })
            .unwrap();

        let emitted = String::from_utf8(terminal.backend().writer().clone()).unwrap();
        assert!(
            emitted.contains("\x1b]8;id=p1-[31mbadid;https://example.com/]0;pwnpathok;q=1\x1b\\"),
            "unexpected OSC 8 emission: {emitted:?}"
        );
        assert!(!emitted.contains('\x07'));
        assert!(!emitted.contains('\n'));

        let mut outer = vt100::Parser::new(nz(2), nz(10), 0);
        outer.process(emitted.as_bytes());
        assert_eq!(
            outer.screen().hyperlink(0, 0),
            Some(&vt100::Hyperlink {
                id: "p1-[31mbadid".into(),
                uri: "https://example.com/]0;pwnpathok;q=1".into(),
            })
        );
        assert_eq!(outer.screen().hyperlink(0, 1), None);
        assert_eq!(outer.screen().active_hyperlink(), None);
    }

    /// Verifies end-to-end OpenCode/OpenTUI wrapped OSC 8 output (with `paddingLeft=3`,
    /// explicit CUP, shared `id=65598`, and concealed Markdown `[label](url)`) through
    /// server `vt100` -> `state_formatted()` -> client `vt100` -> `render::render` (with
    /// left sidebar visible) -> `HyperlinkBackend` -> outer `vt100` simulating iTerm2.
    #[test]
    fn opencode_wrapped_osc8_end_to_end_through_sidebar_to_outer_terminal() {
        let total_w = 80;
        let total_h = 12;
        let sidebar = Sidebar::new(24);
        let layout = areas(Rect::new(0, 0, total_w, total_h), &sidebar);
        let pane_w = layout.pane.width;
        let pane_h = layout.pane.height;
        assert_eq!(layout.pane.x, 24);
        assert_eq!(pane_w, 56);

        let full_uri = "https://github.com/jfaro/aterm/pull/99/files#diff-1234567890abcdef";
        let row1_seg = "https://github.com/jfaro/aterm/pull/99/files#diff-"; // 50 chars
        let row2_seg = "1234567890abcdef"; // 16 chars
        let row3_seg = "Open PR diff"; // Markdown concealed [label](url)
        let pad = 3_u16; // paddingLeft=3 (1-indexed col 4)

        // 1. Server-side vt100 receives OpenCode/OpenTUI explicit CUP + shared id=65598.
        let mut server = vt100::Parser::new(nz(pane_h), nz(pane_w), 0);
        let opencode_bytes = format!(
            "\x1b[1;{}H\x1b]8;id=65598;{full_uri}\x1b\\{row1_seg}\x1b]8;;\x1b\\\
             \x1b[2;{}H\x1b]8;id=65598;{full_uri}\x1b\\{row2_seg}\x1b]8;;\x1b\\\
             \x1b[3;{}H\x1b]8;id=65598;{full_uri}\x1b\\{row3_seg}\x1b]8;;\x1b\\",
            pad + 1,
            pad + 1,
            pad + 1,
        );
        server.process(opencode_bytes.as_bytes());

        // 2. Server serializes via state_formatted() (exact path used by pane.read ANSI).
        let ansi = server.screen().state_formatted();

        // 3. Client parses ANSI snapshot into View::screen.
        let mut view = View::new(sidebar);
        view.set_panes(vec![make_pane(7, PaneState::Active)], vec![]);
        view.screen_pane = Some(7);
        view.screen = vt100::Parser::new(nz(pane_h), nz(pane_w), 0);
        view.screen.process(ansi.as_bytes());

        // 4. Client renders full UI (with left sidebar visible) through HyperlinkBackend.
        let backend = HyperlinkBackend::with_size(Vec::new(), total_w, total_h);
        let links = backend.link_buffer();
        let mut terminal = Terminal::new(backend).unwrap();
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);

        // 5. Outer terminal (simulated iTerm2) parses emitted bytes.
        let mut outer = vt100::Parser::new(nz(total_h), nz(total_w), 0);
        outer.process(terminal.backend().writer());

        assert_eq!(outer.screen().active_hyperlink(), None);
        let expected = vt100::Hyperlink {
            id: "p7-65598".into(),
            uri: full_uri.into(),
        };

        // Zero bleed into left sidebar or left padding columns.
        for row in 0..total_h {
            for col in 0..layout.sidebar.right() {
                assert_eq!(
                    outer.screen().hyperlink(row, col),
                    None,
                    "sidebar cell ({row}, {col}) must not have a hyperlink"
                );
            }
        }

        // Every cell across rows 0, 1, 2 (1-indexed rows 1, 2, 3) resolves to full_uri + p7-65598.
        for (row, seg) in [(0_u16, row1_seg), (1_u16, row2_seg), (2_u16, row3_seg)] {
            for col in 0..pad {
                assert_eq!(
                    outer.screen().hyperlink(row, layout.pane.x + col),
                    None,
                    "left padding cell ({row}, {col}) must not have a hyperlink"
                );
            }
            for (i, ch) in seg.chars().enumerate() {
                let x = layout.pane.x + pad + i as u16;
                assert_eq!(
                    outer.screen().cell(row, x).unwrap().contents(),
                    ch.to_string(),
                    "text mismatch at ({row}, {x})"
                );
                assert_eq!(
                    outer.screen().hyperlink(row, x),
                    Some(&expected),
                    "hyperlink mismatch at ({row}, {x})"
                );
            }
            let after_x = layout.pane.x + pad + seg.len() as u16;
            if after_x < total_w {
                assert_eq!(
                    outer.screen().hyperlink(row, after_x),
                    None,
                    "trailing cell ({row}, {after_x}) must not have a hyperlink"
                );
            }
        }
    }
}
