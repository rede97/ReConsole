//! Platform-neutral terminal interfaces and local host protocol v1,
//! compatible with OpenConsole v0.1.0.
//!
//! Each `ctl` connection carries one request and reply. A successful attach,
//! snapshot or history reservation lets the **same client process** connect to
//! `vt`, `snap` or `hist` respectively on the **same host process**. After
//! authentication `vt` carries raw VT in both directions by default. Only
//! [`SessionBackend::attach_view`] may negotiate framed output. Feed that
//! stream through [`OutputDecoder`] even when a legacy host returns raw VT.
//! `snap` and `hist` carry length-prefixed chunks; use [`read_page`] for
//! scrollback pages and the history helpers for text exports.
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
mod history;
mod model;
mod output;
pub mod serial;
#[cfg(test)]
mod tests;
#[cfg(all(feature = "unix", any(target_os = "linux", target_os = "macos")))]
pub mod unix;

pub use auth::{authenticate_client, authenticate_server};
pub use control::{
    read_reply, read_request, read_server_request, read_user_reply, write_reply, write_request,
};
pub use export::{
    ExportWriter, decode_history_page, read_history, read_page, read_snapshot, write_history,
    write_snapshot,
};
pub use history::{HistoryLimits, MAX_HISTORY_ROWS, parse_history};
pub use model::{
    Activity, ActivityKind, Boundary, HistoryLine, HistoryPage, HostInfo, Snapshot, StyleRun,
};
pub use output::{Capabilities, Output, OutputDecoder};
use std::{io, path::Path};

/// A duplex VT stream. Dropping it releases the interactive seat, not the host.
pub trait Terminal: Send + Sync {
    /// Read wire bytes (raw VT unless view framing was negotiated).
    /// An idle stream returns [`io::ErrorKind::TimedOut`], not EOF.
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize>;
    /// Send the entire input slice without adding a line ending.
    fn input(&self, bytes: &[u8]) -> io::Result<()>;
    /// Set the attached terminal's size in character cells.
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    /// Fetch up to `rows` (1–128) main-screen lines before the exclusive cursor.
    /// Use the generation and cursor from a live [`Output::Commit`]. Without
    /// negotiated scrollback this returns [`io::ErrorKind::Unsupported`].
    fn history_page(&self, generation: u64, before: u64, rows: usize) -> io::Result<HistoryPage> {
        let _ = (generation, before, rows);
        Err(io::ErrorKind::Unsupported.into())
    }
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
    /// Acquire a raw VT stream with an optional initial `(columns, rows)` grid.
    fn attach(&self, name: &str, size: Option<(u16, u16)>) -> io::Result<Self::Stream>;
    /// Attach a viewer, negotiating output extensions where available.
    /// The default uses a sized raw attach without extensions.
    fn attach_view(
        &self,
        name: &str,
        cols: u16,
        rows: u16,
    ) -> io::Result<(Self::Stream, Capabilities)> {
        let stream = self.attach(name, Some((cols, rows)))?;
        Ok((stream, Capabilities::default()))
    }
}

/// Maximum JSON-RPC control line in bytes, including the final LF.
pub const CONTROL_LIMIT: usize = 4096;
/// Largest payload in one snapshot or history chunk, excluding its length.
pub const CHUNK_LIMIT: usize = 32 * 1024;
/// Maximum aggregate serialized JSON snapshot size, excluding chunk framing.
pub const MAX_REPLY: usize = 16 * 1024 * 1024;
/// Upper bound for the `session.history` selection limit, not the encoded size.
pub const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

const MAX_PAGE_ROWS: usize = 128;

fn valid_session_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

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
