use crate::{
    Boundary, CHUNK_LIMIT, HistoryLine, HistoryPage, MAX_PAGE_ROWS, MAX_REPLY, StyleRun,
    valid_session_id,
};
use serde::de::{
    self, DeserializeOwned, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::fmt;
use std::io::{self, BufWriter, ErrorKind, Read, Write};
use std::marker::PhantomData;

const MAX_PAGE_JSON: usize = 4 << 20;
const MAX_PAGE_PAYLOAD: usize = 128 << 10;

fn chunk_len(input: &mut impl Read) -> io::Result<usize> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let n = u32::from_le_bytes(header) as usize;
    if n > CHUNK_LIMIT {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "export chunk too large",
        ));
    }
    Ok(n)
}

struct Chunks<W> {
    out: W,
    remaining: u64,
}

impl<W: Write> Write for Chunks<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(CHUNK_LIMIT);
        if n == 0 {
            return Ok(0);
        }
        if n as u64 > self.remaining {
            return Err(io::Error::new(ErrorKind::InvalidInput, "export too large"));
        }
        self.out.write_all(&(n as u32).to_le_bytes())?;
        self.out.write_all(&bytes[..n])?;
        self.remaining -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn finish(out: &mut impl Write) -> io::Result<()> {
    out.write_all(&0u32.to_le_bytes())?;
    out.flush()
}

/// Buffered v1 export channel for hosts that generate text or JSON on demand.
/// Write UTF-8 to this sink and call [`Self::finish`] only on success. Dropping
/// the writer without finishing leaves the receiver with an incomplete export.
pub struct ExportWriter<W: Write>(BufWriter<Chunks<W>>);

impl<W: Write> ExportWriter<W> {
    fn new(out: W, remaining: u64) -> Self {
        Self(BufWriter::with_capacity(
            CHUNK_LIMIT,
            Chunks { out, remaining },
        ))
    }

    /// A text or JSON history export. Selection limits apply before encoding.
    pub fn history(out: W) -> Self {
        Self::new(out, u64::MAX)
    }

    /// A lines page, bounded to 4 MiB of JSON.
    pub fn page(out: W) -> Self {
        Self::new(out, MAX_PAGE_JSON as u64)
    }

    /// An active-screen export bounded to [`MAX_REPLY`] bytes.
    pub fn snapshot(out: W) -> Self {
        Self::new(out, MAX_REPLY as u64)
    }

    /// Flush the payload, send a zero-length terminator and flush the channel.
    pub fn finish(self) -> io::Result<()> {
        let mut chunks = self
            .0
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        finish(&mut chunks.out)
    }
}

impl<W: Write> Write for ExportWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Write a JSON `snap` export. Serialization is streamed and the terminating
/// zero length is only sent on success. Close the channel on any error.
pub fn write_snapshot(out: &mut impl Write, value: &Value) -> io::Result<()> {
    if !value["text"].is_string() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut writer = ExportWriter::snapshot(out);
    serde_json::to_writer(&mut writer, value)?;
    writer.finish()
}

fn read_json<T: DeserializeOwned>(input: &mut impl Read, limit: usize) -> io::Result<T> {
    let mut bytes = Vec::new();
    loop {
        let n = chunk_len(input)?;
        if n == 0 {
            break;
        }
        let start = bytes.len();
        if n > limit - start {
            return Err(io::Error::new(ErrorKind::InvalidData, "export too large"));
        }
        bytes.resize(start + n, 0);
        input.read_exact(&mut bytes[start..])?;
    }
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

/// Read one complete JSON `snap` export, retaining screen metadata. The
/// aggregate JSON, including whitespace, is limited to [`MAX_REPLY`] bytes.
pub fn read_snapshot(input: &mut impl Read) -> io::Result<Value> {
    let value: Value = read_json(input, MAX_REPLY)?;
    if !value["text"].is_string() {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(value)
}

// serde's derived struct decoder also accepts positional arrays. Pages and
// lines require named fields; only the individual style runs are positional.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a history object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        d.deserialize_map(Fields(PhantomData))
    }
}

#[derive(Deserialize)]
struct PageReply {
    session_id: String,
    sequence: u64,
    generation: u64,
    oldest_line_id: u64,
    next_line_id: u64,
    #[serde(deserialize_with = "history_lines")]
    lines: Vec<HistoryLine>,
}

fn history_lines<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<HistoryLine>, D::Error> {
    struct Lines;

    impl<'de> Visitor<'de> for Lines {
        type Value = Vec<HistoryLine>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array of history lines")
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
            let mut lines = Vec::new();
            let mut payload = 0;
            while let Some(Object(line)) = seq.next_element::<Object<HistoryLine>>()? {
                // One oversized row is permitted so paging can always progress.
                payload += line.text.len() + line.runs.len() * size_of::<StyleRun>();
                if lines.len() == MAX_PAGE_ROWS || !lines.is_empty() && payload > MAX_PAGE_PAYLOAD {
                    return Err(de::Error::custom("history page too large"));
                }
                if line.text.chars().any(char::is_control) {
                    return Err(de::Error::custom("control character in history line"));
                }
                let mut previous = None;
                for run in &line.runs {
                    let i = run.offset as usize;
                    if i >= line.text.len()
                        || !line.text.is_char_boundary(i)
                        || previous.is_some_and(|p| p >= i)
                    {
                        return Err(de::Error::custom("invalid history style offset"));
                    }
                    previous = Some(i);
                }
                lines.push(line);
            }
            Ok(lines)
        }
    }

    d.deserialize_seq(Lines)
}

/// Read a `session.history` lines export, bounded to 4 MiB of chunked JSON.
/// Pass the exact negotiated host ID and request parameters. Verify the PID
/// and authenticate the `hist` channel separately; the ID is not a credential.
///
/// A valid page ends just before `before` and contains at most `rows` (1–128)
/// contiguous lines. A stale generation or cursor returns an empty page with
/// the current boundary. Ignore obsolete responses and never advance the live
/// display using a download's boundary instead of [`crate::Output::Commit`].
pub fn read_page(
    input: &mut impl Read,
    session_id: &str,
    generation: u64,
    before: u64,
    rows: usize,
) -> io::Result<HistoryPage> {
    if !valid_session_id(session_id) || !(1..=MAX_PAGE_ROWS).contains(&rows) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let Object(page): Object<PageReply> = read_json(input, MAX_PAGE_JSON)?;
    checked_page(page, session_id, generation, before, rows)
}

/// Decode the `ok` payload of an authenticated service `history.page` reply.
/// Apply the same line, style, generation and cursor checks as [`read_page`].
pub fn decode_history_page(
    value: Value,
    session_id: &str,
    generation: u64,
    before: u64,
    rows: usize,
) -> io::Result<HistoryPage> {
    if !valid_session_id(session_id) || !(1..=MAX_PAGE_ROWS).contains(&rows) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let Object(page) = Object::<PageReply>::deserialize(value)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    checked_page(page, session_id, generation, before, rows)
}

fn checked_page(
    page: PageReply,
    session_id: &str,
    generation: u64,
    before: u64,
    rows: usize,
) -> io::Result<HistoryPage> {
    let boundary = Boundary {
        sequence: page.sequence,
        generation: page.generation,
        first: page.oldest_line_id,
        next: page.next_line_id,
    };
    let lines = page.lines;
    let stale =
        boundary.generation != generation || before <= boundary.first || before > boundary.next;
    if page.session_id != session_id
        || boundary.first > boundary.next
        || lines.len() > rows
        || lines.is_empty() != stale
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut cursor = before;
    for line in lines.iter().rev() {
        cursor = cursor.checked_sub(1).ok_or(ErrorKind::InvalidData)?;
        if line.line_id != cursor || cursor < boundary.first {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(HistoryPage { boundary, lines })
}

// A chunk may split a Unicode scalar. In particular, Windows console writers
// require complete UTF-8 code points even when forwarding an export verbatim.
fn copy_text(
    out: &mut impl Write,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let mut buf = [0; CHUNK_LIMIT + 3];
    let mut pending = 0;
    loop {
        let n = match read(&mut buf[pending..pending + CHUNK_LIMIT]) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n == 0 {
            return if pending == 0 {
                Ok(())
            } else {
                Err(ErrorKind::InvalidData.into())
            };
        }
        let end = pending + n;
        let valid = match std::str::from_utf8(&buf[..end]) {
            Ok(_) => end,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => return Err(ErrorKind::InvalidData.into()),
        };
        out.write_all(&buf[..valid])?;
        pending = end - valid;
        buf.copy_within(valid..end, 0);
    }
}

/// Stream a UTF-8 text or JSON history export to a `hist` channel. The same
/// framing is used for plain-text `snap` exports. Close the channel on error.
pub fn write_history(out: &mut impl Write, source: &mut impl Read) -> io::Result<()> {
    let mut chunks = Chunks {
        out,
        remaining: u64::MAX,
    };
    copy_text(&mut chunks, |buf| source.read(buf))?;
    finish(chunks.out)
}

/// Copy a text or JSON `hist` export (or text snapshot) to a UTF-8 sink in
/// bounded memory. The history selection limit does not bound encoded bytes;
/// cap the sink if buffering the result. EOF before a zero length is an error.
pub fn read_history(input: &mut impl Read, out: &mut impl Write) -> io::Result<()> {
    copy_text(out, |buf| {
        let n = chunk_len(input)?;
        input.read_exact(&mut buf[..n])?;
        Ok(n)
    })?;
    out.flush()
}
