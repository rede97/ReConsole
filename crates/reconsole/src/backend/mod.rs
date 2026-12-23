//! Client implementations only. Hosts are separate processes and build targets.
#[cfg(target_os = "linux")]
pub mod unix;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(target_os = "linux")]
pub(crate) use unix::LinuxBackend as Backend;
#[cfg(windows)]
pub(crate) use windows::WindowsBackend as Backend;
