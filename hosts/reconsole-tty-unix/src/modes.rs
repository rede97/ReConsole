//! A new VT consumer starts with default input modes, but the application
//! enabled its modes once, possibly on another connection. Track just those
//! switches in the PTY owner; never replay a log, terminal queries or OSCs.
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

pub(super) struct Tracker {
    modes: Modes,
    state: State,
    params: [u8; 128],
    len: usize,
    joining: bool,
}

impl Tracker {
    pub(super) fn new() -> Self {
        Self {
            modes: Modes::default(),
            state: State::Ground,
            params: [0; 128],
            len: 0,
            joining: false,
        }
    }

    fn advance(&mut self, byte: u8) {
        // Only seven-bit ESC introduces VT controls in a UTF-8 stream. Don't
        // mistake continuation bytes for C1 controls, or retain text payloads.
        if self.state == State::Ground && byte != 0x1b {
            return;
        }
        let (next, action) = state_change(self.state, byte);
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
