//! One detached Unix PTY owner per session, launched by the `reconsole` SDK.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("reconsole-pty requires Linux or macOS");

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod host;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod pty;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::io::Result<()> {
    host::run()
}
