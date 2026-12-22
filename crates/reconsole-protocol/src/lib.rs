//! Service v1 wire format. The transport is a duplex byte stream, not a PTY.
pub mod device;

use std::io::{self, Read, Write};

pub const MAX_REQUEST: usize = 65536;
pub const MAX_REPLY: usize = 16 * 1024 * 1024;

pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn write_frame(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let size = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(bytes)?;
    out.flush()
}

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
    Detach,
    Bytes(&'a [u8]),
    Resize(u16, u16),
}

impl<'a> Input<'a> {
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
