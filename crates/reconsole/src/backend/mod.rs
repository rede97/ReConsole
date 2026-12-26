//! Client implementations only. Hosts are separate processes and build targets.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::UnixBackend as Backend;
#[cfg(windows)]
pub(crate) use windows::WindowsBackend as Backend;

// A distinct method prevents an old host ignoring a seat precondition.
fn termination(attached: Option<bool>) -> (&'static str, serde_json::Value) {
    match attached {
        Some(attached) => (
            "session.terminate_if",
            serde_json::json!({"attached":attached}),
        ),
        None => ("session.terminate", serde_json::json!({})),
    }
}
