//! Service v1 wire format. The transport is a duplex byte stream, not a PTY.
//!
//! This crate does not open sockets or run SSH. Establish a trusted transport
//! first. For an attached session, decode input frames with [`Input::decode`]
//! and read output as **raw VT**, not length-prefixed frames.
//!
//! ```
//! use reconsole_protocol::{read_frame, write_frame, MAX_REQUEST};
//! let mut wire = Vec::new();
//! write_frame(&mut wire, br#"{"op":"list"}"#)?;
//! let request = read_frame(&mut &wire[..], MAX_REQUEST)?;
//! assert_eq!(request, br#"{"op":"list"}"#);
//! # Ok::<(), std::io::Error>(())
//! ```
pub mod device;
pub mod watch;

use std::io::{self, Read, Write};

/// Maximum ordinary request payload in bytes, excluding the length field.
pub const MAX_REQUEST: usize = 65536;
/// Maximum service response or watch event payload in bytes.
pub const MAX_REPLY: usize = 16 * 1024 * 1024;

/// Accept 1–64 ASCII alphanumerics, hyphens or underscores.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Write and flush one little-endian `u32` length and payload.
/// The caller enforces any operation-specific size limit.
pub fn write_frame(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let size = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(bytes)?;
    out.flush()
}

/// Read one frame, rejecting lengths above `max` before allocating.
pub fn read_frame(input: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// After attach, output is raw VT. Only input and resize still have framing.
#[derive(Debug, PartialEq, Eq)]
pub enum Input<'a> {
    /// Release the interactive seat without terminating the session.
    Detach,
    /// Non-empty terminal input, borrowed from the frame.
    Bytes(&'a [u8]),
    /// Requested columns and rows. Validate the grid before applying it.
    Resize(u16, u16),
}

impl<'a> Input<'a> {
    /// Decode a complete payload after removing its four-byte length.
    pub fn decode(frame: &'a [u8]) -> io::Result<Self> {
        match frame {
            [] => Ok(Self::Detach),
            [0, bytes @ ..] if !bytes.is_empty() => Ok(Self::Bytes(bytes)),
            [1, a, b, c, d] => Ok(Self::Resize(
                u16::from_le_bytes([*a, *b]),
                u16::from_le_bytes([*c, *d]),
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid attach frame",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detach_is_not_an_empty_input_or_a_split_frame() {
        assert_eq!(Input::decode(&[]).unwrap(), Input::Detach);
        assert!(Input::decode(&[0]).is_err());
        assert!(Input::decode(&[1, 80, 0, 30]).is_err());
        assert_eq!(
            Input::decode(&[0, 0x1d, 0, 255]).unwrap(),
            Input::Bytes(&[0x1d, 0, 255])
        );
        assert_eq!(
            Input::decode(&[1, 0x2c, 1, 24, 0]).unwrap(),
            Input::Resize(300, 24)
        );
        let mut frame = &[4, 0, 0, 0, 1, 2][..];
        assert_eq!(
            read_frame(&mut frame, MAX_REQUEST).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut oversized = &[1, 0, 1, 0][..];
        assert_eq!(
            read_frame(&mut oversized, MAX_REQUEST).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
