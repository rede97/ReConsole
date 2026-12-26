#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("reconsole-pty requires Linux or macOS");

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::io::Result<()> {
    reconsole_tty_unix::run(std::env::args_os().skip(1))
}
