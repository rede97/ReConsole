//! Client implementations only. Hosts are separate processes and build targets.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::UnixBackend as Backend;
#[cfg(windows)]
pub(crate) use windows::WindowsBackend as Backend;
