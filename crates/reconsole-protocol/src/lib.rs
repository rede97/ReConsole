//! ReConsole service framing and [SSH negotiation](hello). The transport is
//! a duplex byte stream, not a PTY. This crate does not open sockets or run SSH.
//! After an attach, decode input with [`Input::decode`]. Output is raw VT
//! unless the operation explicitly negotiated native view records.
//!
//! ```
//! use reconsole_protocol::{read_frame, write_frame, MAX_REQUEST};
//! let mut wire = Vec::new();
//! write_frame(&mut wire, br#"{"op":"list"}"#)?;
//! let request = read_frame(&mut &wire[..], MAX_REQUEST)?;
//! assert_eq!(request, br#"{"op":"list"}"#);
//! # Ok::<(), std::io::Error>(())
//! ```
// Retain the old wire codec for SDK users, never enable it in the manager or clients.
#[cfg(feature = "device")]
pub mod device;
pub mod hello;
pub mod status;
pub mod watch;

use std::io::{self, Read, Write};

/// Maximum ordinary request payload in bytes, excluding the length field.
pub const MAX_REQUEST: usize = 65536;
/// Maximum service response or watch event payload in bytes.
pub const MAX_REPLY: usize = 16 * 1024 * 1024;

/// Marks an opted-in SSH response length. The low bits count the decoded
/// length field (four bytes) and the independent Zstd frame together.
pub const ZSTD_FRAME_FLAG: u32 = 1 << 31;
/// Minimum original JSON body size eligible for frame compression.
pub const ZSTD_FRAME_MIN: usize = 1024;

/// Operations that accept `accept_zstd: true` after negotiating `zstd_frames`.
/// For subscriptions this applies to events only, not the opening reply.
pub fn supports_zstd_frame(op: &str) -> bool {
    matches!(
        op,
        "history.page" | "list" | "snapshot" | "watch" | "observe"
    )
}

/// Local IPC marker sent only by the SSH bridge before the client's JSON frame.
/// It selects the restricted bridge path even for same-logon connections.
pub const SSH_HELLO: &[u8] = b"ReConsole/ssh/v2";

/// Extract display-only identification. Neither this label nor the IPC marker
/// authenticates a user; that requires SSH and the local account checks.
pub fn ssh_client(request: &serde_json::Value) -> io::Result<&serde_json::Value> {
    let client = &request["client"];
    if client.as_object().is_some_and(|v| v.len() == 3)
        && ["name", "app", "platform"]
            .iter()
            .all(|&k| client[k].as_str().is_some_and(valid_name))
    {
        Ok(client)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid SSH client identity",
        ))
    }
}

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
    if bytes.len() >= ZSTD_FRAME_FLAG as usize {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let size = bytes.len() as u32;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(bytes)?;
    out.flush()
}

/// Read an ordinary frame, rejecting flagged lengths and sizes above `max`
/// before allocating. This reader never opts in to compressed SSH frames.
pub fn read_frame(input: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size >= ZSTD_FRAME_FLAG as usize || size > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Input framing is independent of the negotiated terminal output format.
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
    fn a_bridge_must_report_a_bounded_client_identity_not_privileges() {
        use serde_json::json;
        let mut req =
            json!({"op":"list","client":{"name":"office-1","platform":"linux","app":"reconsole"}});
        assert_eq!(ssh_client(&req).unwrap()["name"], "office-1");
        for invalid in [
            json!(null),
            json!(""),
            json!("bad\nid"),
            json!("x".repeat(65)),
        ] {
            req["client"]["name"] = invalid;
            assert!(ssh_client(&req).is_err());
        }
        req["client"]["name"] = json!("office-1");
        req["client"]["owner"] = json!(true);
        assert!(ssh_client(&req).is_err());
        assert!(ssh_client(&json!({"op":"list"})).is_err());
    }

    #[test]
    fn ordinary_reader_rejects_a_flagged_length_before_consuming_the_body() {
        let mut input = (ZSTD_FRAME_FLAG | 5).to_le_bytes().to_vec();
        input.extend_from_slice(b"plain");
        let mut reader = input.as_slice();
        assert_eq!(
            read_frame(&mut reader, MAX_REPLY).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(reader, b"plain");
    }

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
