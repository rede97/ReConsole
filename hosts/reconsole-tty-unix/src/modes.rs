//! A new VT consumer starts with default input modes, but the application
//! enabled its modes once, possibly on another connection. Only switches
//! are restored; OSC metadata is for display, never for VT replay.
use anstyle_parse::state::{Action, State, state_change};
use std::io::{self, Write};

// DEC private modes, with the reset value. Enable SGR after the older mouse
// encodings: some programs request both for terminals of differing vintages.
const PRIVATE: &[(u16, bool)] = &[
    (1, false),  // application cursor keys
    (7, true),   // wrap
    (9, false),  // X10 mouse
    (25, true),  // cursor visibility
    (66, false), // application keypad
    (1000, false),
    (1002, false),
    (1003, false), // mouse tracking
    (1004, false), // focus reporting
    (1005, false),
    (1015, false),
    (1006, false),
    (1016, false), // mouse encodings
    (1007, true),  // alternate scroll
    (2004, false), // bracketed paste
];

#[derive(Default)]
struct Modes {
    alternate: Option<u16>,
    changed: [bool; PRIVATE.len()],
    newline: bool,
}

impl Modes {
    fn set(&mut self, number: u16, on: bool) {
        if matches!(number, 47 | 1047 | 1049) {
            self.alternate = on.then_some(number);
        } else if let Some(index) = PRIVATE.iter().position(|&(n, _)| n == number) {
            self.changed[index] = on != PRIVATE[index].1;
        }
    }

    fn csi(&mut self, params: &[u8], action: u8) {
        if params == b"!" && action == b'p' {
            // DECSTR resets cursor/keypad behavior but does not leave the alternate page.
            for (number, on) in [(1, false), (7, true), (25, true), (66, false)] {
                self.set(number, on);
            }
            return;
        }
        if !matches!(action, b'h' | b'l') {
            return;
        }
        let private = params.starts_with(b"?");
        let params = &params[usize::from(private)..];
        if !params.iter().all(|b| b.is_ascii_digit() || *b == b';') {
            return;
        }
        for param in params.split(|&b| b == b';') {
            let Ok(number) = std::str::from_utf8(param).unwrap().parse::<u16>() else {
                continue;
            };
            if private {
                self.set(number, action == b'h');
            } else if number == 20 {
                self.newline = action == b'h';
            }
        }
    }

    fn fullscreen(&self) -> bool {
        self.alternate.is_some()
            || PRIVATE
                .iter()
                .zip(self.changed)
                .any(|(&(n, _), changed)| changed && matches!(n, 9 | 1000 | 1002 | 1003))
    }

    fn restore(&self, out: &mut impl Write) -> io::Result<()> {
        // One small, nonblocking write before any live bytes. The allowlist
        // bounds this independently of the amount of detached output.
        let mut prefix = io::Cursor::new([0u8; 192]);
        if let Some(page) = self.alternate {
            write!(prefix, "\x1b[?{page}h")?;
        }
        for (&(number, default), changed) in PRIVATE.iter().zip(self.changed) {
            if changed {
                if number == 66 {
                    prefix.write_all(b"\x1b=")?;
                } else {
                    write!(prefix, "\x1b[?{number}{}", if default { 'l' } else { 'h' })?;
                }
            }
        }
        if self.newline {
            prefix.write_all(b"\x1b[20h")?;
        }
        out.write_all(&prefix.get_ref()[..prefix.position() as usize])
    }
}

// With controls excluded, JSON escaping at most doubles these byte counts.
// Reserve 1 KiB for the envelope, numeric ID, two 64-byte names and grid.
const OSC_LIMIT: usize = 2048;
const TITLE_LIMIT: usize = 512;
pub(super) const CWD_LIMIT: usize = 1024;
const _: () = assert!(1024 + 2 * (TITLE_LIMIT + CWD_LIMIT) <= reconsole_tty::CONTROL_LIMIT);

fn text(bytes: &[u8]) -> Option<&str> {
    let value = std::str::from_utf8(bytes).ok()?;
    let unsafe_char =
        |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    (!value.contains(unsafe_char)).then_some(value)
}

pub(super) fn directory(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > CWD_LIMIT || !bytes.starts_with(b"/") {
        return None;
    }
    text(bytes)
}

// Decode the path in place, once. Never resolve the authority or open the path.
fn file_uri(bytes: &mut [u8]) -> Option<&str> {
    let (scheme, uri) = bytes.split_at_mut_checked(b"file://".len())?;
    if scheme != b"file://" {
        return None;
    }
    let start = uri.iter().position(|&b| b == b'/')?;
    if !uri[..start]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    let path = &mut uri[start..];
    let (mut read, mut written) = (0, 0);
    while read < path.len() {
        let byte = match path[read] {
            b'?' | b'#' => return None,
            b'%' => {
                let hi = char::from(*path.get(read + 1)?).to_digit(16)?;
                let lo = char::from(*path.get(read + 2)?).to_digit(16)?;
                read += 2;
                (hi * 16 + lo) as u8
            }
            byte => byte,
        };
        path[written] = byte;
        read += 1;
        written += 1;
    }
    directory(&path[..written])
}

#[derive(Default, PartialEq)]
enum Capture {
    #[default]
    Idle,
    Osc,
    IgnoreOsc,
    Other,
}

#[derive(Default)]
pub(super) struct Display {
    pub(super) title: String,
    pub(super) cwd: String,
    capture: Capture,
    escape: bool,
    buf: Vec<u8>,
}

impl Display {
    fn finish(&mut self) {
        match self.buf.as_mut_slice() {
            [b'0' | b'2', b';', bytes @ ..] if bytes.len() <= TITLE_LIMIT => {
                if let Some(title) = text(bytes) {
                    title.clone_into(&mut self.title);
                }
            }
            [b'7', b';', bytes @ ..] => {
                if let Some(path) = file_uri(bytes) {
                    path.clone_into(&mut self.cwd);
                }
            }
            _ => {}
        }
    }

    fn advance(&mut self, byte: u8, next: State) {
        use Capture::*;
        let escaped = std::mem::replace(&mut self.escape, byte == 0x1b);
        if self.capture == Idle {
            self.capture = match next {
                State::OscString if escaped => {
                    self.buf.clear();
                    Osc
                }
                State::OscString => IgnoreOsc,
                State::DcsEntry | State::SosPmApcString => Other,
                _ => Idle,
            };
        } else if matches!(byte, 0x18 | 0x1a) {
            self.capture = Idle;
        } else if (escaped && byte == b'\\') || (byte == 7 && self.capture != Other) {
            if self.capture == Osc && !(escaped && byte == 7) {
                self.finish();
            }
            self.capture = Idle;
        } else if self.capture == Osc {
            // Do not reinterpret nested controls as independent metadata.
            // Discard unsupported OSCs (including clipboard data) at the tag.
            if escaped
                || (byte != 0x1b && self.buf.len() == OSC_LIMIT)
                || (self.buf.is_empty() && !matches!(byte, b'0' | b'2' | b'7'))
                || (self.buf.len() == 1 && byte != b';')
            {
                self.capture = IgnoreOsc;
            } else if byte != 0x1b {
                self.buf.push(byte);
            }
        }
    }
}

pub(super) struct Tracker {
    pub(super) display: Display,
    modes: Modes,
    state: State,
    params: [u8; 128],
    len: usize,
    joining: bool,
}

impl Tracker {
    pub(super) fn new() -> Self {
        Self {
            display: Display::default(),
            modes: Modes::default(),
            state: State::Ground,
            params: [0; 128],
            len: 0,
            joining: false,
        }
    }

    fn advance(&mut self, byte: u8) {
        // Only seven-bit ESC introduces VT controls in a UTF-8 stream. Don't
        // mistake continuation bytes for C1 controls.
        if self.state == State::Ground && byte != 0x1b {
            // A nested ESC can put the mode parser back in Ground before
            // the outer opaque control string ends.
            if self.display.capture != Capture::Idle {
                self.display.advance(byte, State::Ground);
            }
            return;
        }
        let (next, action) = state_change(self.state, byte);
        self.display.advance(byte, next);
        if next == State::CsiEntry {
            self.len = 0;
        }
        match action {
            Action::Param | Action::Collect
                if matches!(
                    self.state,
                    State::CsiEntry | State::CsiParam | State::CsiIntermediate
                ) =>
            {
                // An overlong CSI is ignored as a whole, never as a valid prefix.
                if let Some(slot) = self.params.get_mut(self.len) {
                    *slot = byte;
                    self.len += 1;
                } else {
                    self.len = self.params.len() + 1;
                }
            }
            Action::CsiDispatch if self.len <= self.params.len() => {
                self.modes.csi(&self.params[..self.len], byte)
            }
            Action::EscDispatch if self.state == State::Escape => match byte {
                b'c' => self.modes = Modes::default(),
                b'=' | b'>' => self.modes.set(66, byte == b'='),
                _ => {}
            },
            _ => {}
        }
        if next != State::Anywhere {
            self.state = next;
        }
    }

    /// Return whether the current foreground job needs to repaint. If the cut
    /// split a control, finish parsing it before emitting the mode snapshot.
    pub(super) fn resume(&mut self, out: &mut impl Write) -> io::Result<bool> {
        self.joining = self.state != State::Ground;
        if !self.joining {
            self.modes.restore(out)?;
        }
        Ok(self.joining || self.modes.fullscreen())
    }

    pub(super) fn forward(
        &mut self,
        mut bytes: &[u8],
        mut out: Option<&mut impl Write>,
    ) -> io::Result<()> {
        let mut restored = Ok(());
        if self.joining {
            while self.state != State::Ground {
                let Some((&byte, rest)) = bytes.split_first() else {
                    return Ok(());
                };
                // A new escape cancels the incomplete one and belongs to the live stream.
                if byte == 0x1b {
                    break;
                }
                self.advance(byte);
                bytes = rest;
            }
            self.joining = false;
            if let Some(stream) = &mut out {
                restored = self.modes.restore(stream);
            }
        }
        // Inspect every PTY read even with no reader or a failing reader.
        for &byte in bytes {
            self.advance(byte);
        }
        restored?;
        if let Some(stream) = out {
            stream.write_all(bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_waits_for_the_terminator_and_never_replays_osc() {
        let mut tracker = Tracker::new();
        let mut live = Vec::new();
        // 东 contains 0x9c, which is not an ST in a UTF-8 stream.
        let bytes = "\x1b]0;old\x07\x1b]2;东;west\x1b".as_bytes();
        for byte in bytes.chunks(1) {
            tracker.forward(byte, Some(&mut live)).unwrap();
        }
        assert_eq!(live, bytes);
        assert_eq!(tracker.display.title, "old");
        live.clear();
        tracker.resume(&mut live).unwrap();
        tracker.forward(b"\\text", Some(&mut live)).unwrap();
        assert_eq!(tracker.display.title, "东;west");
        assert_eq!(live, b"text");

        for byte in b"\x1b]7;file://host/a%20b/%E4%B8%9C%2520\x1b\\\x1b]0;\x07".chunks(1) {
            tracker.forward(byte, None::<&mut Vec<u8>>).unwrap();
        }
        assert_eq!(tracker.display.cwd, "/a b/东%20");
        assert!(tracker.display.title.is_empty());
        live.clear();
        tracker.resume(&mut live).unwrap();
        assert!(live.is_empty());
    }

    #[test]
    fn invalid_or_nested_controls_cannot_replace_display_fields() {
        let mut tracker = Tracker::new();
        let mut send = |bytes: &[u8]| tracker.forward(bytes, None::<&mut Vec<u8>>).unwrap();
        send(b"\x1b]2;keep\x07\x1b]7;file:///ok\x07");
        send(b"\x1b]2;cancel\x18\x1b]0;cancel\x1a\x1b]2;bad\x1b[0m\x07");
        send(b"\x1b]2;\xff\x07\x1b]0;line\nbreak\x07\x1b]2;\xc2\x9c\x07");
        send(b"\x1b]52;c;\x1b]2;hidden\x07\x1bPq\x1b]0;hidden\x07\x1b\\");
        send(b"\x1b_\x1b]2;hidden\x1b\\\x1b]7;https://example/path\x07");
        send(b"\x1b]7;file://bad@host/a\x07\x1b]7;file:///bad%1B\x07");
        send(b"\x1b]7;file:///bad%f\x07\x1b]7;file:///bad%FF\x07");
        send(b"\x1b]2;");
        send(&[b'x'; TITLE_LIMIT + 1]);
        send(b"\x07\x1b]7;file:///");
        send(&[b'y'; CWD_LIMIT]);
        send(b"\x07\x1b]0;");
        send(&[b'z'; OSC_LIMIT * 2]);
        send(b"\x1b]2;hidden\x07");
        assert_eq!(tracker.display.title, "keep");
        assert_eq!(tracker.display.cwd, "/ok");
        tracker
            .forward(b"\x1b]2;\x1b\\", None::<&mut Vec<u8>>)
            .unwrap();
        assert!(tracker.display.title.is_empty());
    }

    #[test]
    fn modes_survive_split_writes_and_repeated_connections_but_not_a_reset() {
        let mut tracker = Tracker::new();
        let mut live = Vec::new();
        let bytes = b"\x1b[?1049h\x1b[?25l\x1b[?1002;1015;1006h\x1b[?2026hframe\x1b[?2026l";
        for byte in bytes.chunks(1) {
            tracker.forward(byte, Some(&mut live)).unwrap();
        }
        assert_eq!(live, bytes);
        for _ in 0..2 {
            live.clear();
            assert!(tracker.resume(&mut live).unwrap());
            assert_eq!(
                live,
                b"\x1b[?1049h\x1b[?25l\x1b[?1002h\x1b[?1015h\x1b[?1006h"
            );
        }
        tracker
            .forward(
                b"\x1b[?1049;1002;1015;1006l\x1b[?25;1;1004;2004h\x1b=",
                None::<&mut Vec<u8>>,
            )
            .unwrap();
        live.clear();
        assert!(!tracker.resume(&mut live).unwrap());
        assert_eq!(live, b"\x1b[?1h\x1b=\x1b[?1004h\x1b[?2004h");
        tracker.forward(b"\x1bc", None::<&mut Vec<u8>>).unwrap();
        live.clear();
        assert!(!tracker.resume(&mut live).unwrap());
        assert!(live.is_empty());
    }

    #[test]
    fn rejoining_inside_a_mode_or_string_never_replays_payload_or_queries() {
        let mut tracker = Tracker::new();
        let mut out = Vec::new();
        tracker
            .forward(
                b"\x1b[6n\x1b]52;c;private\x07\x1b[?100",
                None::<&mut Vec<u8>>,
            )
            .unwrap();
        tracker.resume(&mut out).unwrap();
        tracker.forward(b"2;10", Some(&mut out)).unwrap();
        assert!(out.is_empty());
        tracker.forward(b"06hnext", Some(&mut out)).unwrap();
        assert_eq!(out, b"\x1b[?1002h\x1b[?1006hnext");
        tracker
            .forward(b"\x1bc\x1b]0;old", None::<&mut Vec<u8>>)
            .unwrap();
        out.clear();
        tracker.resume(&mut out).unwrap();
        tracker
            .forward(b" title\x07visible", Some(&mut out))
            .unwrap();
        assert_eq!(out, b"visible");
    }
}
