//! DEC synchronized output (`CSI ? 2026 h` / `CSI ? 2026 l`) frame buffering.

use std::time::Duration;
use std::time::Instant;

const ESC: u8 = 0x1b;
const SYNC_MODE: u16 = 2026;

/// How long a synchronized frame may buffer without a closing `CSI ? 2026 l`.
pub const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// Maximum buffered frame size before forcing a flush back to live output.
pub const MAX_SYNC_BYTES: usize = 1024 * 1024;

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

    pub fn is_buffering(&self) -> bool {
        matches!(self.mode, Mode::Buffering { .. })
    }

    /// Feeds PTY output, calling `emit` for each live slice and each flushed
    /// synchronized frame.
    pub fn push(&mut self, bytes: &[u8], now: Instant, mut emit: impl FnMut(&[u8])) {
        let mut cursor = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            let Some(event) = self.parse.step(byte) else {
                continue;
            };
            match (&mut self.mode, event) {
                (Mode::Live, SyncEvent::Begin) => {
                    emit(&bytes[cursor..=i]);
                    cursor = i + 1;
                    self.mode = Mode::Buffering {
                        buf: Vec::new(),
                        deadline: now + SYNC_TIMEOUT,
                    };
                }
                (Mode::Buffering { buf, .. }, SyncEvent::End) => {
                    buf.extend_from_slice(&bytes[cursor..=i]);
                    cursor = i + 1;
                    if let Some(flushed) = self.flush() {
                        emit(&flushed);
                    }
                }
                (Mode::Live, SyncEvent::End) | (Mode::Buffering { .. }, SyncEvent::Begin) => {}
            }
        }

        match &mut self.mode {
            Mode::Live => {
                if cursor < bytes.len() {
                    emit(&bytes[cursor..]);
                }
            }
            Mode::Buffering { buf, deadline } => {
                buf.extend_from_slice(&bytes[cursor..]);
                if (buf.len() >= MAX_SYNC_BYTES || now >= *deadline)
                    && let Some(flushed) = self.flush()
                    && !flushed.is_empty()
                {
                    emit(&flushed);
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
        let mut emitted: Vec<Vec<u8>> = Vec::new();

        sync.push(b"before\x1b[?20", t0, |c| emitted.push(c.to_vec()));
        assert!(!sync.is_buffering());
        sync.push(b"26hpart1", t0, |c| emitted.push(c.to_vec()));
        assert!(sync.is_buffering());
        sync.push(b"part2\x1b[?20", t0, |c| emitted.push(c.to_vec()));
        assert!(sync.is_buffering());
        assert_eq!(emitted, vec![b"before\x1b[?20".to_vec(), b"26h".to_vec()]);

        sync.push(b"26lafter", t0, |c| emitted.push(c.to_vec()));
        assert!(!sync.is_buffering());
        assert_eq!(
            emitted,
            vec![
                b"before\x1b[?20".to_vec(),
                b"26h".to_vec(),
                b"part1part2\x1b[?2026l".to_vec(),
                b"after".to_vec(),
            ]
        );
    }

    #[test]
    fn flushes_unclosed_frame_after_timeout() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        sync.push(b"\x1b[?2026hstuck", t0, |_| {});
        assert!(sync.is_buffering());
        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT - Duration::from_millis(1)),
            None
        );
        assert!(sync.is_buffering());

        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT),
            Some(b"stuck".to_vec())
        );
        assert!(!sync.is_buffering());
        assert_eq!(sync.flush_expired(t0 + SYNC_TIMEOUT), None);
    }

    #[test]
    fn flushes_when_buffer_reaches_size_cap() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        let mut emitted: Vec<Vec<u8>> = Vec::new();

        sync.push(b"\x1b[?2026h", t0, |c| emitted.push(c.to_vec()));
        let payload = vec![b'x'; MAX_SYNC_BYTES];
        sync.push(&payload, t0, |c| emitted.push(c.to_vec()));

        assert!(!sync.is_buffering());
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[1], payload);
    }

    #[test]
    fn nested_begin_does_not_extend_deadline() {
        let mut sync = SyncBuffer::new();
        let t0 = Instant::now();
        sync.push(b"\x1b[?2026ha", t0, |_| {});
        sync.push(b"\x1b[?2026hb", t0 + Duration::from_millis(100), |_| {});

        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT - Duration::from_millis(1)),
            None
        );
        assert_eq!(
            sync.flush_expired(t0 + SYNC_TIMEOUT),
            Some(b"a\x1b[?2026hb".to_vec())
        );
        assert!(!sync.is_buffering());
    }
}
