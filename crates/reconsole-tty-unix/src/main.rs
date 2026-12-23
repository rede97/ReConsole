//! One detached Linux PTY owner per session, launched by `LinuxBackend`.
mod host;
mod local;
mod pty;

fn main() -> std::io::Result<()> {
    host::run()
}
