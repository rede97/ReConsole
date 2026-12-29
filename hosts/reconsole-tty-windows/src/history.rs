use openconsole_rs_core::{Style, StyleRun};
use reconsole_tty::{Boundary, HistoryLimits};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const MAX_PAGE_ROWS: usize = 128;
const MAX_PAGE_TEXT: usize = 128 << 10;

// A line is the unit of eviction and of pinning by an in-flight export. Charge
// its reference and both Arc counters as well as its data, even for blank rows.
const LINE_COST: usize = size_of::<Line>() + size_of::<Arc<Line>>() + 2 * size_of::<usize>();
const LITERAL: u8 = 255;

struct Line {
    text: Box<str>,
    wrapped: bool,
    run_count: u32,
    words: Box<[u32]>,
    palette: Box<[Style]>,
}

// Dense rows often alternate just two colors. Keep each palette local to its
// row so expired entries can never keep unrelated lines or frames alive.
#[derive(Default)]
struct StyleEncoder {
    entries: Vec<Style>,
    ids: HashMap<Style, u8>,
    words: Vec<u32>,
}

impl StyleEncoder {
    fn intern(&mut self, style: Style) -> u8 {
        const LINEAR: usize = 16;
        if self.entries.len() < LINEAR {
            if let Some(i) = self.entries.iter().position(|s| *s == style) {
                return i as u8;
            }
            let id = self.entries.len() as u8;
            self.entries.push(style);
            if self.entries.len() == LINEAR {
                self.ids
                    .extend(self.entries.iter().enumerate().map(|(i, &s)| (s, i as u8)));
            }
            return id;
        }
        if self.entries.len() == LITERAL as usize {
            return self.ids.get(&style).copied().unwrap_or(LITERAL);
        }
        *self.ids.entry(style).or_insert_with(|| {
            let id = self.entries.len() as u8;
            self.entries.push(style);
            id
        })
    }

    fn encode(
        &mut self,
        text: &str,
        wrapped: bool,
        runs: &[StyleRun],
        budget: usize,
    ) -> Option<Arc<Line>> {
        let mut cost = LINE_COST + text.len() + runs.len() * size_of::<u32>();
        if cost > budget {
            return None;
        }
        self.entries.clear();
        self.ids.clear();
        self.words.clear();
        for &StyleRun { offset, style } in runs {
            // The high 24 bits hold a UTF-8 byte offset. The low byte indexes
            // this row's palette, or introduces four literal words when full.
            if offset >= 1 << 24 {
                return None;
            }
            let before = self.entries.len();
            let id = self.intern(style);
            if id == LITERAL || self.entries.len() != before {
                cost += size_of::<Style>();
                if cost > budget {
                    return None;
                }
            }
            self.words.push((offset << 8) | u32::from(id));
            if id == LITERAL {
                self.words.extend([
                    style.flags,
                    style.fg as u32,
                    style.bg as u32,
                    style.underline as u32,
                ]);
            }
        }
        Some(Arc::new(Line {
            text: text.into(),
            wrapped,
            run_count: runs.len() as u32,
            words: self.words.as_slice().into(),
            palette: self.entries.as_slice().into(),
        }))
    }
}

impl Line {
    fn cost(&self) -> usize {
        LINE_COST + self.text.len() + size_of_val(&*self.words) + size_of_val(&*self.palette)
    }

    // Page limits apply to expanded runs, not their compressed representation.
    fn payload_size(&self) -> usize {
        self.text.len() + self.run_count as usize * size_of::<StyleRun>()
    }

    fn write_runs(&self, out: &mut impl Write) -> io::Result<()> {
        if self.words.is_empty() {
            return Ok(());
        }
        out.write_all(br#","runs":["#)?;
        let mut words = self.words.iter().copied();
        for i in 0..self.run_count {
            if i != 0 {
                out.write_all(b",")?;
            }
            let word = words.next().unwrap();
            let id = word as u8;
            let style = if id == LITERAL {
                Style {
                    flags: words.next().unwrap(),
                    fg: words.next().unwrap() as i32,
                    bg: words.next().unwrap() as i32,
                    underline: words.next().unwrap() as i32,
                }
            } else {
                self.palette[id as usize]
            };
            write!(
                out,
                "[{},{},{},{},{}]",
                word >> 8,
                style.flags,
                style.fg,
                style.bg,
                style.underline
            )?;
        }
        out.write_all(b"]")
    }
}

#[derive(Default)]
struct Rows {
    lines: VecDeque<Arc<Line>>,
    bytes: usize,
}

impl Rows {
    fn make_room(&mut self, count: usize, bytes: usize, limits: HistoryLimits) {
        while self.lines.len() + count > limits.rows as usize || self.bytes + bytes > limits.bytes {
            self.bytes -= self.lines.pop_front().unwrap().cost();
        }
    }
}

struct Store {
    limits: HistoryLimits,
    mark: Boundary,
    rows: Rows,
    // A single console write can scroll much more than the entire history.
    // Bound that batch separately; readers keep seeing the preceding commit.
    pending: Rows,
    pending_count: u64,
    clear: bool,
    gaps: u64,
    styles: StyleEncoder,
}

impl Store {
    fn new(limits: HistoryLimits) -> Self {
        Self {
            limits,
            mark: Boundary::default(),
            rows: Rows::default(),
            pending: Rows::default(),
            pending_count: 0,
            clear: false,
            gaps: 0,
            styles: StyleEncoder::default(),
        }
    }

    fn clear_scrollback(&mut self) {
        // ED 3 is atomic with its frame. Count the preceding rows even though
        // they are no longer navigable, so stale cursors cannot alias new IDs.
        self.clear = true;
        self.pending = Rows::default();
    }

    fn gap(&mut self) {
        self.clear_scrollback();
        self.gaps += 1;
    }

    fn line(&mut self, text: &str, wrapped: bool, runs: &[StyleRun]) {
        self.pending_count += 1;
        let Some(line) = self.styles.encode(text, wrapped, runs, self.limits.bytes) else {
            // Never splice rows across an unretainable row. Later rows in
            // the same batch still form a valid contiguous suffix.
            self.clear_scrollback();
            return;
        };
        let cost = line.cost();
        self.pending.make_room(1, cost, self.limits);
        self.pending.bytes += cost;
        self.pending.lines.push_back(line);
    }

    fn commit(&mut self) {
        if self.pending_count == 0 && !self.clear {
            return;
        }
        let count = std::mem::take(&mut self.pending_count);
        if std::mem::take(&mut self.clear) || count > self.pending.lines.len() as u64 {
            self.rows = std::mem::take(&mut self.pending);
        } else {
            self.rows
                .make_room(self.pending.lines.len(), self.pending.bytes, self.limits);
            if self.rows.lines.is_empty() {
                std::mem::swap(&mut self.rows, &mut self.pending);
            } else {
                self.rows.bytes += std::mem::take(&mut self.pending.bytes);
                self.rows.lines.append(&mut self.pending.lines);
            }
        }
        self.mark.sequence += 1;
        self.mark.generation += std::mem::take(&mut self.gaps);
        self.mark.next += count;
        self.mark.first = self.mark.next - self.rows.lines.len() as u64;
    }

    fn select(&self, before: u64, end: usize, count: usize) -> View {
        View {
            mark: self.mark,
            before,
            limits: self.limits,
            stored_bytes: self.rows.bytes,
            pending_bytes: self.pending.bytes,
            lines: self.rows.lines.range(end - count..end).cloned().collect(),
        }
    }

    fn page(&self, generation: u64, before: u64, rows: usize) -> View {
        if generation != self.mark.generation
            || before <= self.mark.first
            || before > self.mark.next
        {
            return self.select(before, 0, 0);
        }
        let end = (before - self.mark.first) as usize;
        let start = end.saturating_sub(rows.min(MAX_PAGE_ROWS));
        let mut count = 0;
        let mut bytes = 0;
        for line in self.rows.lines.range(start..end).rev() {
            bytes += line.payload_size();
            if count > 0 && bytes > MAX_PAGE_TEXT {
                break;
            }
            count += 1;
        }
        self.select(before, end, count)
    }

    fn view(&self, limit: Option<usize>) -> View {
        let end = self.rows.lines.len();
        let mut remaining = limit.unwrap_or(usize::MAX);
        if remaining >= self.rows.bytes {
            return self.select(self.mark.next, end, end);
        }
        let mut count = 0;
        for line in self.rows.lines.iter().rev() {
            let cost = line.cost();
            if cost > remaining {
                break;
            }
            remaining -= cost;
            count += 1;
        }
        self.select(self.mark.next, end, count)
    }
}

// Console -> HISTORY. Readers release HISTORY before serialization or I/O.
static HISTORY: OnceLock<Mutex<Store>> = OnceLock::new();

pub fn init(limits: HistoryLimits) {
    HISTORY.get_or_init(|| Mutex::new(Store::new(limits)));
}

fn store() -> MutexGuard<'static, Store> {
    HISTORY.get().unwrap().lock().unwrap()
}

pub(crate) fn enabled() -> bool {
    store().limits.enabled()
}

pub(crate) fn boundary() -> Boundary {
    store().mark
}

pub(crate) fn write_page(
    out: impl Write,
    session_id: &str,
    generation: u64,
    before: u64,
    rows: usize,
) -> io::Result<()> {
    let page = store().page(generation, before, rows);
    page.write_json(out, Some(session_id))
}

pub fn info() -> Value {
    let (limits, mark, stored, pending) = {
        let s = store();
        (s.limits, s.mark, s.rows.bytes, s.pending.bytes)
    };
    json!({
        "budget_rows": limits.rows,
        "stored_rows": mark.next - mark.first,
        "budget_bytes": limits.bytes,
        "stored_bytes": stored,
        "pending_bytes": pending,
        "sequence": mark.sequence,
        "generation": mark.generation,
        "oldest_line_id": mark.first,
        "next_line_id": mark.next,
    })
}

pub(crate) struct Recorder;

impl openconsole_rs_core::History for Recorder {
    fn clear_scrollback(&self) {
        store().clear_scrollback();
    }

    fn gap(&self) {
        store().gap();
    }

    fn line(&self, text: &str, wrapped: bool, runs: &[StyleRun]) {
        store().line(text, wrapped, runs);
    }

    fn commit(&self) {
        store().commit();
    }
}

pub struct View {
    mark: Boundary,
    before: u64,
    limits: HistoryLimits,
    stored_bytes: usize,
    pending_bytes: usize,
    lines: Vec<Arc<Line>>,
}

pub fn view(limit: Option<usize>) -> View {
    store().view(limit)
}

impl View {
    pub fn write(&self, mut out: impl Write, json: bool) -> io::Result<()> {
        if json {
            return self.write_json(out, None);
        }
        for line in &self.lines {
            // Native MeasureRight already excludes a wide glyph's padding
            // cell. Actual spaces on forced wraps are text.
            let text = if line.wrapped {
                &*line.text
            } else {
                line.text.trim_end_matches(' ')
            };
            write_text(&mut out, text, false)?;
            if !line.wrapped {
                writeln!(out)?;
            }
        }
        if self.lines.last().is_some_and(|line| line.wrapped) {
            writeln!(out)?;
        }
        Ok(())
    }

    fn write_json(&self, mut out: impl Write, session_id: Option<&str>) -> io::Result<()> {
        if let Some(id) = session_id {
            write!(out, r#"{{"session_id":"{id}","#)?;
        } else {
            write!(
                out,
                concat!(
                    r#"{{"budget_rows":{},"stored_rows":{},"#,
                    r#""budget_bytes":{},"stored_bytes":{},"pending_bytes":{},"#,
                ),
                self.limits.rows,
                self.mark.next - self.mark.first,
                self.limits.bytes,
                self.stored_bytes,
                self.pending_bytes,
            )?;
        }
        write!(
            out,
            concat!(
                r#""generation":{},"sequence":{},"#,
                r#""oldest_line_id":{},"next_line_id":{},"lines":["#
            ),
            self.mark.generation, self.mark.sequence, self.mark.first, self.mark.next,
        )?;
        let first = self.before - self.lines.len() as u64;
        for (i, line) in self.lines.iter().enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            let line_id = first + i as u64;
            write!(out, r#"{{"line_id":{line_id},"text":""#)?;
            write_text(&mut out, &line.text, true)?;
            write!(out, r#"","wrapped":{}"#, line.wrapped)?;
            line.write_runs(&mut out)?;
            out.write_all(b"}")?;
        }
        out.write_all(b"]}")
    }
}

// JSON also needs DEL and C1 escaped for terminal output. Stream unmodified
// spans directly, without allocating a second (possibly expanded) frame.
fn write_text(out: &mut impl Write, text: &str, json: bool) -> io::Result<()> {
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        if ch.is_control() || json && matches!(ch, '"' | '\\') {
            out.write_all(&text.as_bytes()[start..i])?;
            if json {
                write!(out, "\\u{:04x}", ch as u32)?;
            } else {
                out.write_all("�".as_bytes())?;
            }
            start = i + ch.len_utf8();
        }
    }
    out.write_all(&text.as_bytes()[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(view: &View) -> String {
        let mut output = Vec::new();
        view.write(&mut output, false).unwrap();
        String::from_utf8(output).unwrap()
    }

    fn export(view: &View, id: Option<&str>) -> Value {
        let mut output = Vec::new();
        view.write_json(&mut output, id).unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(!text.chars().any(char::is_control));
        serde_json::from_str(text).unwrap()
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn page_json(page: &View) -> Value {
        export(page, Some(ID))
    }

    fn color_run(offset: u32, color: i32) -> StyleRun {
        StyleRun {
            offset,
            style: Style {
                flags: 0x305,
                fg: color,
                bg: -1,
                underline: 0,
            },
        }
    }

    #[test]
    fn exact_row_cap_rotates_during_bursts_and_while_readers_hold_pages() {
        let mut store = Store::new(HistoryLimits {
            rows: 3,
            bytes: 1 << 20,
        });
        for i in 0..200 {
            store.line(&i.to_string(), false, &[]);
        }
        assert_eq!(store.mark.next, 0);
        assert_eq!(store.pending.lines.len(), 3);
        store.commit();
        let old = store.page(0, 200, 128);
        let pinned = store.view(None);
        assert_eq!(old.mark.first, 197);
        assert_eq!(plain(&pinned), "197\n198\n199\n");
        store.line("200", false, &[]);
        store.commit();
        assert_eq!(plain(&store.view(None)), "198\n199\n200\n");
        assert!(store.page(0, 198, 128).lines.is_empty());
        let partial = page_json(&store.page(0, 200, 128));
        assert_eq!(partial["lines"].as_array().unwrap().len(), 2);
        assert_eq!(partial["lines"][0]["text"], "198");
        let exported = export(&store.view(None), None);
        assert_eq!(exported["stored_rows"], 3);
        assert_eq!(exported["lines"][0]["text"], "198");
        for i in 201..500 {
            store.line(&i.to_string(), false, &[]);
            store.commit();
        }
        assert_eq!(plain(&store.view(None)), "497\n498\n499\n");
        assert!(store.page(0, 201, 3).lines.is_empty());
        let current = page_json(&store.page(0, 500, 128));
        assert_eq!(current["oldest_line_id"], 497);
        assert_eq!(current["lines"].as_array().unwrap().len(), 3);
        assert_eq!(current["lines"][2]["line_id"], 499);
        assert_eq!(page_json(&old)["lines"][0]["line_id"], 197);
        assert_eq!(plain(&pinned), "197\n198\n199\n");
    }

    #[test]
    fn byte_cap_keeps_a_contiguous_suffix_even_after_an_unstorable_row() {
        let bytes = 2 * (LINE_COST + 1);
        let mut store = Store::new(HistoryLimits { rows: 100, bytes });
        for text in ["a", "b", "c"] {
            store.line(text, false, &[]);
        }
        store.commit();
        assert_eq!(store.rows.bytes, bytes);
        assert_eq!(plain(&store.view(None)), "b\nc\n");
        let old = store.page(0, 3, 128);
        store.line("d", false, &[]);
        store.line(&"x".repeat(bytes), false, &[]);
        store.line("e", false, &[]);
        assert_eq!(store.mark, old.mark);
        store.commit();
        assert!(store.rows.bytes <= bytes);
        assert_eq!(plain(&store.view(None)), "e\n");
        assert_eq!(store.mark.first, 5);
        assert_eq!(page_json(&store.page(0, 6, 128))["lines"][0]["text"], "e");
        assert_eq!(page_json(&old)["lines"][0]["line_id"], 1);
        store.line("f", false, &[color_run(0, 4)]);
        store.commit();
        assert_eq!(plain(&store.view(None)), "f\n");
        assert_eq!(store.rows.bytes, LINE_COST + 1 + size_of::<StyleRun>());
    }

    #[test]
    fn clear_and_gap_take_effect_only_at_commit_even_without_visible_output() {
        let mut store = Store::new(HistoryLimits::default());
        store.line("old", false, &[]);
        store.commit();
        let prior = store.mark;
        store.line("before", false, &[]);
        store.clear_scrollback();
        store.line("after", false, &[]);
        assert_eq!(store.mark, prior);
        assert_eq!(plain(&store.view(None)), "old\n");
        store.commit();
        assert!(store.page(0, 1, 128).lines.is_empty());
        assert_eq!(
            page_json(&store.page(0, 3, 128))["lines"],
            json!([
                {"line_id":2,"text":"after","wrapped":false}
            ])
        );
        assert_eq!(plain(&store.view(None)), "after\n");
        store.clear_scrollback();
        store.commit();
        assert_eq!(
            store.mark,
            Boundary {
                sequence: 3,
                generation: 0,
                first: 3,
                next: 3
            }
        );
        assert_eq!(store.rows.bytes, 0);
        store.line("discarded", false, &[]);
        store.gap();
        store.line("recovered", false, &[]);
        store.commit();
        for (generation, before) in [(0, 5), (1, 4), (1, 6), (1, 0)] {
            let page = store.page(generation, before, 128);
            assert!(page.lines.is_empty());
            assert_eq!(page.mark, store.mark);
        }
        assert_eq!(
            page_json(&store.page(1, 5, 128))["lines"][0]["text"],
            "recovered"
        );
    }

    #[test]
    fn pages_and_exports_publish_only_committed_rows_and_preserve_wraps() {
        let mut store = Store::new(HistoryLimits::default());
        store.line("界 ", true, &[]);
        store.line("", false, &[]);
        store.line("\"\\\n \u{9b}\x7f", false, &[]);
        assert_eq!(store.mark, Boundary::default());
        assert!(store.page(0, 3, 3).lines.is_empty());
        store.commit();
        let page = page_json(&store.page(0, 3, 3));
        assert_eq!(
            page,
            json!({
                "session_id": ID, "generation": 0, "sequence": 1,
                "oldest_line_id": 0, "next_line_id": 3,
                "lines": [
                    {"line_id": 0, "text": "界 ", "wrapped": true},
                    {"line_id": 1, "text": "", "wrapped": false},
                    {"line_id": 2, "text": "\"\\\n \u{9b}\x7f", "wrapped": false}
                ]
            })
        );
        let view = store.view(None);
        assert_eq!(plain(&view), "界 \n\"\\� ��\n");
        assert_eq!(export(&view, None)["lines"], page["lines"]);
        let last_two = view.lines[1].cost() + view.lines[2].cost();
        assert_eq!(
            export(&store.view(Some(last_two)), None)["lines"][0]["line_id"],
            1
        );
        assert_eq!(
            export(&store.view(Some(last_two - 1)), None)["lines"][0]["line_id"],
            2
        );
        assert!(store.view(Some(1)).lines.is_empty());
    }

    #[test]
    fn literal_styles_and_large_offsets_survive_palette_saturation_and_eviction() {
        let mut store = Store::new(HistoryLimits {
            rows: 1,
            bytes: 1 << 20,
        });
        let mut runs: Vec<_> = (0..300)
            .map(|i| color_run(i, 0x01000000 + i as i32))
            .collect();
        runs.push(color_run(65536, 0x01000000));
        let text = "x".repeat(65537);
        store.line(&text, false, &runs);
        store.commit();
        let expected: Vec<_> = runs
            .iter()
            .map(|r| json!([r.offset, 0x305, r.style.fg, -1, 0]))
            .collect();
        let old = store.page(0, 1, 1);
        let pinned = store.view(None);
        store.line("ok", false, &[color_run(0, 9), color_run(1, 8)]);
        store.commit();
        assert_eq!(page_json(&old)["lines"][0]["runs"], json!(expected));
        assert_eq!(export(&pinned, None)["lines"][0]["runs"], json!(expected));
        assert_eq!(
            page_json(&store.page(0, 2, 1))["lines"][0]["runs"],
            json!([[0, 0x305, 9, -1, 0], [1, 0x305, 8, -1, 0]])
        );
    }

    #[test]
    fn dense_repeated_styles_fit_the_budget_but_pages_limit_expanded_data() {
        let mut store = Store::new(HistoryLimits {
            rows: 100,
            bytes: 64 << 10,
        });
        let text = "x".repeat(500);
        let runs: Vec<_> = (0..500).map(|i| color_run(i, (i % 2) as i32)).collect();
        for _ in 0..2 {
            for _ in 0..10 {
                store.line(&text, false, &runs);
            }
            store.commit();
        }
        assert_eq!(store.mark.first, 0);
        assert!(store.rows.bytes <= store.limits.bytes);
        let page = page_json(&store.page(0, 20, 128));
        assert_eq!(page["lines"][0]["line_id"], 8);
        assert_eq!(page["lines"][11]["line_id"], 19);
        assert_eq!(
            page["lines"][11]["runs"][499],
            json!([499, 0x305, 1, -1, 0])
        );
    }

    #[test]
    fn page_limits_take_a_suffix_and_allow_one_oversized_row() {
        let mut store = Store::new(HistoryLimits::default());
        let large = "x".repeat(MAX_PAGE_TEXT + 1);
        store.line(&large, false, &[]);
        store.line("older", true, &[]);
        store.line(&large[..MAX_PAGE_TEXT], false, &[]);
        for _ in 0..129 {
            store.line("", false, &[]);
        }
        store.commit();
        let newest = page_json(&store.page(0, 132, usize::MAX));
        assert_eq!(newest["lines"][0]["line_id"], 4);
        assert_eq!(newest["lines"][127]["line_id"], 131);
        let limited = page_json(&store.page(0, 4, 4));
        assert_eq!(limited["lines"][0]["line_id"], 2);
        assert_eq!(limited["lines"][1]["line_id"], 3);
        assert_eq!(page_json(&store.page(0, 1, 1))["lines"][0]["text"], large);
    }
}
