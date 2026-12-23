use crate::{CHUNK_LIMIT, MAX_REPLY};
use serde_json::Value;
use std::io::{self, BufWriter, ErrorKind, Read, Write};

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

struct Chunks<'a, W> {
    out: &'a mut W,
    remaining: u64,
}

impl<W: Write> Write for Chunks<'_, W> {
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

/// Write a JSON `snap` export. Serialization is streamed and the terminating
/// zero length is only sent on success. Close the channel on any error.
pub fn write_snapshot(out: &mut impl Write, value: &Value) -> io::Result<()> {
    if !value["text"].is_string() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let chunks = Chunks {
        out,
        remaining: MAX_REPLY as u64,
    };
    let mut writer = BufWriter::with_capacity(CHUNK_LIMIT, chunks);
    serde_json::to_writer(&mut writer, value)?;
    let chunks = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    finish(chunks.out)
}

/// Read one complete JSON `snap` export, retaining screen metadata. The
/// aggregate JSON, including whitespace, is limited to [`MAX_REPLY`] bytes.
pub fn read_snapshot(input: &mut impl Read) -> io::Result<Value> {
    let mut bytes = Vec::new();
    loop {
        let n = chunk_len(input)?;
        if n == 0 {
            break;
        }
        let start = bytes.len();
        if n > MAX_REPLY - start {
            return Err(io::Error::new(ErrorKind::InvalidData, "snapshot too large"));
        }
        bytes.resize(start + n, 0);
        input.read_exact(&mut bytes[start..])?;
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| ErrorKind::InvalidData)?;
    if !value["text"].is_string() {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(value)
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
    finish(out)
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
