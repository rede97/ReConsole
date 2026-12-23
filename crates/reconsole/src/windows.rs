//! Direct access to unregistered, local Windows sessions.
//!
//! Prefer [`crate::Runtime`] for editor-owned sessions. This module is for
//! interoperating with a host started independently of the SDK registry. It
//! does not register commands, adopt a session into a service, or search other
//! namespaces for a matching name. Always select the authentication mode
//! explicitly; a failed key proof never retries in user mode.

pub use crate::backend::windows::{
    DirectAuth, DirectHost, DirectSession, WindowsBackend, WindowsTerminal,
};
