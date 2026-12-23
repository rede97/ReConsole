//! Windows identity, protected storage, and authenticated local IPC primitives.
//! The OpenConsole v1 terminal adapter lives in `reconsole-tty-windows`.
#![cfg(windows)]

pub mod account;
pub mod credential;
#[cfg(feature = "service")]
pub mod device;
pub mod ipc;
