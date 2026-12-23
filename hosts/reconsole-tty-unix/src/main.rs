//! One detached Linux PTY owner per session, launched by the `reconsole` SDK.
#[cfg(not(target_os = "linux"))]
compile_error!("reconsole-pty requires Linux");

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod pty;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    host::run()
}
