//! Platform-neutral terminal interfaces and local host protocol v1,
//! compatible with OpenConsole v0.1.0.
//!
//! Each `ctl` connection carries one request and reply. A successful attach,
//! snapshot or history reservation lets the **same client process** connect to
//! `vt`, `snap` or `hist` respectively on the **same host process**. After
//! authentication `vt` is an unframed, duplex VT stream. `snap` and `hist`
//! carry length-prefixed chunks; use the history helpers for text exports too.
//!
//! The transport must verify OS peer credentials and PIDs, enforce deadlines
//! (1,500 ms total for each proof), and authenticate **each** channel before
//! using it. The proof neither encrypts the stream nor authenticates later
//! messages. Do not expose these endpoints on a network.
//!
//! Encode one request and read it at the other end of an authenticated channel:
//!
//! ```
//! use reconsole_tty::{read_request, write_request};
//! use serde_json::json;
//!
//! let mut wire = Vec::new();
//! write_request(&mut wire, "session.resize", &json!({"cols": 100, "rows": 30}))?;
//! let request = read_request(&mut &wire[..])?;
//! assert_eq!(request["params"]["cols"], 100);
//! # Ok::<(), std::io::Error>(())
//! ```
#![forbid(unsafe_code)]

mod auth;
mod control;
mod export;
mod model;
#[cfg(test)]
mod tests;

pub use auth::{authenticate_client, authenticate_server};
pub use control::{read_reply, read_request, write_reply, write_request};
pub use export::{read_history, read_snapshot, write_history, write_snapshot};
pub use model::{HostInfo, Snapshot};
use std::{io, path::Path};

/// A duplex VT stream. Dropping it releases the interactive seat, not the host.
pub trait Terminal: Send + Sync {
    /// Read raw VT bytes. An idle stream returns [`io::ErrorKind::TimedOut`], not EOF.
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize>;
    /// Send the entire input slice without adding a line ending.
    fn input(&self, bytes: &[u8]) -> io::Result<()>;
    /// Set the attached terminal's size in character cells.
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
}

/// Native host operations within one namespace. The caller owns the registry;
/// the backend owns host authentication, credentials and the interactive stream.
pub trait SessionBackend {
    /// The platform's authenticated, interactive connection.
    type Stream: Terminal;
    /// Private directory for this namespace's records and credentials.
    fn directory(&self) -> &Path;
    /// Check for a reserved name without assuming its host is alive.
    fn has_credential(&self, name: &str) -> io::Result<bool>;
    /// `args` includes the program at index zero. Zero history disables scrollback.
    fn start(&self, name: &str, cwd: &Path, args: &[&str], history: usize) -> io::Result<()>;
    /// Remove the capability after the caller has confirmed the host exited.
    fn forget(&self, name: &str) -> io::Result<()>;
    /// Only a confirmed exit is `Ok(None)`. Authentication or transport failures are errors.
    fn info(&self, name: &str) -> io::Result<Option<HostInfo>>;
    /// Read the active page without attaching, or return [`io::ErrorKind::Unsupported`].
    fn snapshot(&self, name: &str) -> io::Result<Snapshot>;
    /// Disconnect the current client without stopping the program.
    fn detach(&self, name: &str) -> io::Result<()>;
    /// Request shutdown. Poll [`Self::info`] before forgetting the name.
    fn terminate(&self, name: &str) -> io::Result<()>;
    /// Change the host grid even when no client is attached.
    fn resize(&self, name: &str, cols: u16, rows: u16) -> io::Result<()>;
    /// Acquire the exclusive stream with an optional initial `(columns, rows)` grid.
    fn attach(&self, name: &str, size: Option<(u16, u16)>) -> io::Result<Self::Stream>;
}

/// Maximum JSON-RPC control line in bytes, including the final LF.
pub const CONTROL_LIMIT: usize = 4096;
/// Largest payload in one snapshot or history chunk, excluding its length.
pub const CHUNK_LIMIT: usize = 32 * 1024;
/// Maximum aggregate serialized JSON snapshot size, excluding chunk framing.
pub const MAX_REPLY: usize = 16 * 1024 * 1024;
/// Upper bound for the `session.history` selection limit, not the encoded size.
pub const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

/// Whether a session or namespace name is safe as a v1 endpoint component.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Whether a grid can be requested by `session.attach` or `session.resize`.
pub fn valid_grid(cols: u16, rows: u16) -> bool {
    (2..=500).contains(&cols) && (2..=300).contains(&rows)
}
