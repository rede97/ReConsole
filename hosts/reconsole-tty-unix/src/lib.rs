//! One detached Unix PTY owner per session, launched by the `reconsole` SDK.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod history;
mod host;
mod modes;
mod pty;

pub use host::run;
