//! A new consumer gets a synthesized screen and allowlisted state, never
//! old input requests or arbitrary OSCs. Scrolled rows are paged separately.
use crate::history::History;
use anstyle_parse::state::{Action, State, state_change};
use reconsole_tty::HistoryLimits;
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
    (2031, false), // color preference notifications
];

#[derive(Clone, Copy, Default)]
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

    fn restore(&self, out: &mut impl Write, from: &Self, title: Option<&str>) -> io::Result<()> {
        // The title was validated as bounded UTF-8 without control characters.
        // Re-encode just OSC 2, never the bytes of the original OSC sequence.
        let mut prefix = io::Cursor::new([0u8; 192 + TITLE_LIMIT]);
        if let Some(title) = title {
            write!(prefix, "\x1b]2;{title}\x1b\\")?;
        }
        // Completing an interrupted sequence can also turn off a mode
        // we just restored. Never re-enter an unchanged alternate page.
        if self.alternate != from.alternate {
            if let Some(page) = from.alternate {
                write!(prefix, "\x1b[?{page}l")?;
            }
            if let Some(page) = self.alternate {
                write!(prefix, "\x1b[?{page}h")?;
            }
        }
        for (i, &(number, default)) in PRIVATE.iter().enumerate() {
            if self.changed[i] == from.changed[i] {
                continue;
            }
            let on = default != self.changed[i];
            if number == 66 {
                prefix.write_all(if on { b"\x1b=" } else { b"\x1b>" })?;
            } else {
                write!(prefix, "\x1b[?{number}{}", if on { 'h' } else { 'l' })?;
            }
        }
        if self.newline != from.newline {
            prefix.write_all(if self.newline {
                b"\x1b[20h"
            } else {
                b"\x1b[20l"
            })?;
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

enum PageEvent {
    EraseHistory,
    Reset,
    Alternate(bool),
}

pub(super) struct Tracker {
    pub(super) display: Display,
    modes: Modes,
    state: State,
    params: [u8; 128],
    len: usize,
    joining: bool,
    utf8_left: u8,
    page: vt100::Parser<History>,
    seen_output: bool,
}

impl Tracker {
    pub(super) fn new(limits: HistoryLimits) -> Self {
        Self {
            display: Display::default(),
            modes: Modes::default(),
            state: State::Ground,
            params: [0; 128],
            len: 0,
            joining: false,
            utf8_left: 0,
            page: vt100::Parser::new_with_callbacks(
                vt100::Parser::DEFAULT_ROWS,
                vt100::Parser::DEFAULT_COLS,
                0,
                History::new(limits),
            ),
            seen_output: false,
        }
    }

    pub(super) fn history(&self) -> &History {
        self.page.callbacks()
    }

    pub(super) fn resize(&mut self, cols: u16, rows: u16) {
        // With zero internal scrollback vt100 otherwise inserts blanks at
        // the top to stand in for rows already owned by History on a grow.
        self.page.screen_mut().clear_scrollback();
        // On a shrink, set_size reports any displaced main rows to History.
        self.page
            .set_size(rows.try_into().unwrap(), cols.try_into().unwrap());
    }

    fn advance(&mut self, byte: u8) -> Option<PageEvent> {
        // Only seven-bit ESC introduces VT controls in a UTF-8 stream. Don't
        // mistake continuation bytes for C1 controls.
        if self.state == State::Ground && byte != 0x1b {
            self.utf8_left = match byte {
                0xc2..=0xdf => 1,
                0xe0..=0xef => 2,
                0xf0..=0xf4 => 3,
                0x80..=0xbf => self.utf8_left.saturating_sub(1),
                _ => 0,
            };
            // A nested ESC can put the mode parser back in Ground before
            // the outer opaque control string ends.
            if self.display.capture != Capture::Idle {
                self.display.advance(byte, State::Ground);
            }
            return None;
        }
        self.utf8_left = 0;
        let (next, action) = state_change(self.state, byte);
        self.display.advance(byte, next);
        if next == State::CsiEntry {
            self.len = 0;
        }
        let mut event = None;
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
                let params = &self.params[..self.len];
                let was_alt = self.modes.alternate.is_some();
                self.modes.csi(params, byte);
                if was_alt != self.modes.alternate.is_some() {
                    event = Some(PageEvent::Alternate(!was_alt));
                } else if byte == b'J' {
                    let params = params.strip_prefix(b"?").unwrap_or(params);
                    let first = params.split(|&b| b == b';' || b == b':').next().unwrap();
                    if std::str::from_utf8(first).is_ok_and(|s| s.parse::<u16>() == Ok(3)) {
                        event = Some(PageEvent::EraseHistory);
                    }
                }
            }
            Action::EscDispatch if self.state == State::Escape => match byte {
                b'c' => {
                    self.modes = Modes::default();
                    event = Some(PageEvent::Reset);
                }
                b'=' | b'>' => self.modes.set(66, byte == b'='),
                _ => {}
            },
            _ => {}
        }
        if next != State::Anywhere {
            self.state = next;
        }
        event
    }

    // Process runs in bulk, but order history clears exactly between rows
    // even when one PTY read contains scrolls on both sides of a reset.
    fn track(&mut self, bytes: &[u8], joining: bool) -> usize {
        let mut start = 0;
        let mut end = 0;
        for &byte in bytes {
            if joining && (!self.partial() || byte == 0x1b && self.display.capture == Capture::Idle)
            {
                break;
            }
            end += 1;
            if let Some(event) = self.advance(byte) {
                if matches!(event, PageEvent::Alternate(true)) {
                    // The main grid cannot be addressed during a later grow
                    // on the alternate page. Drop its virtual scrollback now.
                    self.page.process(&bytes[start..end - 1]);
                    self.page.screen_mut().clear_scrollback();
                    start = end - 1;
                }
                self.page.process(&bytes[start..end]);
                start = end;
                match event {
                    PageEvent::Reset => self.page.callbacks_mut().clear(true),
                    PageEvent::EraseHistory => {
                        if !self.page.screen().alternate_screen() {
                            self.page.callbacks_mut().clear(false);
                        }
                    }
                    PageEvent::Alternate(on) => {
                        // vt100 understands 47 and 1049 but not the 1047 alias.
                        if self.page.screen().alternate_screen() != on {
                            self.page
                                .process(if on { b"\x1b[?47h" } else { b"\x1b[?47l" });
                        }
                    }
                }
            }
        }
        self.page.process(&bytes[start..end]);
        end
    }

    fn partial(&self) -> bool {
        self.state != State::Ground || self.display.capture != Capture::Idle || self.utf8_left != 0
    }

    fn restore(&self, out: &mut impl Write, from: &Modes, had_title: bool) -> io::Result<()> {
        let title = self.display.title.as_str();
        self.modes
            .restore(out, from, (had_title || !title.is_empty()).then_some(title))?;
        if self.seen_output {
            // Entering the alternate page clears it, so paint after restoring
            // modes. This encoder emits only cells, attributes and cursor state.
            out.write_all(self.page.screen().contents_formatted().as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn resume(&mut self, out: &mut impl Write) -> io::Result<bool> {
        // Even a writer paused mid-sequence has a last committed screen.
        self.joining = self.partial();
        self.restore(out, &Modes::default(), false)?;
        Ok(self.joining || self.modes.fullscreen())
    }

    pub(super) fn forward(
        &mut self,
        mut bytes: &[u8],
        mut out: Option<&mut impl Write>,
    ) -> io::Result<()> {
        self.seen_output |= !bytes.is_empty();
        let mut restored = Ok(());
        if self.joining {
            // Complete a split escape or UTF-8 character in the host. Never
            // expose its suffix as ordinary text to the newly attached client.
            let previous = self.modes;
            let had_title = !self.display.title.is_empty();
            let consumed = self.track(bytes, true);
            bytes = &bytes[consumed..];
            if bytes.is_empty() && self.partial() {
                return Ok(());
            }
            self.joining = false;
            if consumed != 0
                && let Some(stream) = &mut out
            {
                restored = self.restore(stream, &previous, had_title);
            }
        }
        // Inspect every PTY read even with no reader or a failing reader.
        self.track(bytes, false);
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
    fn title_handoff_uses_only_complete_sanitized_titles() {
        let mut tracker = Tracker::new(HistoryLimits::default());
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
        assert!(live.starts_with(b"\x1b]2;old\x1b\\"));
        assert!(String::from_utf8_lossy(&live).contains("\x1b]2;东;west\x1b\\"));
        assert!(live.ends_with(b"text"));

        for byte in b"\x1b]7;file://host/a%20b/%E4%B8%9C%2520\x1b\\\x1b]0;\x07".chunks(1) {
            tracker.forward(byte, None::<&mut Vec<u8>>).unwrap();
        }
        assert_eq!(tracker.display.cwd, "/a b/东%20");
        assert!(tracker.display.title.is_empty());
        live.clear();
        tracker.resume(&mut live).unwrap();
        assert!(!live.contains(&b']'));
    }

    #[test]
    fn invalid_or_nested_controls_cannot_replace_display_fields() {
        let mut tracker = Tracker::new(HistoryLimits::default());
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
        let mut restored = Vec::new();
        tracker.resume(&mut restored).unwrap();
        assert!(restored.starts_with(b"\x1b]2;keep\x1b\\"));
        assert_eq!(restored.windows(2).filter(|w| *w == b"\x1b]").count(), 1);
        tracker
            .forward(b"\x1b]2;\x1b\\", None::<&mut Vec<u8>>)
            .unwrap();
        assert!(tracker.display.title.is_empty());
    }

    #[test]
    fn modes_survive_split_writes_and_repeated_connections_but_not_a_reset() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        let mut live = Vec::new();
        let bytes = b"\x1b[?1049h\x1b[?25l\x1b[?1002;1015;1006h\x1b[?2026hframe\x1b[?2026l";
        for byte in bytes.chunks(1) {
            tracker.forward(byte, Some(&mut live)).unwrap();
        }
        assert_eq!(live, bytes);
        for _ in 0..2 {
            live.clear();
            assert!(tracker.resume(&mut live).unwrap());
            assert!(live.starts_with(b"\x1b[?1049h\x1b[?25l\x1b[?1002h\x1b[?1015h\x1b[?1006h"));
            assert!(live.windows(5).any(|w| w == b"frame"));
            assert!(!live.windows(4).any(|w| w == b"2026"));
        }
        tracker
            .forward(
                b"\x1b[?1049;1002;1015;1006l\x1b[?25;1;1004;2004h\x1b=",
                None::<&mut Vec<u8>>,
            )
            .unwrap();
        live.clear();
        assert!(!tracker.resume(&mut live).unwrap());
        assert!(live.starts_with(b"\x1b[?1h\x1b=\x1b[?1004h\x1b[?2004h"));
        assert!(!live.windows(5).any(|w| w == b"frame"));
        tracker.forward(b"\x1bc", None::<&mut Vec<u8>>).unwrap();
        live.clear();
        assert!(!tracker.resume(&mut live).unwrap());
        assert_eq!(
            live,
            vt100::Parser::default()
                .screen()
                .contents_formatted()
                .as_bytes()
        );
    }

    #[test]
    fn rejoining_inside_a_mode_or_string_never_replays_payload_or_queries() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        let mut out = Vec::new();
        tracker
            .forward(
                b"\x1b[6n\x1b]52;c;private\x07\x1b[?100",
                None::<&mut Vec<u8>>,
            )
            .unwrap();
        tracker.resume(&mut out).unwrap();
        assert_eq!(
            out,
            vt100::Parser::default()
                .screen()
                .contents_formatted()
                .as_bytes()
        );
        out.clear();
        tracker.forward(b"2;10", Some(&mut out)).unwrap();
        assert!(out.is_empty());
        tracker.forward(b"06hnext", Some(&mut out)).unwrap();
        assert!(out.starts_with(b"\x1b[?1002h\x1b[?1006h"));
        assert!(out.ends_with(b"next"));
        tracker
            .forward(b"\x1bc\x1b]0;old", None::<&mut Vec<u8>>)
            .unwrap();
        out.clear();
        tracker.resume(&mut out).unwrap();
        tracker
            .forward(b" title\x07visible", Some(&mut out))
            .unwrap();
        assert!(out.ends_with(b"visible"));
        assert!(String::from_utf8_lossy(&out).contains("\x1b]2;old title\x1b\\"));
        assert_eq!(out.windows(2).filter(|w| *w == b"\x1b]").count(), 1);
    }

    #[test]
    fn completing_a_split_reset_clears_the_restored_title_and_input_modes() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        let mut out = Vec::new();
        tracker
            .forward(b"\x1b]0;old\x07\x1b[?2004h\x1b]2;", None::<&mut Vec<u8>>)
            .unwrap();
        tracker.resume(&mut out).unwrap();
        tracker.forward(b"\x07", Some(&mut out)).unwrap();
        assert!(out.starts_with(b"\x1b]2;old\x1b\\"));
        assert!(out.windows(6).any(|w| w == b"\x1b]2;\x1b\\"));

        tracker.forward(b"\x1b[?200", None::<&mut Vec<u8>>).unwrap();
        out.clear();
        tracker.resume(&mut out).unwrap();
        tracker.forward(b"4ltext", Some(&mut out)).unwrap();
        let mut client = vt100::Parser::default();
        client.process(&out);
        assert!(!client.screen().bracketed_paste());
        assert_eq!(client.screen().contents(), "text");
    }

    #[test]
    fn a_quiet_normal_page_survives_reconnect_without_replaying_queries_or_cleared_text() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        tracker.resize(108, 32);
        let offline = b"\x1b[?2004h\x1b]0;omp - work\x07old secret\x1b[2J\x1b[H\x1b[32mready\x1b[m\x1b[7;17H\x1b[6n\x1b]52;c;private\x07";
        tracker.forward(offline, None::<&mut Vec<u8>>).unwrap();
        for _ in 0..2 {
            let mut out = Vec::new();
            assert!(!tracker.resume(&mut out).unwrap());
            let data = std::str::from_utf8(&out).unwrap();
            assert!(data.starts_with("\x1b]2;omp - work\x1b\\"));
            for forbidden in ["old secret", "\x1b[6n", "\x1b]52", "private", "\x07"] {
                assert!(!data.contains(forbidden));
            }
            let mut client = vt100::Parser::new(32.try_into().unwrap(), 108.try_into().unwrap(), 0);
            client.process(&out);
            assert_eq!(client.screen().contents(), "ready");
            assert_eq!(
                client.screen().cell(0, 0).unwrap().fgcolor(),
                vt100::Color::Idx(2)
            );
            assert_eq!(client.screen().cursor_position(), (6, 16));
            assert!(client.screen().bracketed_paste());
        }
    }

    #[test]
    fn attachment_in_the_middle_of_a_utf8_character_keeps_the_cell_and_live_suffix() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        tracker.forward(b"abc\xe4", None::<&mut Vec<u8>>).unwrap();
        let mut out = Vec::new();
        tracker.resume(&mut out).unwrap();
        tracker.forward(b"\xb8", Some(&mut out)).unwrap();
        tracker.forward(b"\x9c!", Some(&mut out)).unwrap();
        let mut client = vt100::Parser::default();
        client.process(&out);
        assert_eq!(client.screen().contents(), "abc东!");
    }
}
