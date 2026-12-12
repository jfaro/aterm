//! Translation from crossterm key and mouse events to what is sent to a pane.

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use vt100::MouseProtocolEncoding;
use vt100::MouseProtocolMode;

#[derive(Debug, PartialEq)]
pub enum PaneInput {
    /// A text literal.
    Text(String),

    /// Pasted text. The server frames it for the pane's paste mode.
    Paste(String),

    /// A key name understood by [`crate::keys::encode`].
    Key(String),
}

pub fn is_prefix(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL)
}

pub fn translate(key: &KeyEvent) -> Option<PaneInput> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // BackTab is crossterm's own name for Shift+Tab.
    let shift = key.modifiers.contains(KeyModifiers::SHIFT) || key.code == KeyCode::BackTab;

    if let KeyCode::Char(c) = key.code {
        return Some(match (ctrl, alt) {
            (true, true) => PaneInput::Key(format!("alt-ctrl-{c}")),
            (true, false) => PaneInput::Key(format!("ctrl-{c}")),
            (false, true) => PaneInput::Key(format!("alt-{c}")),
            (false, false) => PaneInput::Text(c.to_string()),
        });
    }

    let base = match key.code {
        KeyCode::Enter => "enter".to_owned(),
        KeyCode::Tab | KeyCode::BackTab => "tab".to_owned(),
        KeyCode::Backspace => "backspace".to_owned(),
        KeyCode::Esc => "esc".to_owned(),
        KeyCode::Up => "up".to_owned(),
        KeyCode::Down => "down".to_owned(),
        KeyCode::Left => "left".to_owned(),
        KeyCode::Right => "right".to_owned(),
        KeyCode::Home => "home".to_owned(),
        KeyCode::End => "end".to_owned(),
        KeyCode::PageUp => "pageup".to_owned(),
        KeyCode::PageDown => "pagedown".to_owned(),
        KeyCode::Delete => "delete".to_owned(),
        KeyCode::Insert => "insert".to_owned(),
        KeyCode::F(n) => format!("f{n}"),
        _ => return None,
    };

    let ctrl_prefix = if ctrl { "ctrl-" } else { "" };
    let alt_prefix = if alt { "alt-" } else { "" };
    let shift_prefix = if shift { "shift-" } else { "" };
    Some(PaneInput::Key(format!(
        "{ctrl_prefix}{alt_prefix}{shift_prefix}{base}"
    )))
}

/// Bytes reporting one wheel notch at the 0-based cell (`col`, `row`) to a
/// program that turned on mouse reporting, or `None` if it hasn't.
pub fn encode_wheel(up: bool, col: u16, row: u16, screen: &vt100::Screen) -> Option<String> {
    if screen.mouse_protocol_mode() == MouseProtocolMode::None {
        return None;
    }

    let button: u32 = if up { 64 } else { 65 };
    Some(encode_mouse_event(
        screen.mouse_protocol_encoding(),
        button,
        col,
        row,
        true,
    ))
}

/// Bytes reporting a click at the 0-based cell (`col`, `row`) to a program
/// that turned on mouse reporting, or `None` if it hasn't.
pub fn encode_mouse_click(
    button: MouseButton,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
    screen: &vt100::Screen,
) -> Option<String> {
    let emit_release = match screen.mouse_protocol_mode() {
        MouseProtocolMode::None => return None,
        MouseProtocolMode::Press => false,
        MouseProtocolMode::PressRelease
        | MouseProtocolMode::ButtonMotion
        | MouseProtocolMode::AnyMotion => true,
    };

    let base: u32 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let mut mod_bits: u32 = 0;
    if modifiers.contains(KeyModifiers::SHIFT) {
        mod_bits |= 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        mod_bits |= 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        mod_bits |= 16;
    }

    let cb = base | mod_bits;
    let encoding = screen.mouse_protocol_encoding();
    let mut report = encode_mouse_event(encoding, cb, col, row, true);
    if emit_release {
        let release_cb = match encoding {
            MouseProtocolEncoding::Sgr => cb,
            MouseProtocolEncoding::Utf8 | MouseProtocolEncoding::Default => 3 | mod_bits,
        };
        report.push_str(&encode_mouse_event(encoding, release_cb, col, row, false));
    }
    Some(report)
}

fn encode_mouse_event(
    encoding: MouseProtocolEncoding,
    button: u32,
    col: u16,
    row: u16,
    pressed: bool,
) -> String {
    let (col, row) = (u32::from(col) + 1, u32::from(row) + 1);
    let legacy = |max: u32| -> String {
        [button, col, row]
            .iter()
            .filter_map(|v| char::from_u32((v + 32).min(max)))
            .collect()
    };

    match encoding {
        MouseProtocolEncoding::Sgr => {
            let suffix = if pressed { 'M' } else { 'm' };
            format!("\x1b[<{button};{col};{row}{suffix}")
        }
        MouseProtocolEncoding::Utf8 => format!("\x1b[M{}", legacy(2047)),

        // Values above 127 would be mangled into UTF-8 on the way to the pane.
        MouseProtocolEncoding::Default => format!("\x1b[M{}", legacy(127)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_reports_follow_the_programs_mouse_modes() {
        let mut parser = vt100::Parser::new(crate::non_zero(10), crate::non_zero(10), 0);
        assert_eq!(encode_wheel(true, 0, 0, parser.screen()), None);

        parser.process(b"\x1b[?1000h");
        assert_eq!(
            encode_wheel(true, 2, 4, parser.screen()).as_deref(),
            Some("\x1b[M`#%")
        );

        parser.process(b"\x1b[?1006h");
        assert_eq!(
            encode_wheel(false, 2, 4, parser.screen()).as_deref(),
            Some("\x1b[<65;3;5M")
        );
    }

    /// Verifies that click reports follow mouse protocol mode, encoding, button, and modifiers.
    #[test]
    fn click_reports_follow_mouse_modes_encodings_buttons_and_modifiers() {
        let mut parser =
            vt100::Parser::new(super::super::non_zero(10), super::super::non_zero(10), 0);
        assert_eq!(
            encode_mouse_click(MouseButton::Left, KeyModifiers::NONE, 2, 4, parser.screen()),
            None
        );

        // X10 Press-only mode (?9h): emits press only.
        parser.process(b"\x1b[?9h");
        assert_eq!(
            encode_mouse_click(MouseButton::Left, KeyModifiers::NONE, 2, 4, parser.screen())
                .as_deref(),
            Some("\x1b[M #%")
        );
        parser.process(b"\x1b[?1006h");
        assert_eq!(
            encode_mouse_click(
                MouseButton::Right,
                KeyModifiers::SHIFT,
                2,
                4,
                parser.screen()
            )
            .as_deref(),
            Some("\x1b[<6;3;5M")
        );

        // PressRelease (?1000h), ButtonMotion (?1002h), AnyMotion (?1003h): press + release.
        for mode_seq in [b"\x1b[?1000h".as_slice(), b"\x1b[?1002h", b"\x1b[?1003h"] {
            let mut p =
                vt100::Parser::new(super::super::non_zero(10), super::super::non_zero(10), 0);
            p.process(mode_seq);
            p.process(b"\x1b[?1006h");
            assert_eq!(
                encode_mouse_click(MouseButton::Left, KeyModifiers::NONE, 2, 4, p.screen())
                    .as_deref(),
                Some("\x1b[<0;3;5M\x1b[<0;3;5m")
            );
            assert_eq!(
                encode_mouse_click(MouseButton::Middle, KeyModifiers::NONE, 2, 4, p.screen())
                    .as_deref(),
                Some("\x1b[<1;3;5M\x1b[<1;3;5m")
            );
            assert_eq!(
                encode_mouse_click(MouseButton::Right, KeyModifiers::NONE, 2, 4, p.screen())
                    .as_deref(),
                Some("\x1b[<2;3;5M\x1b[<2;3;5m")
            );
        }

        // SGR modifiers: Shift (4), Alt (8), Control (16), and combined (28).
        parser.process(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            encode_mouse_click(
                MouseButton::Left,
                KeyModifiers::SHIFT,
                0,
                0,
                parser.screen()
            )
            .as_deref(),
            Some("\x1b[<4;1;1M\x1b[<4;1;1m")
        );
        assert_eq!(
            encode_mouse_click(
                MouseButton::Middle,
                KeyModifiers::ALT,
                0,
                0,
                parser.screen()
            )
            .as_deref(),
            Some("\x1b[<9;1;1M\x1b[<9;1;1m")
        );
        assert_eq!(
            encode_mouse_click(
                MouseButton::Right,
                KeyModifiers::CONTROL,
                0,
                0,
                parser.screen()
            )
            .as_deref(),
            Some("\x1b[<18;1;1M\x1b[<18;1;1m")
        );
        assert_eq!(
            encode_mouse_click(
                MouseButton::Left,
                KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL,
                2,
                4,
                parser.screen()
            )
            .as_deref(),
            Some("\x1b[<28;3;5M\x1b[<28;3;5m")
        );

        // Default legacy encoding: press with cb, release with 3 | mod_bits; coords clamp at 127.
        let mut default_parser =
            vt100::Parser::new(super::super::non_zero(10), super::super::non_zero(10), 0);
        default_parser.process(b"\x1b[?1000h");
        assert_eq!(
            encode_mouse_click(
                MouseButton::Left,
                KeyModifiers::NONE,
                2,
                4,
                default_parser.screen()
            )
            .as_deref(),
            Some("\x1b[M #%\x1b[M##%")
        );
        assert_eq!(
            encode_mouse_click(
                MouseButton::Right,
                KeyModifiers::SHIFT | KeyModifiers::CONTROL,
                2,
                4,
                default_parser.screen()
            )
            .as_deref(),
            // Press cb = 2 | 4 | 16 = 22 -> 54 ('6'); release cb = 3 | 4 | 16 = 23 -> 55 ('7').
            Some("\x1b[M6#%\x1b[M7#%")
        );
        assert_eq!(
            encode_mouse_click(
                MouseButton::Left,
                KeyModifiers::NONE,
                100,
                120,
                default_parser.screen()
            )
            .as_deref(),
            Some("\x1b[M \x7f\x7f\x1b[M#\x7f\x7f")
        );

        // UTF-8 encoding (?1005h): encodes coordinates above 95 as UTF-8 instead of clamping to 127.
        default_parser.process(b"\x1b[?1005h");
        assert_eq!(
            encode_mouse_click(
                MouseButton::Left,
                KeyModifiers::NONE,
                100,
                120,
                default_parser.screen()
            )
            .as_deref(),
            // col 100 -> 101 + 32 = 133 (U+0085), row 120 -> 121 + 32 = 153 (U+0099).
            Some("\x1b[M \u{85}\u{99}\x1b[M#\u{85}\u{99}")
        );
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn translates_keys() {
        assert_eq!(
            translate(&key(KeyCode::Char('x'), KeyModifiers::NONE)),
            Some(PaneInput::Text("x".into()))
        );
        assert_eq!(
            translate(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(PaneInput::Key("ctrl-c".into()))
        );
        assert_eq!(
            translate(&key(KeyCode::Left, KeyModifiers::ALT)),
            Some(PaneInput::Key("alt-left".into()))
        );
        assert_eq!(
            translate(&key(KeyCode::F(5), KeyModifiers::NONE)),
            Some(PaneInput::Key("f5".into()))
        );
        assert_eq!(
            translate(&key(KeyCode::Enter, KeyModifiers::SHIFT)),
            Some(PaneInput::Key("shift-enter".into()))
        );
        assert_eq!(
            translate(&key(KeyCode::Left, KeyModifiers::CONTROL)),
            Some(PaneInput::Key("ctrl-left".into()))
        );
    }

    #[test]
    fn every_translated_key_is_encodable() {
        let codes = [
            KeyCode::Enter,
            KeyCode::BackTab,
            KeyCode::Up,
            KeyCode::Insert,
            KeyCode::F(12),
            KeyCode::Char('q'),
        ];
        for code in codes {
            for modifiers in [
                KeyModifiers::NONE,
                KeyModifiers::ALT,
                KeyModifiers::CONTROL,
                KeyModifiers::SHIFT,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ] {
                if let Some(PaneInput::Key(name)) = translate(&key(code, modifiers)) {
                    assert!(
                        crate::keys::encode(&name, false).is_some(),
                        "{name} is not encodable"
                    );
                }
            }
        }
    }
}
