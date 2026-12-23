//! Direct access to unregistered, local Windows sessions.
//!
//! Prefer [`crate::Runtime`] for editor-owned sessions. This module is for
//! interoperating with a host started independently of the SDK registry. It
//! does not register commands, adopt a session into a service, or search other
//! namespaces for a matching name. Always select the authentication mode
//! explicitly; a failed key proof never retries in user mode.

use crate::View;
pub use reconsole_tty_windows::{DirectAuth, DirectHost};
use std::{ffi::OsString, io};

/// Configuration for a direct Windows connection. Only the returned [`View`]
/// holds the interactive seat. A new attachment verifies the host afresh.
pub struct DirectSession(reconsole_tty_windows::DirectSession);

impl DirectSession {
    /// Select a namespace, name, credentials and trusted host image.
    /// Use [`DirectHost::Adjacent`] for an ordinary application.
    pub fn new(
        namespace: &str,
        name: &str,
        auth: DirectAuth<'_>,
        host: DirectHost,
    ) -> io::Result<Self> {
        reconsole_tty_windows::DirectSession::new(namespace, name, auth, host).map(Self)
    }

    /// Open an existing host without launching or replacing it.
    pub fn attach_view(&self, cols: u16, rows: u16) -> io::Result<View> {
        self.0.attach_view(cols, rows).map(View::new)
    }

    /// Start a new host and acquire its interactive seat. `command` includes
    /// the executable at index zero. `history` is a byte budget (zero disables it).
    /// A caller-supplied key file must be new; keep it for future attachments.
    pub fn start_view(
        &self,
        command: &[OsString],
        history: usize,
        cols: u16,
        rows: u16,
    ) -> io::Result<View> {
        self.0
            .start_view(command, history, cols, rows)
            .map(View::new)
    }
}
