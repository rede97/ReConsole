//! Windows identity, protected storage, and authenticated local IPC primitives.
//! Shared by the `reconsole` client and the independent Windows host.
#![cfg(windows)]

pub mod account;
pub mod credential;
#[cfg(feature = "service")]
pub mod device;
pub mod host;
pub mod ipc;
