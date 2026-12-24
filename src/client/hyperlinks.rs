//! OSC 8 hyperlink tracking and ratatui backend emission.

use std::cell::RefCell;
use std::fmt;
use std::io::Write;
use std::io::{self};
use std::rc::Rc;

use crossterm::Command;
use crossterm::execute;
use crossterm::queue;
use ratatui::Frame;
use ratatui::backend::Backend;
use ratatui::backend::ClearType;
use ratatui::backend::CrosstermBackend;
use ratatui::backend::WindowSize;
use ratatui::buffer::Buffer;
use ratatui::buffer::Cell;
use ratatui::buffer::CellDiffOption;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use unicode_width::UnicodeWidthStr;

use crate::protocol::PaneId;

/// Crossterm command that closes any active OSC 8 hyperlink in the outer terminal.
pub struct CloseHyperlink;

impl Command for CloseHyperlink {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b]8;;\x1b\\")
    }
}

/// An OSC 8 hyperlink with its pane-scoped identifier and target URI.
///
/// Built exclusively from a validated [`vt100::Hyperlink`], so `id` holds no
/// control bytes, `;`, or `:` and `uri` holds no control bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLink {
    id: String,
    uri: String,
}

impl ResolvedLink {
    /// Scopes a pane cell's hyperlink identifier to `pane_id` so links never merge across panes.
    pub fn for_pane(pane_id: PaneId, link: &vt100::Hyperlink) -> Self {
        Self {
            id: format!("p{pane_id}-{}", link.id()),
            uri: link.uri().to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CellLink {
    Direct(Rc<ResolvedLink>),
    Continuation(Rc<ResolvedLink>),
}

impl CellLink {
    fn link(&self) -> &Rc<ResolvedLink> {
        match self {
            Self::Direct(link) | Self::Continuation(link) => link,
        }
    }
}

/// Per-cell OSC 8 hyperlink map matching the terminal screen dimensions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkGrid {
    width: u16,
    height: u16,
    cells: Vec<Option<CellLink>>,
}

impl LinkGrid {
    #[cfg(test)]
    pub fn new(width: u16, height: u16) -> Self {
        let len = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            cells: vec![None; len],
        }
    }

    fn resize_clear(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        let len = usize::from(width) * usize::from(height);
        self.cells.clear();
        self.cells.resize(len, None);
    }

    fn clear(&mut self) {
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

    /// Assigns a direct hyperlink to cell `(x, y)` if within bounds.
    pub fn set(&mut self, x: u16, y: u16, link: Option<Rc<ResolvedLink>>) {
        if x < self.width && y < self.height {
            let idx = self.index(x, y);
            self.cells[idx] = link.map(CellLink::Direct);
        }
    }

    /// Records the trailing column of a linked wide glyph so overwriting it with a
    /// narrow cell and a linked space still forces the outer terminal to repaint it.
    pub fn set_continuation(&mut self, x: u16, y: u16, link: Rc<ResolvedLink>) {
        if x < self.width && y < self.height {
            let idx = self.index(x, y);
            self.cells[idx] = Some(CellLink::Continuation(link));
        }
    }

    fn get_entry(&self, x: u16, y: u16) -> Option<&CellLink> {
        if x < self.width && y < self.height {
            self.cells[self.index(x, y)].as_ref()
        } else {
            None
        }
    }

    fn get(&self, x: u16, y: u16) -> Option<&Rc<ResolvedLink>> {
        self.get_entry(x, y).map(CellLink::link)
    }

    /// Marks cells whose hyperlink changed relative to `previous` with
    /// [`CellDiffOption::AlwaysUpdate`] so ratatui's buffer diff emits link-only updates.
    fn mark_changed_cells(&self, previous: &Self, buffer: &mut Buffer) {
        let same_size = self.width == previous.width && self.height == previous.height;
        let area = buffer.area;
        for y in area.top()..area.bottom() {
            let mut x = area.left();
            while x < area.right() {
                let Some(cell) = buffer.cell_mut(Position::new(x, y)) else {
                    x += 1;
                    continue;
                };
                if matches!(cell.diff_option, CellDiffOption::Skip) {
                    x += 1;
                    continue;
                }
                let cell_width = match cell.diff_option {
                    CellDiffOption::ForcedWidth(width) => width.get(),
                    _ => cell.symbol().width().max(1) as u16,
                };
                if matches!(cell.diff_option, CellDiffOption::None) {
                    let span_end = x.saturating_add(cell_width).min(area.right());
                    let changed = (x..span_end).any(|col| {
                        let prev = same_size.then(|| previous.get_entry(col, y)).flatten();
                        self.get_entry(col, y) != prev
                    });
                    if changed {
                        cell.set_diff_option(CellDiffOption::AlwaysUpdate);
                    }
                }
                x = x.saturating_add(cell_width);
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

/// Shared single-thread handle linking a frame's rendered [`LinkGrid`] to [`HyperlinkBackend`].
#[derive(Clone, Default)]
pub struct LinkBuffer {
    state: Rc<RefCell<LinkState>>,
}

impl LinkBuffer {
    /// Renders a frame while collecting its [`LinkGrid`] and marking link-changed buffer cells.
    pub fn render_frame(
        &self,
        frame: &mut Frame,
        render_fn: impl FnOnce(&mut Frame, &mut LinkGrid),
    ) {
        let mut state = self.state.borrow_mut();
        let area = frame.area();
        state.next.resize_clear(area.right(), area.bottom());
        render_fn(frame, &mut state.next);
        let LinkState { prev, next } = &*state;
        next.mark_changed_cells(prev, frame.buffer_mut());
    }
}

/// Ratatui [`Backend`] delegating cell drawing to [`CrosstermBackend`] in contiguous
/// same-hyperlink runs and framing transitions with OSC 8 sequences.
pub struct HyperlinkBackend<W: Write> {
    inner: CrosstermBackend<W>,
    links: LinkBuffer,
}

impl<W: Write> HyperlinkBackend<W> {
    /// Creates a new backend writing to `writer`.
    pub fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
            links: LinkBuffer::default(),
        }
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
        let mut state = self.links.state.borrow_mut();
        let mut active_link: Option<&Rc<ResolvedLink>> = None;
        let mut run: Vec<(u16, u16, &'a Cell)> = Vec::new();

        for (x, y, cell) in content {
            let desired_link = state.next.get(x, y);
            if desired_link != active_link {
                if !run.is_empty() {
                    self.inner.draw(run.drain(..))?;
                }
                write_hyperlink_transition(&mut self.inner, desired_link)?;
                active_link = desired_link;
            }
            run.push((x, y, cell));
        }

        if !run.is_empty() {
            self.inner.draw(run.drain(..))?;
        }
        if active_link.is_some() {
            queue!(self.inner, CloseHyperlink)?;
        }

        let LinkState { prev, next } = &mut *state;
        std::mem::swap(prev, next);
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.links.state.borrow_mut().prev.clear();
        execute!(&mut self.inner, CloseHyperlink)?;
        self.inner.clear_region(clear_type)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }
}

fn write_hyperlink_transition<W: Write>(
    writer: &mut W,
    desired: Option<&Rc<ResolvedLink>>,
) -> io::Result<()> {
    match desired {
        Some(link) => write!(writer, "\x1b]8;id={};{}\x1b\\", link.id, link.uri),
        None => queue!(writer, CloseHyperlink),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::SystemTime;

    use ratatui::Terminal;
    use ratatui::TerminalOptions;
    use ratatui::Viewport;

    use super::*;
    use crate::client::render;
    use crate::client::view::Mode;
    use crate::client::view::Sidebar;
    use crate::client::view::Toast;
    use crate::client::view::View;
    use crate::client::view::areas;
    use crate::detect::AgentState;
    use crate::non_zero;
    use crate::protocol::PaneInfo;

    #[derive(Clone, Default)]
    struct SharedBuf(Rc<RefCell<Vec<u8>>>);

    impl SharedBuf {
        fn take(&self) -> Vec<u8> {
            std::mem::take(&mut *self.0.borrow_mut())
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn test_terminal(
        width: u16,
        height: u16,
    ) -> (Terminal<HyperlinkBackend<SharedBuf>>, LinkBuffer, SharedBuf) {
        let out = SharedBuf::default();
        let backend = HyperlinkBackend::new(out.clone());
        let links = backend.link_buffer();
        let options = TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
        };
        (
            Terminal::with_options(backend, options).unwrap(),
            links,
            out,
        )
    }

    fn make_pane(id: PaneId) -> PaneInfo {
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
            state: crate::protocol::PaneState::Active,
            agent_session: None,
            agent_args: None,
            resume_command: None,
        }
    }

    fn draw_view(
        terminal: &mut Terminal<HyperlinkBackend<SharedBuf>>,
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
        view.set_panes(vec![make_pane(1)], vec![]);
        view.screen_pane = Some(1);
        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);

        let uri = "https://github.com/jfaro/aterm/pull/42";
        let label = "https://github.com/jfaro/aterm";
        view.screen
            .process(format!("\x1b]8;id=wrap7;{uri}\x1b\\{label}\x1b]8;;\x1b\\").as_bytes());

        let (mut terminal, links, out) = test_terminal(width, height);
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);

        let mut outer = vt100::Parser::new(non_zero(height), non_zero(width), 0);
        outer.process(&out.take());

        assert_eq!(outer.screen().active_hyperlink(), None);
        let expected = vt100::Hyperlink::new("p1-wrap7", uri);

        for row in 0..height {
            for col in 0..layout.sidebar.right() {
                assert_eq!(
                    outer.screen().hyperlink(row, col),
                    None,
                    "sidebar cell ({row}, {col}) must not have a hyperlink"
                );
            }
        }

        let pane_w = layout.pane.width;
        for col in 0..pane_w {
            assert_eq!(
                outer.screen().hyperlink(0, layout.pane.x + col),
                Some(&expected),
                "missing hyperlink on row 0 col {col}"
            );
        }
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
        view.set_panes(vec![make_pane(1)], vec![]);
        view.screen_pane = Some(1);
        let layout = areas(Rect::new(0, 0, width, height), &view.sidebar);
        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);

        let (mut terminal, links, out) = test_terminal(width, height);
        let mut outer = vt100::Parser::new(non_zero(height), non_zero(width), 0);

        view.screen
            .process(b"\x1b]8;id=a;https://a.example\x1b\\click me\x1b]8;;\x1b\\");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
        for col in 0..8 {
            assert_eq!(
                outer.screen().hyperlink(0, col),
                Some(&vt100::Hyperlink::new("p1-a", "https://a.example")),
                "frame 1 mismatch at col {col}"
            );
        }

        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
        view.screen
            .process(b"\x1b]8;id=b;https://b.example\x1b\\click me\x1b]8;;\x1b\\");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
        for col in 0..8 {
            assert_eq!(
                outer.screen().hyperlink(0, col),
                Some(&vt100::Hyperlink::new("p1-b", "https://b.example")),
                "frame 2 mismatch at col {col}"
            );
        }

        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
        view.screen.process(b"click me");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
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
        let mut prev = LinkGrid::new(4, 1);
        let mut next = LinkGrid::new(4, 1);
        let link = Rc::new(ResolvedLink::for_pane(
            1,
            &vt100::Hyperlink::new("w", "https://wide.example"),
        ));
        next.set(0, 0, Some(Rc::clone(&link)));
        next.set(1, 0, Some(Rc::clone(&link)));

        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        buf[(0, 0)].set_symbol("构");
        buf[(1, 0)].set_diff_option(CellDiffOption::Skip);
        buf[(2, 0)].set_symbol("x");

        next.mark_changed_cells(&prev, &mut buf);
        assert_eq!(buf[(0, 0)].diff_option, CellDiffOption::AlwaysUpdate);
        assert_eq!(buf[(1, 0)].diff_option, CellDiffOption::Skip);
        assert_eq!(buf[(2, 0)].diff_option, CellDiffOption::None);

        let old = Rc::new(ResolvedLink::for_pane(
            1,
            &vt100::Hyperlink::new("old", "https://old.example"),
        ));
        prev.set(0, 0, Some(Rc::clone(&old)));
        prev.set(1, 0, Some(old));
        buf[(0, 0)].set_diff_option(CellDiffOption::None);
        buf[(1, 0)].set_diff_option(CellDiffOption::Skip);
        next.mark_changed_cells(&prev, &mut buf);
        assert_eq!(buf[(0, 0)].diff_option, CellDiffOption::AlwaysUpdate);
        assert_eq!(buf[(1, 0)].diff_option, CellDiffOption::Skip);

        let width = 20;
        let height = 4;
        let mut sidebar = Sidebar::new(16);
        sidebar.visible = false;
        let mut view = View::new(sidebar);
        view.set_panes(vec![make_pane(1)], vec![]);
        view.screen_pane = Some(1);
        let layout = areas(Rect::new(0, 0, width, height), &view.sidebar);
        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
        view.screen
            .process("a\x1b]8;id=cjk;https://cjk.example\x1b\\构\x1b]8;;\x1b\\z".as_bytes());

        let (mut terminal, links, out) = test_terminal(width, height);
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);

        let mut outer = vt100::Parser::new(non_zero(height), non_zero(width), 0);
        outer.process(&out.take());

        assert_eq!(outer.screen().cell(0, 0).unwrap().contents(), "a");
        assert_eq!(outer.screen().cell(0, 1).unwrap().contents(), "构");
        assert!(outer.screen().cell(0, 1).unwrap().is_wide());
        assert!(outer.screen().cell(0, 2).unwrap().is_wide_continuation());
        assert_eq!(outer.screen().cell(0, 3).unwrap().contents(), "z");
        assert_eq!(outer.screen().hyperlink(0, 0), None);
        assert_eq!(
            outer.screen().hyperlink(0, 1),
            Some(&vt100::Hyperlink::new("p1-cjk", "https://cjk.example"))
        );
        assert_eq!(outer.screen().hyperlink(0, 3), None);
        assert_eq!(outer.screen().active_hyperlink(), None);

        // Replacing the linked wide char with narrow + space under the SAME hyperlink
        // must still repaint col 1 so the outer terminal's cleared continuation keeps the link.
        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
        view.screen
            .process(b"a\x1b]8;id=cjk;https://cjk.example\x1b\\b \x1b]8;;\x1b\\z");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
        let expected_cjk = vt100::Hyperlink::new("p1-cjk", "https://cjk.example");
        assert_eq!(outer.screen().hyperlink(0, 1), Some(&expected_cjk));
        assert_eq!(outer.screen().hyperlink(0, 2), Some(&expected_cjk));

        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
        view.screen.process(b"ab z");
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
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
        let (mut terminal, links, out) = test_terminal(width, height);
        let link = Rc::new(ResolvedLink::for_pane(
            1,
            &vt100::Hyperlink::new("sp", "https://space.example"),
        ));

        let draw_space_link = |terminal: &mut Terminal<HyperlinkBackend<SharedBuf>>| {
            terminal
                .draw(|frame| {
                    links.render_frame(frame, |frame, grid| {
                        frame.buffer_mut()[(0, 0)].set_symbol(" ");
                        grid.set(0, 0, Some(Rc::clone(&link)));
                    });
                })
                .unwrap();
        };

        let mut outer = vt100::Parser::new(non_zero(height), non_zero(width), 0);
        draw_space_link(&mut terminal);
        outer.process(&out.take());
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::uri),
            Some("https://space.example")
        );

        terminal.resize(Rect::new(0, 0, width, height)).unwrap();
        draw_space_link(&mut terminal);
        outer.process(&out.take());
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::uri),
            Some("https://space.example")
        );
    }

    /// Verifies that overlays (toast, help modal, confirm dialog) and chrome clear underlying links.
    #[test]
    fn overlays_and_chrome_clear_underlying_pane_links() {
        let width = 80;
        let height = 24;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let sidebar = Sidebar::new(20);
        let layout = areas(Rect::new(0, 0, width, height), &sidebar);

        let fill_linked_pane = |view: &mut View| {
            view.screen =
                vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
            let line = "X".repeat(usize::from(layout.pane.width));
            let mut seq = String::from("\x1b]8;id=bg;https://bg.example\x1b\\");
            for r in 0..layout.pane.height {
                seq.push_str(&format!("\x1b[{};1H{line}", r + 1));
            }
            seq.push_str("\x1b]8;;\x1b\\");
            view.screen.process(seq.as_bytes());
        };

        let render_to_outer = |view: &View| -> vt100::Parser {
            let (mut terminal, links, out) = test_terminal(width, height);
            draw_view(&mut terminal, &links, view, now);
            let mut outer = vt100::Parser::new(non_zero(height), non_zero(width), 0);
            outer.process(&out.take());
            assert_eq!(outer.screen().active_hyperlink(), None);
            outer
        };

        let mut view = View::new(Sidebar::new(20));
        view.set_panes(vec![make_pane(1)], vec![]);
        view.screen_pane = Some(1);
        fill_linked_pane(&mut view);
        view.toast = Some(Toast {
            text: "copied".into(),
            until: now + Duration::from_secs(5),
        });
        let outer = render_to_outer(&view);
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

        view.toast = None;
        view.mode = Mode::Help;
        let outer = render_to_outer(&view);
        assert_eq!(outer.screen().hyperlink(height / 2, width / 2), None);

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
        view.set_panes(vec![make_pane(1), make_pane(2)], vec![]);
        view.screen =
            vt100::Parser::new(non_zero(layout.pane.height), non_zero(layout.pane.width), 0);
        view.screen
            .process(b"\x1b]8;id=same;https://example.com\x1b\\link\x1b]8;;\x1b\\");
        view.screen_pane = Some(1);

        let (mut terminal, links, out) = test_terminal(width, height);
        let mut outer = vt100::Parser::new(non_zero(height), non_zero(width), 0);

        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::id),
            Some("p1-same")
        );

        view.focused = Some(2);
        view.screen_pane = Some(2);
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);
        outer.process(&out.take());
        assert_eq!(
            outer.screen().hyperlink(0, 0).map(vt100::Hyperlink::id),
            Some("p2-same")
        );
    }

    /// Verifies that OpenCode/OpenTUI wrapped OSC 8 output survives server `vt100` ->
    /// `state_formatted()` -> client `vt100` -> `render::render` (beside left sidebar) ->
    /// `HyperlinkBackend` -> outer `vt100`.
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
        let row1_seg = "https://github.com/jfaro/aterm/pull/99/files#diff-";
        let row2_seg = "1234567890abcdef";
        let row3_seg = "Open PR diff";
        let pad = 3_u16;

        let mut server = vt100::Parser::new(non_zero(pane_h), non_zero(pane_w), 0);
        let opencode_bytes = format!(
            "\x1b[1;{}H\x1b]8;id=65598;{full_uri}\x1b\\{row1_seg}\x1b]8;;\x1b\\\
             \x1b[2;{}H\x1b]8;id=65598;{full_uri}\x1b\\{row2_seg}\x1b]8;;\x1b\\\
             \x1b[3;{}H\x1b]8;id=65598;{full_uri}\x1b\\{row3_seg}\x1b]8;;\x1b\\",
            pad + 1,
            pad + 1,
            pad + 1,
        );
        server.process(opencode_bytes.as_bytes());

        let ansi = server.screen().state_formatted();

        let mut view = View::new(sidebar);
        view.set_panes(vec![make_pane(7)], vec![]);
        view.screen_pane = Some(7);
        view.screen = vt100::Parser::new(non_zero(pane_h), non_zero(pane_w), 0);
        view.screen.process(ansi.as_bytes());

        let (mut terminal, links, out) = test_terminal(total_w, total_h);
        draw_view(&mut terminal, &links, &view, SystemTime::UNIX_EPOCH);

        let mut outer = vt100::Parser::new(non_zero(total_h), non_zero(total_w), 0);
        outer.process(&out.take());

        assert_eq!(outer.screen().active_hyperlink(), None);
        let expected = vt100::Hyperlink::new("p7-65598", full_uri);

        for row in 0..total_h {
            for col in 0..layout.sidebar.right() {
                assert_eq!(
                    outer.screen().hyperlink(row, col),
                    None,
                    "sidebar cell ({row}, {col}) must not have a hyperlink"
                );
            }
        }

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
