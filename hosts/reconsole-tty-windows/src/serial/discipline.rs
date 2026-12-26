use reconsole_tty::serial::{Enter, Input as InputMode, Mode, Newline};
use std::collections::VecDeque;
use std::io::{self, Write};

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Prefix,
    Parameters,
}

#[derive(Default)]
struct Input {
    line: String,
    escape: Escape,
    cr: bool,
    overflow: bool,
}

impl Input {
    fn key(
        &mut self,
        mode: Mode,
        key: char,
        queue: &mut VecDeque<u8>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        // VT already chose the key encoding. A literal LF (Ctrl+J), CRLF or
        // escape sequence is not an Enter press to be remapped or echoed.
        if mode.vt {
            queue.extend(key.encode_utf8(&mut [0; 4]).bytes());
            return Ok(());
        }
        // Echo what was typed, not the mapped bytes sent to the device.
        if mode.input == InputMode::Echo && printable(key) {
            out.write_all(key.encode_utf8(&mut [0; 4]).as_bytes())?;
        }
        if std::mem::replace(&mut self.cr, key == '\r') && key == '\n' {
            return Ok(());
        }
        let enter: &[u8] = match mode.enter {
            Enter::Cr => b"\r",
            Enter::Lf => b"\n",
            Enter::CrLf => b"\r\n",
        };
        if mode.input != InputMode::Line {
            if matches!(key, '\r' | '\n') {
                queue.extend(enter);
            } else {
                // No local prefix: Ctrl+A, Ctrl+C and VT keys are data.
                queue.extend(key.encode_utf8(&mut [0; 4]).bytes());
            }
            return Ok(());
        }
        // Consume cursor/function keys even when split between keyboard reads.
        match std::mem::take(&mut self.escape) {
            Escape::Prefix if matches!(key, '[' | 'O') => {
                self.escape = Escape::Parameters;
                return Ok(());
            }
            Escape::Parameters if key.is_ascii() && !key.is_control() => {
                if key < '@' {
                    self.escape = Escape::Parameters;
                }
                return Ok(());
            }
            _ => {}
        }
        match key {
            '\x1b' => self.escape = Escape::Prefix,
            '\r' | '\n' => {
                if !self.overflow {
                    queue.extend(self.line.bytes());
                    queue.extend(enter);
                }
                self.line.clear();
                self.overflow = false;
                out.write_all(b"\r\n")?;
            }
            '\x03' | '\x04' | '\x1a' => {
                self.line.clear();
                self.overflow = false;
                queue.push_back(key as u8);
                out.write_all(b"\r\n")?;
            }
            '\x15' | '\x08' | '\x7f' => {
                if key == '\x15' {
                    self.line.clear();
                    self.overflow = false;
                } else if self.line.pop().is_none() {
                    return Ok(());
                }
                // Redraw in columns rather than erasing one cell of a wide glyph.
                out.write_all(b"\r\x1b[K")?;
                out.write_all(self.line.as_bytes())?;
            }
            _ if !self.overflow && (key == '\t' || !key.is_control()) => {
                if self.line.len() + key.len_utf8() > 65536 {
                    self.line.clear();
                    self.overflow = true;
                    out.write_all(b"\r\n[Serial line too long; discarded]")?;
                } else {
                    self.line.push(key);
                    out.write_all(key.encode_utf8(&mut [0; 4]).as_bytes())?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

// Console writes must end on a UTF-8 boundary. Keep an incomplete code point
// in the receive buffer until the next driver read; replace malformed bytes.
pub(super) struct Discipline {
    mode: Mode,
    input: Input,
    bytes: [u8; 8192],
    tail: usize,
    cr: bool,
}

impl Discipline {
    pub(super) fn new(mode: Mode) -> Self {
        Self {
            mode,
            input: Input::default(),
            bytes: [0; 8192],
            tail: 0,
            cr: false,
        }
    }

    pub(super) fn select(&mut self, mode: Mode, out: &mut impl Write) -> io::Result<()> {
        if self.mode != mode {
            if self.mode.vt && !mode.vt {
                // CAN prevents a preceding partial CSI/OSC consuming text from
                // the new profile. ConDrv remains the only VT state machine.
                out.write_all(b"\x18")?;
            }
            self.input = Input::default();
            self.cr = false;
            self.mode = mode;
        }
        Ok(())
    }

    pub(super) fn key(
        &mut self,
        key: char,
        queue: &mut VecDeque<u8>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        self.input.key(self.mode, key, queue, out)
    }

    pub(super) fn buffer(&mut self) -> &mut [u8] {
        &mut self.bytes[self.tail..]
    }

    pub(super) fn render(&mut self, n: usize, out: &mut impl Write) -> io::Result<()> {
        let end = self.tail + n;
        let mut data = &self.bytes[..end];
        while !data.is_empty() {
            let (valid, bad) = match str::from_utf8(data) {
                Ok(text) => (text, None),
                Err(err) => (
                    str::from_utf8(&data[..err.valid_up_to()]).unwrap(),
                    Some(err),
                ),
            };
            write_output(valid, self.mode, &mut self.cr, out)?;
            data = &data[valid.len()..];
            if let Some(error) = bad {
                let Some(skip) = error.error_len() else { break };
                out.write_all("�".as_bytes())?;
                self.cr = false;
                data = &data[skip..];
            }
        }
        self.tail = data.len();
        if self.tail != 0 {
            self.bytes.copy_within(end - self.tail..end, 0);
        }
        Ok(())
    }
}

fn printable(ch: char) -> bool {
    !ch.is_control() || matches!(ch, '\r' | '\n' | '\t')
}

// Emit CR immediately, then apply the pair-specific rule if the next input
// is LF. A silent device can end a read with CR without losing its output.
fn write_output(text: &str, mode: Mode, cr: &mut bool, out: &mut impl Write) -> io::Result<()> {
    if mode.vt {
        return out.write_all(text.as_bytes());
    }
    let mut start = 0;
    for (offset, ch) in text.char_indices() {
        let after_cr = std::mem::replace(cr, ch == '\r');
        let replacement: &[u8] = match ch {
            '\r' => match mode.newline {
                Newline::Keep | Newline::CrInLf | Newline::Cr => continue,
                Newline::LfInCr | Newline::CrLf => b"\r\n",
                Newline::Lf => b"\n",
                Newline::Strip => b"",
            },
            '\n' => match mode.newline {
                Newline::Keep | Newline::LfInCr => continue,
                Newline::CrInLf if after_cr => continue,
                _ if after_cr => b"",
                Newline::CrInLf | Newline::CrLf => b"\r\n",
                Newline::Lf => continue,
                Newline::Cr => b"\r",
                Newline::Strip => b"",
            },
            _ if !printable(ch) => b"",
            _ => continue,
        };
        out.write_all(&text.as_bytes()[start..offset])?;
        out.write_all(replacement)?;
        start = offset + ch.len_utf8();
    }
    out.write_all(&text.as_bytes()[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_is_direct_and_at_echo_is_locally_edited() {
        let mut input = Input::default();
        let mut wire = VecDeque::new();
        let mut screen = Vec::new();
        for ch in "\x01q\x03ls\r".chars() {
            input.key(Mode::TERM, ch, &mut wire, &mut screen).unwrap();
        }
        assert_eq!(wire.make_contiguous(), b"\x01q\x03ls\r");
        assert!(screen.is_empty());
        wire.clear();
        for ch in "AT牛\x7f\x1b[1;5D+测".chars() {
            input.key(Mode::AT, ch, &mut wire, &mut screen).unwrap();
        }
        assert!(wire.is_empty());
        assert!(screen.ends_with("AT+测".as_bytes()));
        for ch in "\r\nATZ\n".chars() {
            input.key(Mode::AT, ch, &mut wire, &mut screen).unwrap();
        }
        assert_eq!(wire.make_contiguous(), "AT+测\r\nATZ\r\n".as_bytes());
    }

    #[test]
    fn split_utf8_and_crlf_survive_all_chunk_boundaries() {
        let source = "one\r\n二\n\x1b[H\u{9b}end\r";
        for mode in [Mode::TERM, Mode::LOG, Mode::AT] {
            let mut display = Discipline::new(mode);
            let mut result = Vec::new();
            for byte in source.bytes() {
                display.buffer()[0] = byte;
                display.render(1, &mut result).unwrap();
            }
            let expected = if mode == Mode::TERM {
                source
            } else {
                "one\r\n二\r\n[Hend\r"
            };
            assert_eq!(result, expected.as_bytes());
        }
    }

    #[test]
    fn newline_rules_handle_every_split_and_trailing_cr_without_a_timer() {
        let data = b"A\rB\nC\r\nD\r";
        for (newline, expected) in [
            (Newline::Keep, "A\rB\nC\r\nD\r"),
            (Newline::CrInLf, "A\rB\r\nC\r\nD\r"),
            (Newline::LfInCr, "A\r\nB\nC\r\n\nD\r\n"),
            (Newline::CrLf, "A\r\nB\r\nC\r\nD\r\n"),
            (Newline::Lf, "A\nB\nC\nD\n"),
            (Newline::Cr, "A\rB\rC\rD\r"),
            (Newline::Strip, "ABCD"),
        ] {
            for vt in [false, true] {
                for split in 0..=data.len() {
                    let mut discipline = Discipline::new(Mode {
                        newline,
                        vt,
                        ..Mode::TERM
                    });
                    let mut out = Vec::new();
                    for chunk in [&data[..split], &data[split..]] {
                        discipline.buffer()[..chunk.len()].copy_from_slice(chunk);
                        discipline.render(chunk.len(), &mut out).unwrap();
                    }
                    assert_eq!(
                        out,
                        if vt {
                            data.as_slice()
                        } else {
                            expected.as_bytes()
                        },
                        "{newline:?}, vt={vt}, split={split}"
                    );
                }
            }
        }
    }

    #[test]
    fn vt_preserves_controls_and_newlines_instead_of_applying_text_rules() {
        let source = "\x1b[32m绿\x1b[0m\n\x1b]0;title\x07\u{9b}2J\x08";
        for vt in [false, true] {
            let mut discipline = Discipline::new(Mode { vt, ..Mode::LOG });
            let mut out = Vec::new();
            for byte in source.bytes() {
                discipline.buffer()[0] = byte;
                discipline.render(1, &mut out).unwrap();
            }
            let expected = if vt {
                source
            } else {
                "[32m绿[0m\r\n]0;title2J"
            };
            assert_eq!(out, expected.as_bytes());
        }
    }

    #[test]
    fn vt_never_edits_echoes_or_normalizes_input_even_for_legacy_combinations() {
        let source = "\x01\x03\x08\x7f\r\n\n\r\x1b[A\x1b[200~牛\n\x1b[201~";
        for input in [InputMode::Direct, InputMode::Echo, InputMode::Line] {
            let mut discipline = Discipline::new(Mode {
                vt: true,
                input,
                ..Mode::AT
            });
            let mut wire = VecDeque::new();
            let mut screen = Vec::new();
            for key in source.chars() {
                discipline.key(key, &mut wire, &mut screen).unwrap();
            }
            assert_eq!(wire.make_contiguous(), source.as_bytes());
            assert!(screen.is_empty());
        }
    }

    #[test]
    fn input_maps_mixed_paste_endings_once_and_echoes_original_keys() {
        for input in [InputMode::Direct, InputMode::Echo, InputMode::Line] {
            for (enter, ending) in [(Enter::Cr, "\r"), (Enter::Lf, "\n"), (Enter::CrLf, "\r\n")] {
                let mode = Mode {
                    input,
                    enter,
                    ..Mode::LOG
                };
                let mut discipline = Discipline::new(mode);
                let mut wire = VecDeque::new();
                let mut screen = Vec::new();
                let pasted = "a\r\nb\nc\r";
                for key in pasted.chars() {
                    discipline.key(key, &mut wire, &mut screen).unwrap();
                }
                assert_eq!(
                    wire.make_contiguous(),
                    format!("a{ending}b{ending}c{ending}").as_bytes()
                );
                let echo = match input {
                    InputMode::Direct => "",
                    InputMode::Echo => pasted,
                    InputMode::Line => "a\r\nb\r\nc\r\n",
                };
                assert_eq!(screen, echo.as_bytes());
            }
        }
    }

    #[test]
    fn mode_switch_clears_partial_lines_and_both_cr_states() {
        let mut discipline = Discipline::new(Mode::AT);
        let mut wire = VecDeque::new();
        let mut out = Vec::new();
        for ch in "stale".chars() {
            discipline.key(ch, &mut wire, &mut out).unwrap();
        }
        discipline.select(Mode::LOG, &mut out).unwrap();
        discipline.key('\r', &mut wire, &mut out).unwrap();
        discipline.buffer()[0] = b'\r';
        discipline.render(1, &mut out).unwrap();
        discipline.select(Mode::AT, &mut out).unwrap();
        discipline.key('\n', &mut wire, &mut out).unwrap();
        assert_eq!(wire.make_contiguous(), b"\r\r\n");
        out.clear();
        discipline.buffer()[0] = b'\n';
        discipline.render(1, &mut out).unwrap();
        assert_eq!(out, b"\r\n");
    }
}
