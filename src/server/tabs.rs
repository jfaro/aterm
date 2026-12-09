//! Cursor tabulation, `CSI n I` and `CSI n Z`, which vt100 ignores.

const ESC: u8 = 0x1b;

/// vt100 puts a tab stop every this many columns.
const TAB_WIDTH: u32 = 8;

/// A cursor move by `n` tab stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabMove {
    /// `CSI n I` (CHT).
    Forward(u16),
    /// `CSI n Z` (CBT).
    Backward(u16),
}

impl TabMove {
    /// The column this move reaches from `col` on a screen `cols` wide. vt100
    /// reports `col == cols` while a wrap is pending, which counts as the last
    /// column.
    pub fn target(self, col: u16, cols: u16) -> u16 {
        let col = u32::from(col.min(cols.saturating_sub(1)));
        let target = match self {
            Self::Forward(n) => (col / TAB_WIDTH + u32::from(n)) * TAB_WIDTH,
            Self::Backward(n) => col.div_ceil(TAB_WIDTH).saturating_sub(u32::from(n)) * TAB_WIDTH,
        };
        target.min(u32::from(cols.saturating_sub(1))) as u16
    }
}

/// Finds `CSI n I` and `CSI n Z` in PTY output.
#[derive(Default)]
pub struct TabScanner {
    state: State,
}

#[derive(Default, Clone, Copy)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi(u16),
}

impl TabScanner {
    /// Each tab move in `bytes`, with the offset just past its sequence. A
    /// sequence split across calls is found in the call that completes it.
    pub fn moves(&mut self, bytes: &[u8]) -> Vec<(usize, TabMove)> {
        let mut moves = Vec::new();
        for (i, &byte) in bytes.iter().enumerate() {
            self.state = match (self.state, byte) {
                (_, ESC) => State::Escape,
                (State::Escape, b'[') => State::Csi(0),
                (State::Csi(n), b'0'..=b'9') => {
                    State::Csi(n.saturating_mul(10).saturating_add(u16::from(byte - b'0')))
                }
                (State::Csi(n), b'I') => {
                    moves.push((i + 1, TabMove::Forward(n.max(1))));
                    State::Ground
                }
                (State::Csi(n), b'Z') => {
                    moves.push((i + 1, TabMove::Backward(n.max(1))));
                    State::Ground
                }
                _ => State::Ground,
            };
        }
        moves
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_moves_stop_on_eight_column_stops_within_the_screen() {
        assert_eq!(TabMove::Backward(1).target(9, 80), 8);
        assert_eq!(TabMove::Backward(1).target(8, 80), 0);
        assert_eq!(TabMove::Backward(3).target(30, 80), 8);
        assert_eq!(TabMove::Backward(9).target(30, 80), 0);
        assert_eq!(TabMove::Forward(1).target(8, 80), 16);
        assert_eq!(TabMove::Forward(2).target(3, 80), 16);
        assert_eq!(TabMove::Forward(20).target(70, 80), 79);
        assert_eq!(TabMove::Backward(1).target(105, 105), 96);
    }

    #[test]
    fn finds_tab_moves_across_reads() {
        let mut scanner = TabScanner::default();
        assert_eq!(
            scanner.moves(b"ab\x1b[7Zc\x1b[Ix\x1b["),
            [(6, TabMove::Backward(7)), (10, TabMove::Forward(1))]
        );
        assert_eq!(scanner.moves(b"2Z"), [(2, TabMove::Backward(2))]);
        assert!(scanner.moves(b"\x1b[?5W\x1b[1;2Z\x1b[31m").is_empty());
    }
}
