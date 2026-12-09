//! DEC synchronized output (`CSI ? 2026 h` / `CSI ? 2026 l`) frame buffering.

use std::time::Duration;
use std::time::Instant;

const ESC: u8 = 0x1b;
const SYNC_MODE: u16 = 2026;
const BEGIN_SEQ: &[u8] = b"\x1b[?2026h";

/// How long a synchronized frame may buffer without a closing `CSI ? 2026 l`.
pub const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// Maximum buffered frame size before forcing a flush back to live output.
pub const MAX_SYNC_BYTES: usize = 1024 * 1024;

/// How an emitted byte slice ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkKind {
    /// Live bytes or a frame closed by `CSI ? 2026 l`.
    Normal,
    /// A buffered frame flushed early by timeout, size cap, resize, or EOF.
    ForcedFlush,
}

/// Buffers PTY output between `CSI ? 2026 h` (BSU) and `CSI ? 2026 l` (ESU) so
/// frames reach the terminal emulator atomically.
pub struct SyncBuffer {
    mode: Mode,
    parse: ParseState,
}

impl Default for SyncBuffer {
    fn default() -> Self {
        Self::new()
    }
}

enum Mode {
    Live,
    Buffering { buf: Vec<u8>, deadline: Instant },
}

#[derive(Default, Clone, Copy)]
enum ParseState {
    #[default]
    Ground,
    Escape,
    Csi,
    Question,
    Digits(u16),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SyncEvent {
    Begin,
    End,
}

impl ParseState {
    fn step(&mut self, byte: u8) -> Option<SyncEvent> {
        let mut event = None;
        *self = match (*self, byte) {
            (_, ESC) => Self::Escape,
            (Self::Escape, b'[') => Self::Csi,
            (Self::Csi, b'?') => Self::Question,
            (Self::Question, b'0'..=b'9') => Self::Digits(u16::from(byte - b'0')),
            (Self::Digits(n), b'0'..=b'9') => {
                Self::Digits(n.saturating_mul(10).saturating_add(u16::from(byte - b'0')))
            }
            (Self::Digits(SYNC_MODE), b'h') => {
                event = Some(SyncEvent::Begin);
                Self::Ground
            }
            (Self::Digits(SYNC_MODE), b'l') => {
                event = Some(SyncEvent::End);
                Self::Ground
            }
            _ => Self::Ground,
        };
        event
    }
}

impl SyncBuffer {
    pub fn new() -> Self {
        Self {
            mode: Mode::Live,
            parse: ParseState::Ground,
        }
    }

    #[cfg(test)]
    pub fn is_buffering(&self) -> bool {
        matches!(self.mode, Mode::Buffering { .. })
    }

    /// Feeds PTY output, calling `emit` for each live slice and each flushed
    /// synchronized frame.
    pub fn push(&mut self, bytes: &[u8], now: Instant, mut emit: impl FnMut(&[u8], ChunkKind)) {
        let mut cursor = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            let Some(event) = self.parse.step(byte) else {
                continue;
            };
            match (&mut self.mode, event) {
                (Mode::Live, SyncEvent::Begin) => {
                    let seq_start = (i + 1).checked_sub(BEGIN_SEQ.len());
                    let whole_in_chunk =
                        seq_start.is_some_and(|s| s >= cursor && &bytes[s..=i] == BEGIN_SEQ);
                    let initial_buf = if whole_in_chunk {
                        let start = seq_start.unwrap();
                        if start > cursor {
                            emit(&bytes[cursor..start], ChunkKind::Normal);
                        }
                        BEGIN_SEQ.to_vec()
                    } else {
                        emit(&bytes[cursor..=i], ChunkKind::Normal);
                        Vec::new()
                    };
                    cursor = i + 1;
                    self.mode = Mode::Buffering {
                        buf: initial_buf,
                        deadline: now + SYNC_TIMEOUT,
                    };
                }
                (Mode::Buffering { buf, .. }, SyncEvent::End) => {
                    buf.extend_from_slice(&bytes[cursor..=i]);
                    cursor = i + 1;
                    if let Some(flushed) = self.flush() {
                        emit(&flushed, ChunkKind::Normal);
                    }
                }
                (Mode::Live, SyncEvent::End) | (Mode::Buffering { .. }, SyncEvent::Begin) => {}
            }
        }

        match &mut self.mode {
            Mode::Live => {
                if cursor < bytes.len() {
                    emit(&bytes[cursor..], ChunkKind::Normal);
                }
            }
            Mode::Buffering { buf, deadline } => {
                buf.extend_from_slice(&bytes[cursor..]);
                if (buf.len() >= MAX_SYNC_BYTES || now >= *deadline)
                    && let Some(flushed) = self.flush()
                    && !flushed.is_empty()
                {
                    emit(&flushed, ChunkKind::ForcedFlush);
                }
            }
        }
    }

    /// Flushes the buffered frame if its deadline has elapsed.
    pub fn flush_expired(&mut self, now: Instant) -> Option<Vec<u8>> {
        match self.mode {
            Mode::Buffering { deadline, .. } if now >= deadline => self.flush(),
            _ => None,
        }
    }

    /// Flushes any buffered frame unconditionally and returns to live mode.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        match std::mem::replace(&mut self.mode, Mode::Live) {
            Mode::Buffering { buf, .. } => Some(buf),
            Mode::Live => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_split_sync_frame_and_emits_atomically_on_end() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        let mut emitted: Vec<(Vec<u8>, ChunkKind)> = Vec::new();

        sync.push(b"before\x1b[?20", t0, |c, k| emitted.push((c.to_vec(), k)));
        assert!(!sync.is_buffering());
        sync.push(b"26hpart1", t0, |c, k| emitted.push((c.to_vec(), k)));
        assert!(sync.is_buffering());
        sync.push(b"part2\x1b[?20", t0, |c, k| emitted.push((c.to_vec(), k)));
        assert!(sync.is_buffering());
        assert_eq!(
            emitted,
            vec![
                (b"before\x1b[?20".to_vec(), ChunkKind::Normal),
                (b"26h".to_vec(), ChunkKind::Normal),
            ]
        );

        sync.push(b"26lafter", t0, |c, k| emitted.push((c.to_vec(), k)));
        assert!(!sync.is_buffering());
        assert_eq!(
            emitted,
            vec![
                (b"before\x1b[?20".to_vec(), ChunkKind::Normal),
                (b"26h".to_vec(), ChunkKind::Normal),
                (b"part1part2\x1b[?2026l".to_vec(), ChunkKind::Normal),
                (b"after".to_vec(), ChunkKind::Normal),
            ]
        );
    }

    #[test]
    fn whole_sync_frame_emits_once_without_premature_begin() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        let mut emitted: Vec<(Vec<u8>, ChunkKind)> = Vec::new();

        sync.push(b"\x1b[?2026hhello\x1b[?2026l", t0, |c, k| {
            emitted.push((c.to_vec(), k));
        });
        assert!(!sync.is_buffering());
        assert_eq!(
            emitted,
            vec![(b"\x1b[?2026hhello\x1b[?2026l".to_vec(), ChunkKind::Normal)]
        );
    }

    #[test]
    fn flushes_unclosed_frame_after_timeout() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        sync.push(b"\x1b[?2026hstuck", t0, |_, _| {});
        assert!(sync.is_buffering());
        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT - Duration::from_millis(1)),
            None
        );
        assert!(sync.is_buffering());

        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT),
            Some(b"\x1b[?2026hstuck".to_vec())
        );
        assert!(!sync.is_buffering());
        assert_eq!(sync.flush_expired(t0 + SYNC_TIMEOUT), None);
    }

    #[test]
    fn flushes_when_buffer_reaches_size_cap() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        let mut emitted: Vec<(Vec<u8>, ChunkKind)> = Vec::new();

        sync.push(b"\x1b[?2026h", t0, |c, k| emitted.push((c.to_vec(), k)));
        let payload = vec![b'x'; MAX_SYNC_BYTES];
        sync.push(&payload, t0, |c, k| emitted.push((c.to_vec(), k)));

        assert!(!sync.is_buffering());
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].1, ChunkKind::ForcedFlush);
        assert_eq!(emitted[0].0.len(), BEGIN_SEQ.len() + MAX_SYNC_BYTES);
    }

    #[test]
    fn nested_begin_does_not_extend_deadline() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        sync.push(b"\x1b[?2026ha", t0, |_, _| {});
        sync.push(b"\x1b[?2026hb", t0 + Duration::from_millis(100), |_, _| {});

        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT - Duration::from_millis(1)),
            None
        );
        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT),
            Some(b"\x1b[?2026ha\x1b[?2026hb".to_vec())
        );
        assert!(!sync.is_buffering());
    }
}
