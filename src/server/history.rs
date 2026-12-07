//! Rows that scrolled off a pane's primary screen, kept as compact text.
//!
//! vt100 stores a row as a full-width grid of 32-byte cells: about 6.6 KB at 205
//! columns, even when the row is blank. History is only ever drawn again, so each
//! row is kept as the SGR-and-text form vt100 writes for it (about 100 bytes),
//! packed into shared slabs so that 10,000 rows take a few allocations, not 10,000.

use std::collections::VecDeque;

use unicode_width::UnicodeWidthChar;

const SLAB_BYTES: usize = 64 * 1024;
const ESC: u8 = 0x1b;

pub struct History {
    slabs: VecDeque<String>,

    /// Oldest first.
    lines: VecDeque<Line>,

    /// Sequence number of `slabs[0]`; `Line::slab` uses the same numbering.
    first_slab: u32,

    capacity: usize,
}

#[derive(Clone, Copy)]
struct Line {
    slab: u32,
    start: u32,
    end: u32,

    /// The row ran past the right edge into the next one (a soft wrap).
    wrapped: bool,
}

impl History {
    pub fn new(capacity: usize) -> Self {
        Self {
            slabs: VecDeque::new(),
            lines: VecDeque::new(),
            first_slab: 0,
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Appends a row, dropping the oldest once past capacity.
    pub fn push(&mut self, text: &str, wrapped: bool) {
        let fits = self
            .slabs
            .back()
            .is_some_and(|slab| slab.len() + text.len() <= slab.capacity());
        if !fits {
            self.slabs
                .push_back(String::with_capacity(SLAB_BYTES.max(text.len())));
        }
        let slab_index = self.slabs.len() - 1;
        let slab = &mut self.slabs[slab_index];
        let start = slab.len();
        slab.push_str(text);
        self.lines.push_back(Line {
            slab: self.first_slab.wrapping_add(slab_index as u32),
            start: start as u32,
            end: slab.len() as u32,
            wrapped,
        });

        if self.lines.len() > self.capacity {
            self.lines.pop_front();
            let oldest = self.lines.front().map_or(self.first_slab, |line| line.slab);
            while self.first_slab != oldest {
                self.slabs.pop_front();
                self.first_slab = self.first_slab.wrapping_add(1);
            }
        }
    }

    /// Row `index` (0 is the oldest) and whether it soft-wraps into the next.
    pub fn line(&self, index: usize) -> (&str, bool) {
        let line = self.lines[index];
        let slab = &self.slabs[line.slab.wrapping_sub(self.first_slab) as usize];
        (&slab[line.start as usize..line.end as usize], line.wrapped)
    }

    pub fn clear(&mut self) {
        self.first_slab = self.first_slab.wrapping_add(self.slabs.len() as u32);
        self.slabs.clear();
        self.lines.clear();
    }
}

/// Cuts a stored row down to `cols` columns, for a pane that has since narrowed.
/// Returns the kept text and its width in columns.
pub fn clip(text: &str, cols: u16) -> (&str, u16) {
    let cols = usize::from(cols);
    let bytes = text.as_bytes();
    let mut width = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == ESC {
            // A stored row only holds SGR sequences: ESC [ params m.
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            i += 1;
            continue;
        }
        let c = text[i..].chars().next().unwrap();
        let w = c.width().unwrap_or(0);
        if width + w > cols {
            return (&text[..i], width as u16);
        }
        width += w;
        i += c.len_utf8();
    }
    (text, width as u16)
}

/// Finds `CSI 3 J` (erase saved lines), which vt100 handles without telling us,
/// so the caller can clear `History` at the same point in the output.
#[derive(Default)]
pub struct EraseScanner {
    state: EraseState,
}

#[derive(Default, Clone, Copy)]
enum EraseState {
    #[default]
    Ground,
    Escape,
    Csi,
    Question,
    Three,
}

impl EraseScanner {
    /// Offsets just past each complete `CSI 3 J` or `CSI ? 3 J` in `bytes`. A
    /// sequence split across calls is found in the call that completes it.
    pub fn ends(&mut self, bytes: &[u8]) -> Vec<usize> {
        use EraseState::*;
        let mut ends = Vec::new();
        for (i, &byte) in bytes.iter().enumerate() {
            self.state = match (self.state, byte) {
                (_, ESC) => Escape,
                (Escape, b'[') => Csi,
                (Csi, b'?') => Question,
                (Csi | Question, b'3') => Three,
                (Three, b'J') => {
                    ends.push(i + 1);
                    Ground
                }
                _ => Ground,
            };
        }
        ends
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(history: &History) -> Vec<&str> {
        (0..history.len()).map(|i| history.line(i).0).collect()
    }

    #[test]
    fn keeps_the_newest_lines_up_to_capacity() {
        let mut history = History::new(3);
        for text in ["a", "b", "c", "d"] {
            history.push(text, false);
        }
        assert_eq!(lines(&history), ["b", "c", "d"]);
    }

    #[test]
    fn frees_slabs_once_their_lines_are_gone() {
        let mut history = History::new(2);
        let row = "x".repeat(SLAB_BYTES / 2 + 1);
        for _ in 0..10 {
            history.push(&row, false);
        }
        // Each row needs its own slab, and only the two newest rows remain.
        assert_eq!(history.slabs.len(), 2);
        assert_eq!(lines(&history), [row.as_str(), row.as_str()]);
    }

    #[test]
    fn keeps_rows_bigger_than_a_slab_and_wrap_flags() {
        let mut history = History::new(10);
        let big = "y".repeat(SLAB_BYTES * 2);
        history.push("small", true);
        history.push(&big, false);
        history.push("after", false);
        assert_eq!(history.line(0), ("small", true));
        assert_eq!(history.line(1), (big.as_str(), false));
        assert_eq!(history.line(2), ("after", false));
    }

    #[test]
    fn clear_then_reuse() {
        let mut history = History::new(10);
        history.push("old", false);
        history.clear();
        assert_eq!(history.len(), 0);
        history.push("new", false);
        assert_eq!(lines(&history), ["new"]);
    }

    #[test]
    fn clips_by_columns_skipping_sgr_and_counting_wide_chars() {
        assert_eq!(clip("\x1b[31mabc\x1b[m", 2), ("\x1b[31mab", 2));
        assert_eq!(clip("a构b", 2), ("a", 1));
        assert_eq!(clip("a构b", 3), ("a构", 3));
        assert_eq!(clip("\x1b[1;38;5;196mhi", 10), ("\x1b[1;38;5;196mhi", 2));
    }

    #[test]
    fn finds_erase_saved_lines_across_reads() {
        let mut scanner = EraseScanner::default();
        assert_eq!(scanner.ends(b"a\x1b[H\x1b[2J\x1b[3Jb\x1b[?3J"), [12, 18]);
        assert_eq!(scanner.ends(b"x\x1b["), Vec::<usize>::new());
        assert_eq!(scanner.ends(b"3J"), [2]);
        // Other parameters are not erase-saved-lines.
        assert!(scanner.ends(b"\x1b[2J\x1b[13J\x1b[3K\x1b[31m").is_empty());
    }
}
