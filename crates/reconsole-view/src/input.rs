use alacritty_terminal::term::TermMode;
use cpui::{Input, Key, KeyCode, Mods, Response, Shortcut, Ui};

// .ime() already claims the editing keys, including arrows, Enter and Space.
pub const KEYS: &[Key] = &[
    Key::Tab,
    Key::Escape,
    Key::Insert,
    Key::PageUp,
    Key::PageDown,
    Key::F1,
    Key::F2,
    Key::F3,
    Key::F4,
    Key::F5,
    Key::F6,
    Key::F7,
    Key::F8,
    Key::F9,
    Key::F10,
    Key::F11,
    Key::F12,
];

pub fn collect(ui: &mut Ui<'_>, response: &Response, mode: TermMode, out: &mut Vec<u8>) -> bool {
    let Some(ime) = ui.ime_on(response) else {
        return false;
    };
    let text = ime.text();
    if !text.is_empty() {
        // CPUI inserts Space and clipboard contents here too. A paste held until
        // after an editing key can arrive without the original paste shortcut.
        if ime.pasted() || text.contains(char::is_control) {
            paste(text, mode.contains(TermMode::BRACKETED_PASTE), out);
        } else {
            out.extend_from_slice(text.as_bytes());
        }
    }
    let detach = keys(ui.input(), mode, out);
    if ui.input().keys.contains(&Key::Tab) {
        ui.take_key(Key::Tab);
    }
    detach
}

fn paste(text: &str, bracketed: bool, out: &mut Vec<u8>) {
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
    }
    // Strip control codes (including ESC, ETX and C1 CSI) so clipboard data
    // cannot end the bracket early. Keep tabs and normalize CRLF as one line.
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c == '\t' || !c.is_control() {
            continue;
        }
        out.extend_from_slice(&text.as_bytes()[start..i]);
        if c == '\r' || (c == '\n' && !text[..i].ends_with('\r')) {
            out.push(if bracketed { b'\n' } else { b'\r' });
        }
        start = i + c.len_utf8();
    }
    out.extend_from_slice(&text.as_bytes()[start..]);
    if bracketed {
        out.extend_from_slice(b"\x1b[201~");
    }
}

fn keys(input: &Input, mode: TermMode, out: &mut Vec<u8>) -> bool {
    // Shortcuts retain modifiers even for keys claimed by .ime(). CPUI also
    // emits an editing key for each named key and Ctrl+A/C/X/Y/Z. Pair them
    // once: CPUI can defer a suffix of the editing keys to a later UI pass.
    let mut editing = input.keys.iter();
    for &Shortcut { key, mods } in &input.shortcuts {
        match key {
            KeyCode::Char(c) if mods.ctrl => {
                if matches!(c, 'a' | 'c' | 'x' | 'y' | 'z') && editing.next().is_none() {
                    continue;
                }
                if mods.alt || c == 'v' {
                    continue;
                }
                out.push(match c {
                    ']' if !mods.shift => return true,
                    'a'..='z' => c as u8 & 0x1f,
                    '@' | '2' => 0,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '-' | '7' => 0x1f,
                    '/' if mods.shift => 0x7f,
                    '/' => 0x1f,
                    '?' | '8' => 0x7f,
                    _ => continue,
                });
            }
            KeyCode::Named(Key::Space) if mods.ctrl => out.push(0),
            KeyCode::Named(Key::Insert) if mods.shift && !mods.ctrl => {} // Paste.
            KeyCode::Named(key) if editing.next().is_some() => named(key, mods, mode, out),
            _ => {}
        }
    }
    let held = Mods {
        ctrl: input.command,
        shift: input.shift,
        ..Mods::default()
    };
    for &key in editing {
        named(key, held, mode, out);
    }
    false
}

fn named(key: Key, mut mods: Mods, mode: TermMode, out: &mut Vec<u8>) {
    let cursor = if mode.contains(TermMode::APP_CURSOR) {
        b'O'
    } else {
        b'['
    };
    let (prefix, parameter, last) = match key {
        Key::Escape => return out.push(0x1b),
        Key::Enter => return out.push(b'\r'),
        Key::Tab if mods.shift => return out.extend_from_slice(b"\x1b[Z"),
        Key::Tab => return out.push(b'\t'),
        Key::Backspace => return out.push(if mods.ctrl { 0x08 } else { 0x7f }),
        Key::SelectAll => return out.push(0x01),
        Key::Copy => return out.push(0x03),
        Key::Cut => return out.push(0x18),
        Key::Redo => return out.push(if mods.shift { 0x1a } else { 0x19 }),
        Key::Undo => return out.push(0x1a),
        Key::WordLeft | Key::WordRight => {
            mods.ctrl = true;
            (cursor, "", if key == Key::WordLeft { b'D' } else { b'C' })
        }
        Key::Up => (cursor, "", b'A'),
        Key::Down => (cursor, "", b'B'),
        Key::Right => (cursor, "", b'C'),
        Key::Left => (cursor, "", b'D'),
        Key::Home => (cursor, "", b'H'),
        Key::End => (cursor, "", b'F'),
        Key::Insert => (b'[', "2", b'~'),
        Key::Delete => (b'[', "3", b'~'),
        Key::PageUp => (b'[', "5", b'~'),
        Key::PageDown => (b'[', "6", b'~'),
        Key::F1 => (b'O', "", b'P'),
        Key::F2 => (b'O', "", b'Q'),
        Key::F3 => (b'O', "", b'R'),
        Key::F4 => (b'O', "", b'S'),
        Key::F5 => (b'[', "15", b'~'),
        Key::F6 => (b'[', "17", b'~'),
        Key::F7 => (b'[', "18", b'~'),
        Key::F8 => (b'[', "19", b'~'),
        Key::F9 => (b'[', "20", b'~'),
        Key::F10 => (b'[', "21", b'~'),
        Key::F11 => (b'[', "23", b'~'),
        Key::F12 => (b'[', "24", b'~'),
        _ => return,
    };
    let modifier = b'1' + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    if modifier == b'1' {
        out.extend_from_slice(&[0x1b, prefix]);
        out.extend_from_slice(parameter.as_bytes());
    } else {
        out.extend_from_slice(b"\x1b[");
        out.extend_from_slice(if parameter.is_empty() {
            b"1"
        } else {
            parameter.as_bytes()
        });
        out.extend_from_slice(&[b';', modifier]);
    }
    out.push(last);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_cannot_end_a_bracket_or_inject_controls() {
        let mut out = Vec::new();
        paste("中\t\r\n\x1b[201~\x03\u{9b}201~", true, &mut out);
        paste("a\nb\r\nc\r", false, &mut out);
        assert_eq!(out, "\x1b[200~中\t\n[201~201~\x1b[201~a\rb\rc\r".as_bytes());
    }

    #[test]
    fn shortcuts_do_not_duplicate_editing_keys_or_pasted_text() {
        let mut input = Input::default();
        for c in ['c', 'd', 'v', 'z', ']'] {
            input.push_shortcut(Shortcut::new(c).ctrl());
        }
        let mut out = Vec::new();
        assert!(keys(&input, TermMode::NONE, &mut out));
        assert_eq!(out, b"\x03\x04\x1a");
    }

    #[test]
    fn modified_keys_use_csi_even_in_application_mode() {
        let mut input = Input::default();
        input.push_shortcut(Shortcut::new(Key::Left));
        input.push_shortcut(Shortcut::new(Key::Left).ctrl());
        input.push_shortcut(Shortcut::new(Key::F12).shift());
        let mut out = Vec::new();
        keys(&input, TermMode::APP_CURSOR, &mut out);
        assert_eq!(out, b"\x1bOD\x1b[1;5D\x1b[24;2~");
    }
}
