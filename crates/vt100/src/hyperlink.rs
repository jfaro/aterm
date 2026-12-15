use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const MAX_URI_LEN: usize = 4096;
pub const MAX_ID_LEN: usize = 256;
pub const MAX_ROW_HYPERLINK_BYTES: usize = 8192;
const GC_MIN_WATERMARK: usize = 512;

/// An OSC 8 terminal hyperlink attached to one or more cells.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hyperlink {
    id: String,
    uri: String,
}

impl Hyperlink {
    /// Creates a new hyperlink with the given identifier and target URI,
    /// stripping control characters (and `;` / `:` from `id`) and capping `id`
    /// at [`MAX_ID_LEN`] bytes.
    #[must_use]
    pub fn new(id: impl AsRef<str>, uri: impl AsRef<str>) -> Self {
        let mut sanitized_id = String::with_capacity(id.as_ref().len().min(MAX_ID_LEN));
        append_sanitized_id(id.as_ref().as_bytes(), &mut sanitized_id);
        let mut sanitized_uri = String::with_capacity(uri.as_ref().len());
        append_sanitized_uri_part(uri.as_ref().as_bytes(), &mut sanitized_uri);
        Self {
            id: sanitized_id,
            uri: sanitized_uri,
        }
    }

    /// Creates a hyperlink from fields already sanitized by [`parse_osc8`].
    pub(crate) fn from_sanitized(id: String, uri: String) -> Self {
        Self { id, uri }
    }

    /// Returns the hyperlink identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the hyperlink target URI.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

#[derive(Clone, Debug)]
pub struct HyperlinkTable {
    slots: Vec<Option<Arc<Hyperlink>>>,
    free_slots: Vec<u16>,
    by_link: BTreeMap<Arc<Hyperlink>, u16>,
    next_auto_id: u64,
    gc_watermark: usize,
}

impl Default for HyperlinkTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperlinkTable {
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_slots: Vec::new(),
            by_link: BTreeMap::new(),
            next_auto_id: 1,
            gc_watermark: GC_MIN_WATERMARK,
        }
    }

    pub fn get(&self, id: u16) -> Option<&Hyperlink> {
        let idx = usize::from(id.checked_sub(1)?);
        self.slots.get(idx)?.as_deref()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.by_link.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_link.is_empty()
    }

    pub fn lookup(&self, link: &Hyperlink) -> Option<u16> {
        self.by_link.get(link).copied()
    }

    pub fn next_auto_id(&mut self) -> String {
        let id = self.next_auto_id;
        self.next_auto_id = self.next_auto_id.wrapping_add(1);
        format!("vt{id}")
    }

    pub fn needs_gc(&self) -> bool {
        self.by_link.len() >= self.gc_watermark || self.is_full()
    }

    fn is_full(&self) -> bool {
        self.free_slots.is_empty() && self.slots.len() >= usize::from(u16::MAX)
    }

    pub fn mark_capacity(&self) -> usize {
        self.slots.len() + 1
    }

    pub fn insert_new(&mut self, link: Hyperlink) -> u16 {
        if let Some(&existing) = self.by_link.get(&link) {
            return existing;
        }

        let arc = Arc::new(link);
        if let Some(id) = self.free_slots.pop() {
            let idx = usize::from(id - 1);
            self.slots[idx] = Some(Arc::clone(&arc));
            self.by_link.insert(arc, id);
            return id;
        }

        let Ok(id) = u16::try_from(self.slots.len() + 1) else {
            return 0;
        };
        self.slots.push(Some(Arc::clone(&arc)));
        self.by_link.insert(arc, id);
        id
    }

    pub fn sweep(&mut self, live: &[bool]) {
        let mut new_len = self.slots.len();
        while new_len > 0 && !live.get(new_len).copied().unwrap_or(false) {
            if let Some(link) = self.slots[new_len - 1].take() {
                self.by_link.remove(&link);
            }
            new_len -= 1;
        }
        self.slots.truncate(new_len);

        self.free_slots.clear();
        for (id, slot) in (1u16..=u16::MAX).zip(self.slots.iter_mut()) {
            if !live.get(usize::from(id)).copied().unwrap_or(false) {
                if let Some(link) = slot.take() {
                    self.by_link.remove(&link);
                }
                self.free_slots.push(id);
            }
        }

        self.gc_watermark = self.by_link.len().saturating_mul(2).max(GC_MIN_WATERMARK);
    }
}

/// Parses OSC 8 parameters and URI parts into `(explicit_id, sanitized_uri)`.
///
/// Returns `None` when the sequence closes the active hyperlink (empty URI,
/// empty after stripping control bytes, or exceeding [`MAX_URI_LEN`]).
pub fn parse_osc8(
    raw_params: &[u8],
    uri_head: &[u8],
    uri_tail: &[&[u8]],
) -> Option<(Option<String>, String)> {
    let mut raw_uri_len = uri_head.len();
    for part in uri_tail {
        raw_uri_len = raw_uri_len.saturating_add(1).saturating_add(part.len());
    }
    if raw_uri_len == 0 || raw_uri_len > MAX_URI_LEN {
        return None;
    }

    let mut uri = String::with_capacity(raw_uri_len);
    append_sanitized_uri_part(uri_head, &mut uri);
    for part in uri_tail {
        uri.push(';');
        append_sanitized_uri_part(part, &mut uri);
    }

    if uri.is_empty() {
        return None;
    }

    let explicit_id = parse_id_param(raw_params);
    Some((explicit_id, uri))
}

fn append_sanitized_uri_part(raw: &[u8], out: &mut String) {
    for chunk in raw.utf8_chunks() {
        for c in chunk.valid().chars() {
            if !c.is_control() {
                out.push(c);
            }
        }
    }
}

fn append_sanitized_id(raw: &[u8], out: &mut String) {
    'chunks: for chunk in raw.utf8_chunks() {
        for c in chunk.valid().chars() {
            if c.is_control() || c == ';' || c == ':' {
                continue;
            }
            if out.len() + c.len_utf8() > MAX_ID_LEN {
                break 'chunks;
            }
            out.push(c);
        }
    }
}

fn parse_id_param(raw_params: &[u8]) -> Option<String> {
    let mut id: Option<String> = None;
    for item in raw_params.split(|&b| b == b':') {
        let Some(eq_pos) = item.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (key, rest) = item.split_at(eq_pos);
        if key != b"id" {
            continue;
        }
        let val = &rest[1..];
        let mut sanitized = String::with_capacity(val.len().min(MAX_ID_LEN));
        append_sanitized_id(val, &mut sanitized);
        id = if sanitized.is_empty() {
            None
        } else {
            Some(sanitized)
        };
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString as _;
    use core::num::NonZeroU16;

    fn nz(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }

    fn parser(rows: u16, cols: u16, scrollback: usize) -> crate::Parser {
        crate::Parser::new(nz(rows), nz(cols), scrollback)
    }

    #[test]
    fn screen_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<crate::Screen>();
        assert_send_sync::<Hyperlink>();
    }

    #[test]
    fn basic_osc8_bel_and_st_terminators() {
        let mut p = parser(4, 40, 0);
        p.process(
            b"pre \x1b]8;id=link1;https://example.com\x1b\\ST\x1b]8;;\x1b\\ \
              \x1b]8;id=link2;https://rust-lang.org\x07BEL\x1b]8;;\x07 post",
        );
        let screen = p.screen();

        assert_eq!(screen.hyperlink(0, 0), None);
        assert_eq!(screen.cell(0, 0).unwrap().hyperlink_id(), 0);
        assert_eq!(screen.hyperlink(0, 3), None);

        let st_link = Hyperlink {
            id: "link1".to_string(),
            uri: "https://example.com".to_string(),
        };
        assert_eq!(screen.hyperlink(0, 4), Some(&st_link));
        assert_eq!(screen.hyperlink(0, 5), Some(&st_link));
        let st_id = screen.cell(0, 4).unwrap().hyperlink_id();
        assert_ne!(st_id, 0);
        assert_eq!(screen.hyperlink_by_id(st_id), Some(&st_link));
        assert_eq!(st_link.id(), "link1");
        assert_eq!(st_link.uri(), "https://example.com");

        assert_eq!(screen.hyperlink(0, 6), None);

        let bel_link = Hyperlink {
            id: "link2".to_string(),
            uri: "https://rust-lang.org".to_string(),
        };
        assert_eq!(screen.hyperlink(0, 7), Some(&bel_link));
        assert_eq!(screen.hyperlink(0, 8), Some(&bel_link));
        assert_eq!(screen.hyperlink(0, 9), Some(&bel_link));
        assert_eq!(screen.hyperlink(0, 10), None);
        assert_eq!(screen.active_hyperlink(), None);
    }

    #[test]
    fn sgr_zero_preserves_active_hyperlink() {
        let mut p = parser(4, 40, 0);
        p.process(
            b"\x1b]8;id=sgr;https://example.com\x1b\\\x1b[1;31mA\x1b[0mB\x1b[mC\x1b]8;;\x1b\\D",
        );
        let screen = p.screen();

        let expected = Hyperlink {
            id: "sgr".to_string(),
            uri: "https://example.com".to_string(),
        };
        assert!(screen.cell(0, 0).unwrap().bold());
        assert_eq!(screen.cell(0, 0).unwrap().fgcolor(), crate::Color::Idx(1));
        assert_eq!(screen.hyperlink(0, 0), Some(&expected));

        assert!(!screen.cell(0, 1).unwrap().bold());
        assert_eq!(screen.cell(0, 1).unwrap().fgcolor(), crate::Color::Default);
        assert_eq!(screen.hyperlink(0, 1), Some(&expected));

        assert!(!screen.cell(0, 2).unwrap().bold());
        assert_eq!(screen.hyperlink(0, 2), Some(&expected));

        assert_eq!(screen.hyperlink(0, 3), None);
    }

    #[test]
    fn erase_operations_do_not_stamp_active_hyperlink() {
        let mut p = parser(4, 10, 0);
        p.process(b"0123456789\r\nABCDEFGHIJ");
        p.process(b"\x1b]8;id=act;https://example.com\x1b\\");

        // EL 0 from (0, 5) onward
        p.process(b"\x1b[1;6H\x1b[K");
        for col in 5..10 {
            assert_eq!(p.screen().hyperlink(0, col), None);
        }

        // ECH 2 at (1, 2)
        p.process(b"\x1b[2;3H\x1b[2X");
        assert_eq!(p.screen().hyperlink(1, 2), None);
        assert_eq!(p.screen().hyperlink(1, 3), None);

        // ICH 2 and DCH 2 at (1, 0)
        p.process(b"\x1b[2;1H\x1b[2@\x1b[2P");
        assert_eq!(p.screen().hyperlink(1, 8), None);
        assert_eq!(p.screen().hyperlink(1, 9), None);

        // ED 2 clears whole screen without stamping hyperlink, yet active link remains open
        p.process(b"\x1b[2J");
        for row in 0..4 {
            for col in 0..10 {
                assert_eq!(p.screen().hyperlink(row, col), None);
            }
        }
        p.process(b"\x1b[1;1HX");
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some("https://example.com"),
        );
    }

    #[test]
    fn wrapped_multiline_preserves_explicit_and_synthesized_ids() {
        let mut p = parser(4, 6, 0);
        p.process(b"\x1b]8;id=wrap;https://example.com\x1b\\HelloWorld\x1b]8;;\x1b\\\r\n");
        p.process(b"\x1b]8;;https://auto.example\x1b\\12345678\x1b]8;;\x1b\\");
        p.process(b"\x1b]8;;https://auto.example\x1b\\9\x1b]8;;\x1b\\");

        let screen = p.screen();
        assert!(screen.row_wrapped(0));
        let explicit = Hyperlink {
            id: "wrap".to_string(),
            uri: "https://example.com".to_string(),
        };
        for col in 0..6 {
            assert_eq!(screen.hyperlink(0, col), Some(&explicit));
        }
        for col in 0..4 {
            assert_eq!(screen.hyperlink(1, col), Some(&explicit));
        }
        assert_eq!(screen.hyperlink(1, 4), None);

        // Auto-synthesized id shared across wrapped rows 2 and 3
        assert!(screen.row_wrapped(2));
        let auto_first = screen.hyperlink(2, 0).unwrap().clone();
        assert_eq!(auto_first.uri(), "https://auto.example");
        assert_ne!(auto_first.id(), "");
        for col in 0..6 {
            assert_eq!(screen.hyperlink(2, col), Some(&auto_first));
        }
        assert_eq!(screen.hyperlink(3, 0), Some(&auto_first));
        assert_eq!(screen.hyperlink(3, 1), Some(&auto_first));

        // Second separate OSC 8 open to the same URI gets a distinct synthesized id
        let auto_second = screen.hyperlink(3, 2).unwrap();
        assert_eq!(auto_second.uri(), "https://auto.example");
        assert_ne!(auto_second.id(), auto_first.id());
    }

    #[test]
    fn semicolon_inside_uri_preserved() {
        let mut p = parser(2, 40, 0);
        p.process(b"\x1b]8;id=semi;https://example.com/a;b=1;c=2\x1b\\go\x1b]8;;\x1b\\");
        assert_eq!(
            p.screen().hyperlink(0, 0),
            Some(&Hyperlink {
                id: "semi".to_string(),
                uri: "https://example.com/a;b=1;c=2".to_string(),
            }),
        );
    }

    #[test]
    fn control_byte_sanitization_and_length_limits() {
        // Direct parser boundary tests for control chars (including raw C1 & UTF-8 C1)
        let parsed = parse_osc8(
            b"foo=bar:id=ab\x01\x7f\xc2\x85;\x9bcd:baz=1",
            b"https://example.com/caf\xc3\xa9/\x01\x7f\xc2\x9b\x90ok",
            &[b"p=1"],
        )
        .unwrap();
        assert_eq!(parsed.0.as_deref(), Some("abcd"));
        assert_eq!(parsed.1, "https://example.com/café/ok;p=1");

        // Control-only URI closes active link
        assert_eq!(parse_osc8(b"", b"\x01\x1f\x7f\xc2\x85", &[]), None);

        // Over-256-byte id capped at 256 bytes on UTF-8 boundary
        let long_id = format!("id={}", "a".repeat(300));
        let (capped_id, _) = parse_osc8(long_id.as_bytes(), b"https://example.com", &[]).unwrap();
        assert_eq!(capped_id.unwrap().len(), MAX_ID_LEN);

        // 4096-byte URI accepted; 4097-byte URI rejected and clears prior active link
        let mut p = parser(2, 20, 0);
        let ok_uri = format!("https://example.com/{}", "x".repeat(MAX_URI_LEN - 20));
        assert_eq!(ok_uri.len(), MAX_URI_LEN);
        p.process(format!("\x1b]8;id=ok;{ok_uri}\x1b\\A").as_bytes());
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some(ok_uri.as_str())
        );

        let too_long_uri = format!("https://example.com/{}", "x".repeat(MAX_URI_LEN - 19));
        assert_eq!(too_long_uri.len(), MAX_URI_LEN + 1);
        p.process(format!("\x1b]8;id=bad;{too_long_uri}\x1b\\B").as_bytes());
        assert_eq!(p.screen().hyperlink(0, 1), None);
        assert_eq!(p.screen().active_hyperlink(), None);

        // Hyperlink::new enforces the same wire-safety invariants at construction.
        let constructed = Hyperlink::new(
            "p1-\x1b[31m;bad:\x07id\n",
            "https://example.com/\x1b]0;pwn\x07path\nok;q=1",
        );
        assert_eq!(constructed.id(), "p1-[31mbadid");
        assert_eq!(constructed.uri(), "https://example.com/]0;pwnpathok;q=1");
    }

    #[test]
    fn state_formatted_and_rows_formatted_round_trip_and_close_osc8() {
        let mut src = parser(4, 10, 0);
        // Intentionally leave the second hyperlink unclosed on src
        src.process(
            b"\x1b]8;id=l1;https://a.example/x;y=1\x1b\\\x1b[32mHelloWorld\x1b]8;;\x1b\\\r\n\
              plain \x1b]8;;https://b.example\x1b\\openlink",
        );

        let state = src.screen().state_formatted();
        let mut dst = parser(4, 10, 0);
        dst.process(state.as_bytes());
        // Active hyperlink must be closed after replaying state_formatted
        assert_eq!(dst.screen().active_hyperlink(), None);
        for row in 0..4 {
            for col in 0..10 {
                assert_eq!(
                    dst.screen().cell(row, col).unwrap().contents(),
                    src.screen().cell(row, col).unwrap().contents(),
                    "contents mismatch at ({row}, {col})",
                );
                assert_eq!(
                    dst.screen().hyperlink(row, col),
                    src.screen().hyperlink(row, col),
                    "hyperlink mismatch at ({row}, {col})",
                );
            }
        }
        // Writing trailing text after replay must not inherit the unclosed link
        dst.process(b"!");
        let (cr, cc) = dst.screen().cursor_position();
        assert_eq!(dst.screen().hyperlink(cr, cc.saturating_sub(1)), None);

        // Verify rows_formatted closes OSC 8 at the end of EVERY row and preserves IDs
        let mut row_dst = parser(4, 10, 0);
        let rows: Vec<String> = src.screen().rows_formatted(0, 10).collect();
        for (i, row_str) in rows.iter().enumerate() {
            row_dst.process(format!("\x1b[{};1H\x1b[m{row_str}", i + 1).as_bytes());
            assert_eq!(
                row_dst.screen().active_hyperlink(),
                None,
                "row {i} leaked an open OSC 8 hyperlink",
            );
        }
        for row in 0..4 {
            for col in 0..10 {
                assert_eq!(
                    row_dst.screen().hyperlink(row, col),
                    src.screen().hyperlink(row, col),
                    "rows_formatted hyperlink mismatch at ({row}, {col})",
                );
            }
        }
    }

    #[test]
    fn contents_diff_and_rows_diff_update_and_close_hyperlinks() {
        let mut p = parser(2, 15, 0);
        p.process(b"\x1b]8;id=a;https://a.example\x1b\\hello\x1b]8;;\x1b\\ world");
        let prev = p.screen().clone();

        // Change "hello" to link B, and link "world" to link C (left open on source)
        p.process(
            b"\x1b[1;1H\x1b]8;id=b;https://b.example\x1b\\hello\x1b]8;;\x1b\\ \
              \x1b]8;id=c;https://c.example\x1b\\world",
        );

        let mut mirror = parser(2, 15, 0);
        mirror.process(prev.contents_formatted().as_bytes());
        mirror.process(p.screen().contents_diff(&prev).as_bytes());
        assert_eq!(mirror.screen().active_hyperlink(), None);

        for col in 0..15 {
            assert_eq!(
                mirror.screen().hyperlink(0, col),
                p.screen().hyperlink(0, col),
                "diff hyperlink mismatch at col {col}",
            );
        }

        // Now clear hyperlink on "hello" without changing text
        let prev2 = p.screen().clone();
        p.process(b"\x1b[1;1H\x1b]8;;\x1b\\hello");
        mirror.process(p.screen().contents_diff(&prev2).as_bytes());
        assert_eq!(mirror.screen().active_hyperlink(), None);
        for col in 0..5 {
            assert_eq!(mirror.screen().hyperlink(0, col), None);
        }
        assert_eq!(
            mirror.screen().hyperlink(0, 6).map(Hyperlink::uri),
            Some("https://c.example"),
        );

        // Verify rows_diff also closes open OSC 8
        let mut row_mirror = parser(2, 15, 0);
        row_mirror.process(prev.contents_formatted().as_bytes());
        for (i, diff_row) in p.screen().rows_diff(&prev, 0, 15).enumerate() {
            row_mirror.process(format!("\x1b[{};1H{diff_row}", i + 1).as_bytes());
            assert_eq!(row_mirror.screen().active_hyperlink(), None);
        }
    }

    #[test]
    fn contents_diff_handles_divergent_slot_ids_after_gc() {
        let mut p = parser(2, 12, 0);
        p.process(b"\x1b]8;id=same;https://same.example\x1b\\hello\x1b]8;;\x1b\\");
        let prev = p.screen().clone();

        // Churn enough hyperlinks to trigger GC and reuse slot 1 for a different link.
        for i in 0..600_u32 {
            p.process(
                format!("\x1b[2;1H\x1b]8;id=c{i};https://churn.example/{i}\x1b\\X\x1b]8;;\x1b\\")
                    .as_bytes(),
            );
        }
        p.process(
            b"\x1b[1;1H\x1b]8;id=new;https://new.example\x1b\\hello\x1b]8;;\x1b\\\x1b[2;1H\x1b[K",
        );

        let mut mirror = parser(2, 12, 0);
        mirror.process(prev.contents_formatted().as_bytes());
        mirror.process(p.screen().contents_diff(&prev).as_bytes());
        assert_eq!(mirror.screen().active_hyperlink(), None);
        for col in 0..5 {
            assert_eq!(
                mirror.screen().hyperlink(0, col),
                Some(&Hyperlink {
                    id: "new".to_string(),
                    uri: "https://new.example".to_string(),
                }),
            );
        }
    }

    #[test]
    fn on_scroll_write_formatted_basic_and_newline_pending() {
        struct FirstOutput(bool);

        impl core::fmt::Write for FirstOutput {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                if s.is_empty() {
                    return Ok(());
                }
                self.0 = s.starts_with('\n');
                Err(core::fmt::Error)
            }
        }

        struct ScrollRecorder {
            rows: Vec<(String, bool)>,
        }

        impl crate::Callbacks for ScrollRecorder {
            fn on_scroll(
                &mut self,
                contents: crate::capture::RowContents<'_>,
                alternate_screen: bool,
            ) {
                if alternate_screen {
                    return;
                }
                let mut text = String::new();
                let mut state = crate::capture::BasicFormattedCaptureState::new();
                contents
                    .write_formatted_basic(&mut text, &mut state)
                    .unwrap();

                let mut probe = FirstOutput(false);
                let _ = contents.write_formatted_basic(&mut probe, &mut state);
                let wrapped = !probe.0;
                self.rows.push((text, wrapped));
            }
        }

        let mut p =
            crate::Parser::new_with_callbacks(nz(2), nz(6), 0, ScrollRecorder { rows: Vec::new() });
        // Wrapped link across two rows, then a row with two links separated by an untouched gap, then scroll off
        p.process(b"\x1b]8;id=w1;https://wrap.example\x1b\\abcdefghi\x1b]8;;\x1b\\\r\n");
        p.process(
            b"\x1b]8;id=g1;https://a.example\x1b\\A\x1b]8;;\x1b\\\x1b[2C\
              \x1b]8;id=g2;https://b.example\x1b\\B\x1b]8;;\x1b\\\r\n\r\n",
        );

        let recorded = &p.callbacks().rows;
        assert!(recorded.len() >= 3);
        assert!(recorded[0].1, "row 0 should be marked wrapped");
        assert!(!recorded[1].1, "row 1 should not be marked wrapped");
        assert!(!recorded[2].1, "row 2 should not be marked wrapped");

        // Every captured row must close OSC 8 cleanly and round-trip via a second parser.
        let mut replay = parser(3, 6, 0);
        for (idx, (row_text, _)) in recorded.iter().take(3).enumerate() {
            replay.process(format!("\x1b[{};1H\x1b[m{row_text}", idx + 1).as_bytes());
            assert_eq!(
                replay.screen().active_hyperlink(),
                None,
                "scrolled row {idx} leaked open OSC 8",
            );
        }
        assert_eq!(
            replay.screen().hyperlink(0, 0).map(Hyperlink::id),
            Some("w1"),
        );
        assert_eq!(
            replay.screen().hyperlink(1, 0).map(Hyperlink::id),
            Some("w1"),
        );
        assert_eq!(
            replay.screen().hyperlink(2, 0).map(Hyperlink::id),
            Some("g1"),
        );
        // Untouched gap between A and B must NOT inherit g1
        assert_eq!(replay.screen().hyperlink(2, 1), None);
        assert_eq!(replay.screen().hyperlink(2, 2), None);
        assert_eq!(
            replay.screen().hyperlink(2, 3).map(Hyperlink::id),
            Some("g2"),
        );

        // Verify basic_formatted_to_plain and basic_formatted_rows ignore OSC 8 (including 'm' in .com)
        let mut basic_p = parser(2, 20, 0);
        basic_p.process(b"\x1b]8;id=m;https://example.com\x1b\\click\x1b]8;;\x1b\\ me");
        let basic = basic_p.screen().contents_formatted_basic();
        let plain: String = crate::capture::basic_formatted_to_plain(&basic).collect();
        assert_eq!(plain, "click me\n");
        let split_rows: Vec<&str> = crate::capture::basic_formatted_rows(&basic, 20).collect();
        assert_eq!(split_rows.len(), 2);
        let row0_plain: String = crate::capture::basic_formatted_to_plain(split_rows[0]).collect();
        assert_eq!(row0_plain, "click me");
    }

    #[test]
    fn hyperlink_table_gc_reclaims_unreferenced_links_and_preserves_roots() {
        let mut p = parser(2, 20, 2);

        // Save a hyperlink in DECSC saved_attrs to verify GC preserves saved_attrs root
        p.process(b"\x1b]8;id=saved;https://saved.example\x1b\\\x1b7\x1b]8;;\x1b\\");

        // Emit 700 distinct hyperlinks scrolling off screen & scrollback
        for i in 0..700_u32 {
            p.process(
                format!("\x1b]8;id=l{i};https://example.com/{i}\x1b\\X\x1b]8;;\x1b\\\r\n")
                    .as_bytes(),
            );
        }

        // GC should have reclaimed dead links well below 700
        assert!(
            p.screen().hyperlink_table_len() < 200,
            "expected GC to reclaim scrolled-off hyperlinks, got {}",
            p.screen().hyperlink_table_len(),
        );

        // Visible row and scrollback links must still resolve
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some("https://example.com/699"),
        );
        p.screen_mut().set_scrollback(2);
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some("https://example.com/697"),
        );
        p.screen_mut().set_scrollback(0);

        // DECRC restores the saved hyperlink which survived GC
        p.process(b"\x1b8Y");
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some("https://saved.example"),
        );

        // ED 2 + clear_scrollback + closing active link reclaims everything except saved_attrs
        p.process(b"\x1b]8;;\x1b\\\x1b[2J");
        p.screen_mut().clear_scrollback();
        assert_eq!(p.screen().hyperlink_table_len(), 1);
    }

    #[test]
    fn hyperlink_table_exhaustion_degrades_gracefully() {
        let mut table = HyperlinkTable::new();
        for i in 1..=usize::from(u16::MAX) {
            let id = table.insert_new(Hyperlink {
                id: format!("id{i}"),
                uri: format!("https://example.com/{i}"),
            });
            assert_ne!(id, 0);
        }
        // All 65,535 slots occupied: next insert returns 0 without panicking
        let overflow = table.insert_new(Hyperlink {
            id: "overflow".to_string(),
            uri: "https://example.com/overflow".to_string(),
        });
        assert_eq!(overflow, 0);
    }

    #[test]
    fn alternate_screen_isolation_and_ris_reset() {
        let mut p = parser(3, 20, 0);
        p.process(b"\x1b]8;id=pri;https://primary.example\x1b\\PRI\x1b]8;;\x1b\\");

        // Enter alternate screen (1049) and write a different link
        p.process(b"\x1b[?1049h\x1b]8;id=alt;https://alt.example\x1b\\ALT\x1b]8;;\x1b\\");
        assert!(p.screen().alternate_screen());
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some("https://alt.example"),
        );

        // Trigger GC while on alternate screen; primary grid link must stay alive
        for i in 0..600_u32 {
            p.process(
                format!("\x1b[2;1H\x1b]8;id=a{i};https://tmp.example/{i}\x1b\\Z\x1b]8;;\x1b\\")
                    .as_bytes(),
            );
        }

        // Exit alternate screen: primary grid link is intact and alt link is not visible
        p.process(b"\x1b[?1049l");
        assert!(!p.screen().alternate_screen());
        assert_eq!(
            p.screen().hyperlink(0, 0).map(Hyperlink::uri),
            Some("https://primary.example"),
        );
        assert_eq!(p.screen().hyperlink(1, 0), None);

        // RIS resets active link, cells, and table completely
        p.process(b"\x1b]8;id=open;https://open.example\x1b\\");
        assert!(p.screen().active_hyperlink().is_some());
        p.process(b"\x1bc");
        assert_eq!(p.screen().active_hyperlink(), None);
        assert_eq!(p.screen().hyperlink(0, 0), None);
        assert_eq!(p.screen().hyperlink_table_len(), 0);
    }

    #[test]
    fn row_hyperlink_budget_caps_amplification_and_preserves_text_and_sgr() {
        const COLS: u16 = 200;
        let mut p = parser(2, COLS, 0);
        let empty = p.screen().clone();

        let long_uri = format!("https://example.com/{}", "a".repeat(3980));
        assert_eq!(long_uri.len(), 4000);

        // Row 0: alternating 4 KB OSC 8 link and plain cells with distinct SGR styles.
        let mut input = String::new();
        for col in 0..COLS {
            let ch = char::from(b'A' + u8::try_from(col % 26).unwrap());
            if col % 2 == 0 {
                let _ = core::fmt::Write::write_fmt(
                    &mut input,
                    format_args!("\x1b[1;31m\x1b]8;id=l{col};{long_uri}\x1b\\{ch}"),
                );
            } else {
                let _ = core::fmt::Write::write_fmt(
                    &mut input,
                    format_args!("\x1b]8;;\x1b\\\x1b[0;32m{ch}"),
                );
            }
        }
        // Row 1: one 4 KB OSC 8 link spanning all 200 columns must cost only one open.
        let _ = core::fmt::Write::write_fmt(
            &mut input,
            format_args!(
                "\x1b[2;1H\x1b[0;34m\x1b]8;id=span;{long_uri}\x1b\\{}\x1b]8;;\x1b\\",
                "z".repeat(usize::from(COLS)),
            ),
        );
        p.process(input.as_bytes());

        let assert_replayed_rows = |replayed: &crate::Screen, label: &str| {
            assert_eq!(
                replayed.active_hyperlink(),
                None,
                "{label} leaked open OSC 8"
            );
            for col in 0..COLS {
                let expected_ch = char::from(b'A' + u8::try_from(col % 26).unwrap()).to_string();
                let cell = replayed.cell(0, col).unwrap();
                assert_eq!(
                    cell.contents(),
                    expected_ch,
                    "{label} text mismatch at {col}"
                );
                if col % 2 == 0 {
                    assert!(cell.bold(), "{label} bold mismatch at {col}");
                    assert_eq!(
                        cell.fgcolor(),
                        crate::Color::Idx(1),
                        "{label} fg mismatch at {col}"
                    );
                } else {
                    assert!(!cell.bold(), "{label} bold mismatch at {col}");
                    assert_eq!(
                        cell.fgcolor(),
                        crate::Color::Idx(2),
                        "{label} fg mismatch at {col}"
                    );
                    assert_eq!(
                        replayed.hyperlink(0, col),
                        None,
                        "{label} plain cell {col} inherited hyperlink"
                    );
                }
            }
            assert_eq!(
                replayed.hyperlink(0, 0).map(Hyperlink::id),
                Some("l0"),
                "{label} dropped first link within budget"
            );
            assert_eq!(
                replayed.hyperlink(0, COLS - 2),
                None,
                "{label} exceeded per-row hyperlink budget"
            );

            // Row 1 continuing an already-open hyperlink must preserve all 200 cells.
            for col in 0..COLS {
                let cell = replayed.cell(1, col).unwrap();
                assert_eq!(cell.contents(), "z");
                assert_eq!(cell.fgcolor(), crate::Color::Idx(4));
                assert_eq!(
                    replayed.hyperlink(1, col).map(Hyperlink::id),
                    Some("span"),
                    "{label} dropped continued link at row 1 col {col}"
                );
            }
        };

        // 1. rows_formatted / contents_formatted
        let formatted_rows: Vec<String> = p.screen().rows_formatted(0, COLS).collect();
        assert!(
            formatted_rows[0].len() <= MAX_ROW_HYPERLINK_BYTES + 2048,
            "rows_formatted row 0 too large: {} bytes",
            formatted_rows[0].len(),
        );
        let mut replay_formatted = parser(2, COLS, 0);
        replay_formatted.process(p.screen().contents_formatted().as_bytes());
        assert_replayed_rows(replay_formatted.screen(), "contents_formatted");

        // 2. contents_formatted_basic
        let basic = p.screen().contents_formatted_basic();
        let basic_rows: Vec<&str> = basic.split('\n').collect();
        assert!(
            basic_rows[0].len() <= MAX_ROW_HYPERLINK_BYTES + 2048,
            "contents_formatted_basic row 0 too large: {} bytes",
            basic_rows[0].len(),
        );
        let mut replay_basic = parser(2, COLS, 0);
        for (idx, row_str) in basic_rows.iter().enumerate() {
            replay_basic.process(format!("\x1b[{};1H\x1b[m{row_str}", idx + 1).as_bytes());
            assert_eq!(replay_basic.screen().active_hyperlink(), None);
        }
        assert_replayed_rows(replay_basic.screen(), "contents_formatted_basic");

        // 3. rows_diff / contents_diff
        let diff_rows: Vec<String> = p.screen().rows_diff(&empty, 0, COLS).collect();
        assert!(
            diff_rows[0].len() <= MAX_ROW_HYPERLINK_BYTES + 2048,
            "rows_diff row 0 too large: {} bytes",
            diff_rows[0].len(),
        );
        let mut replay_diff = parser(2, COLS, 0);
        replay_diff.process(empty.contents_formatted().as_bytes());
        replay_diff.process(p.screen().contents_diff(&empty).as_bytes());
        assert_replayed_rows(replay_diff.screen(), "contents_diff");
    }

    #[test]
    fn osc8_rejects_semicolon_truncated_uris_past_vte_param_limit() {
        let mut p = parser(2, 40, 0);

        // Two semicolons inside the URI (5 OSC params total) are preserved intact.
        p.process(b"\x1b]8;id=ok;https://example.com/a;b=1;c=2\x1b\\A");
        assert_eq!(
            p.screen().hyperlink(0, 0),
            Some(&Hyperlink::new("ok", "https://example.com/a;b=1;c=2")),
        );

        // 14 semicolons inside the URI exceed vte's 16-param cap; must reject and clear
        // the prior active hyperlink instead of storing a silently truncated URL.
        let many_semis: String = (0..15)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(";");
        p.process(format!("\x1b]8;id=trunc;https://example.com/{many_semis}\x1b\\B").as_bytes());
        assert_eq!(p.screen().hyperlink(0, 1), None);
        assert_eq!(p.screen().active_hyperlink(), None);
    }
}
