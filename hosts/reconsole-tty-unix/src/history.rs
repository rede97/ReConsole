//! Main-screen rows evicted by the live parser. No PTY transcript and no
//! second scrollback in vt100. All changes are published by the host loop.
use reconsole_tty::{Boundary, ExportWriter, HistoryLimits, HistoryLine, StyleRun};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use vt100::capture::{BasicFormattedCaptureState, RowContents};

const PAGE_PAYLOAD: usize = 128 << 10;
const SLOT: usize = size_of::<HistoryLine>();
const PLAIN: StyleRun = StyleRun {
    offset: 0,
    flags: 0,
    foreground: -1,
    background: -1,
    underline: -1,
};

// RowContents exposes only its basic formatter. It emits printable cells
// and canonical SGR differences, not the escape sequences sent by the PTY.
fn attributes(style: &mut StyleRun, sgr: &str) {
    let mut args = sgr.split(';').map(|n| n.parse::<i32>().unwrap_or(0));
    while let Some(n) = args.next() {
        match n {
            0 => *style = PLAIN,
            1 | 2 => style.flags = (style.flags & !3) | n as u32,
            22 => style.flags &= !3,
            3 => style.flags |= 4,
            23 => style.flags &= !4,
            4 => style.flags |= 1 << 8,
            24 => style.flags &= !(1 << 8),
            7 => style.flags |= 16,
            27 => style.flags &= !16,
            30..=37 => style.foreground = n - 30,
            40..=47 => style.background = n - 40,
            90..=97 => style.foreground = n - 82,
            100..=107 => style.background = n - 92,
            39 => style.foreground = -1,
            49 => style.background = -1,
            38 | 48 => {
                let color = match args.next() {
                    Some(5) => args.next().unwrap(),
                    Some(2) => {
                        let r = args.next().unwrap();
                        let g = args.next().unwrap();
                        let b = args.next().unwrap();
                        0x0100_0000 | r << 16 | g << 8 | b
                    }
                    _ => unreachable!(),
                };
                if n == 38 {
                    style.foreground = color;
                } else {
                    style.background = color;
                }
            }
            _ => unreachable!(),
        }
    }
}

// The formatter carries the soft-wrap flag as a deferred newline. Probe
// only its first write so the newest history row needs no lookahead row.
struct Wrap(bool);

impl fmt::Write for Wrap {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 = !s.starts_with('\n');
        Err(fmt::Error)
    }
}

fn capture(row: RowContents<'_>, scratch: &mut String, line: &mut HistoryLine) {
    let mut state = BasicFormattedCaptureState::new();
    line.text.clear();
    line.runs.clear();
    row.write_formatted_basic(&mut line.text, &mut state)
        .unwrap();
    let mut wrap = Wrap(true);
    let _ = row.write_formatted_basic(&mut wrap, &mut state);
    line.wrapped = wrap.0;
    // Plain rows are already complete. Only styled cells need decoding.
    if !line.text.contains('\x1b') {
        return;
    }
    std::mem::swap(&mut line.text, scratch);
    let mut parts = scratch.split('\x1b');
    line.text.push_str(parts.next().unwrap());
    let mut style = PLAIN;
    for part in parts {
        let (sgr, cells) = part[1..].split_once('m').unwrap();
        attributes(&mut style, sgr);
        style.offset = line.text.len() as u32;
        line.runs.push(style);
        line.text.push_str(cells);
    }
    scratch.clear();
}

fn allocation(line: &HistoryLine) -> usize {
    line.text.capacity() + line.runs.capacity() * size_of::<StyleRun>()
}

pub(super) struct History {
    limits: HistoryLimits,
    mark: Boundary,
    lines: VecDeque<HistoryLine>,
    payload: usize,
    scratch: String,
}

impl History {
    pub(super) fn new(limits: HistoryLimits) -> Self {
        Self {
            limits,
            mark: Boundary::default(),
            lines: VecDeque::new(),
            payload: 0,
            scratch: String::new(),
        }
    }

    pub(super) fn boundary(&self) -> Boundary {
        self.mark
    }

    pub(super) fn info(&self) -> Value {
        json!({
            "budget_rows": self.limits.rows, "budget_bytes": self.limits.bytes,
            "stored_rows": self.lines.len(), "stored_bytes": self.payload + self.lines.capacity() * SLOT,
            "gaps": self.mark.generation
        })
    }

    pub(super) fn clear(&mut self, discontinuity: bool) {
        if !self.limits.enabled() {
            return;
        }
        self.lines = VecDeque::new();
        self.scratch = String::new();
        self.payload = 0;
        self.mark.first = self.mark.next;
        self.mark.sequence += 1;
        self.mark.generation += u64::from(discontinuity);
    }

    fn pop(&mut self) -> HistoryLine {
        let old = self.lines.pop_front().unwrap();
        self.payload -= allocation(&old);
        self.mark.first += 1;
        old
    }

    fn push(&mut self, mut line: HistoryLine) {
        self.mark.next += 1;
        // Count owned allocation, including spare slots and style capacity.
        // A large prior row must not make a reused small row too expensive.
        if line.text.capacity() > 2 * line.text.len()
            || allocation(&line) + SLOT > self.limits.bytes
        {
            line.text.shrink_to_fit();
        }
        if line.runs.capacity() > 2 * line.runs.len()
            || allocation(&line) + SLOT > self.limits.bytes
        {
            line.runs.shrink_to_fit();
        }
        let cost = allocation(&line);
        if cost + SLOT > self.limits.bytes {
            // A row that cannot be retained breaks continuity. Never pretend
            // its two neighbours were adjacent or reuse its line ID.
            self.clear(true);
            return;
        }
        while self.payload + cost + (self.lines.len() + 1) * SLOT > self.limits.bytes {
            self.pop();
        }
        let slots =
            ((self.limits.bytes - self.payload - cost) / SLOT).min(self.limits.rows as usize);
        let len = self.lines.len();
        if self.lines.capacity() > slots {
            self.lines.shrink_to(slots);
        } else if self.lines.capacity() == len {
            self.lines.reserve_exact((slots - len).min(len.max(1)));
        }
        self.lines.push_back(line);
        self.payload += cost;
        self.mark.sequence += 1;
    }

    // Capture exactly one immutable, bounded wire page before handing the
    // socket to the writer. No reader holds up eviction or retains the ring.
    pub(super) fn page(
        &self,
        id: &str,
        generation: u64,
        before: u64,
        rows: usize,
    ) -> io::Result<Vec<u8>> {
        let b = self.mark;
        let end = if generation == b.generation && before > b.first && before <= b.next {
            (before - b.first) as usize
        } else {
            0
        };
        let mut start = end;
        let mut bytes = 0;
        for line in self.lines.range(end.saturating_sub(rows)..end).rev() {
            bytes += line.text.len() + size_of_val(line.runs.as_slice());
            if bytes > PAGE_PAYLOAD && start < end {
                break;
            }
            start -= 1;
        }
        let mut wire = Vec::new();
        let mut out = ExportWriter::page(&mut wire);
        write!(
            out,
            concat!(
                r#"{{"session_id":"{}","sequence":{},"generation":{},"#,
                r#""oldest_line_id":{},"next_line_id":{},"lines":["#
            ),
            id, b.sequence, b.generation, b.first, b.next
        )?;
        for (i, line) in self.lines.range(start..end).enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            serde_json::to_writer(&mut out, line)?;
        }
        out.write_all(b"]}")?;
        out.finish()?;
        Ok(wire)
    }
}

impl vt100::Callbacks for History {
    fn on_scroll(&mut self, row: RowContents<'_>, alternate: bool) {
        if alternate || !self.limits.enabled() {
            return;
        }
        let mut line = if self.lines.len() == self.limits.rows as usize {
            self.pop()
        } else {
            HistoryLine {
                line_id: 0,
                text: String::new(),
                wrapped: false,
                runs: Vec::new(),
            }
        };
        line.line_id = self.mark.next;
        capture(row, &mut self.scratch, &mut line);
        self.push(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::Tracker;
    use reconsole_tty::{HistoryPage, read_page};

    const ID: &str = "00112233445566778899aabbccddeeff";

    fn send(tracker: &mut Tracker, bytes: &[u8]) {
        tracker.forward(bytes, None::<&mut Vec<u8>>).unwrap();
    }

    fn page(tracker: &Tracker, generation: u64, before: u64) -> HistoryPage {
        let wire = tracker.history().page(ID, generation, before, 128).unwrap();
        read_page(&mut wire.as_slice(), ID, generation, before, 128).unwrap()
    }

    #[test]
    fn utf8_styles_and_pending_soft_wrap_survive_immediate_paging() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        tracker.resize(4, 2);
        send(
            &mut tracker,
            "\x1b[1;3;4;7;38;2;1;2;3;48;5;200m界a\x1b[mbc\r\n".as_bytes(),
        );
        let data = page(&tracker, 0, 1);
        assert_eq!(data.lines[0].text, "界ab");
        assert!(data.lines[0].wrapped);
        assert_eq!(
            data.lines[0].runs,
            [
                StyleRun {
                    foreground: 0x0101_0203,
                    background: 200,
                    flags: 1 | 4 | 16 | (1 << 8),
                    ..PLAIN
                },
                StyleRun { offset: 4, ..PLAIN }
            ]
        );
        send(&mut tracker, b"d\r\n");
        let data = page(&tracker, 0, 2);
        assert_eq!(data.lines[1].text, "c");
        assert!(!data.lines[1].wrapped);
        assert!(data.lines[1].runs.is_empty());
    }

    #[test]
    fn evicts_on_either_limit_and_counts_empty_rows() {
        for limits in [
            HistoryLimits {
                rows: 2,
                bytes: 4096,
            },
            HistoryLimits {
                rows: 100,
                bytes: 2 * SLOT + 16,
            },
        ] {
            let mut tracker = Tracker::new(limits);
            tracker.resize(12, 2);
            send(&mut tracker, b"one\r\ntwo\r\n\r\nfour\r\nfive\r\n");
            let data = page(&tracker, 0, 4);
            assert_eq!((data.boundary.first, data.boundary.next), (2, 4));
            assert_eq!(data.lines[0].text, "");
            assert_eq!(data.lines[1].text, "four");
            assert!(page(&tracker, 0, 2).lines.is_empty());
            assert!(page(&tracker, 0, u64::MAX).lines.is_empty());
            let info = tracker.history().info();
            assert_eq!(info["stored_rows"], 2);
            assert!(info["stored_bytes"].as_u64().unwrap() <= limits.bytes as u64);
        }
    }

    #[test]
    fn oversized_styled_line_breaks_continuity_without_reusing_ids() {
        let mut tracker = Tracker::new(HistoryLimits {
            rows: 10,
            bytes: SLOT + 8,
        });
        tracker.resize(8, 2);
        send(&mut tracker, b"a\r\n\x1b[31mb\x1b[m\r\nc\r\nd\r\n");
        let data = page(&tracker, 1, 3);
        assert_eq!(data.boundary.first, 2);
        assert_eq!(data.lines[0].text, "c");
        assert!(page(&tracker, 0, 3).lines.is_empty());
    }

    #[test]
    fn disabled_limits_never_retain_rows() {
        for limits in [
            HistoryLimits {
                rows: 0,
                bytes: 100,
            },
            HistoryLimits {
                rows: 100,
                bytes: 0,
            },
        ] {
            let mut tracker = Tracker::new(limits);
            tracker.resize(8, 2);
            send(&mut tracker, b"a\r\nb\r\nc\r\n\x1bc");
            assert_eq!(tracker.history().info()["stored_bytes"], 0);
            assert!(page(&tracker, 0, 1).lines.is_empty());
        }
    }

    #[test]
    fn resize_keeps_ids_and_does_not_reinsert_saved_rows_as_blanks() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        tracker.resize(8, 4);
        send(&mut tracker, b"one\r\ntwo\r\nthree\r\nfour");
        tracker.resize(8, 2);
        let initial = page(&tracker, 0, 2);
        assert_eq!(initial.lines[0].text, "one");
        assert_eq!(initial.lines[1].text, "two");
        tracker.resize(8, 2);
        tracker.resize(10, 4);
        assert_eq!(page(&tracker, 0, 2), initial);
        send(&mut tracker, b"\r\nfive\r\nsix\r\nseven");
        let data = page(&tracker, 0, 3);
        assert_eq!(data.lines[2].text, "three");
        assert_eq!(data.boundary.next, 3);
    }

    #[test]
    fn alternate_scrolling_and_erase_are_isolated_and_main_clears_are_ordered() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        tracker.resize(8, 2);
        send(&mut tracker, b"old\r\nfirst\r\n");
        for mode in [47, 1047, 1049] {
            let alt = format!("\x1b[?{mode}ha\r\nb\r\nc\r\n\x1b[3J\x1b[?{mode}l");
            for byte in alt.as_bytes().chunks(1) {
                send(&mut tracker, byte);
            }
        }
        assert_eq!(page(&tracker, 0, 1).lines[0].text, "old");
        send(&mut tracker, b"next\r\n\x1b[0");
        send(&mut tracker, b"3Jafter\r\n");
        let data = page(&tracker, 0, 3);
        assert_eq!(data.boundary.first, 2);
        assert_eq!(data.lines[0].text, "next");
        send(&mut tracker, b"more\r\n\x1bcnew\r\nbottom\r\n");
        let data = page(&tracker, 1, 5);
        assert_eq!(data.boundary.first, 4);
        assert_eq!(data.lines[0].text, "new");
        assert!(page(&tracker, 0, 5).lines.is_empty());
    }

    #[test]
    fn expanded_styles_limit_page_to_a_contiguous_suffix() {
        let mut tracker = Tracker::new(HistoryLimits::default());
        tracker.resize(500, 2);
        let mut line = b"\x1b[31mx\x1b[mx".repeat(250);
        line.extend_from_slice(b"\r\n");
        for _ in 0..21 {
            send(&mut tracker, &line);
        }
        let data = page(&tracker, 0, 20);
        let count = PAGE_PAYLOAD / (500 * (size_of::<StyleRun>() + 1));
        assert_eq!(data.lines.len(), count);
        assert_eq!(data.lines[0].line_id, 20 - count as u64);
        assert_eq!(data.lines.last().unwrap().line_id, 19);
        assert_eq!(page(&tracker, 0, data.lines[0].line_id).lines[0].line_id, 0);
    }
}
