# reconsole-tty-unix

`reconsole-pty` is the standalone Linux and macOS host for the [ReConsole terminal protocol v1](https://docs.rs/reconsole-tty). Each process owns one PTY and its application. Applications use the [reconsole SDK](https://docs.rs/reconsole), not the private host library.

## Install the host

On Linux or macOS, build the host from the repository root in the separate hosts workspace:

```sh
cargo build --manifest-path hosts/Cargo.toml --release --locked -p reconsole-tty-unix
```

Ship `hosts/target/release/reconsole-pty` beside the executable that uses the SDK. Building the SDK does not build or install the host. The host expects an inherited bootstrap socket on standard input; it is not an interactive CLI. Linux requires `/dev/pts`. When `close_range(CLOSE_RANGE_CLOEXEC)` is unavailable the SDK marks non-stdio descriptors close-on-exec individually.

On Linux, choose `reconsole-linux-{x64,arm64}.tar.xz` for the standalone host and installer. The alternative `reconsole-linux-{x64,arm64}-single` service (`--features single-binary`) starts its own executable as a separate host process for each PTY. It needs `/proc` and `/dev/pts` and is not a replacement for an SDK application's adjacent `reconsole-pty`.

macOS uses the native toolchain and a host-only `reconsole-tty-unix-macos-{x64,arm64}.tar.gz`. On Linux use Zig 0.15.2 and cargo-zigbuild 0.25.1 for **both** the host and the application to target glibc 2.17:

```sh
target="$(uname -m)-unknown-linux-gnu" # x86_64 or aarch64
cargo zigbuild --release --locked -p reconsole-service --target "$target.2.17"
cargo zigbuild --release --locked --manifest-path hosts/Cargo.toml -p reconsole-tty-unix --target "$target.2.17"
case $(uname -m) in
  x86_64) bash packaging/linux/package.sh x64 ;;
  aarch64) bash packaging/linux/package.sh arm64 ;;
esac
RECONSOLE_TEST_HOST="$PWD/hosts/target/$target/release/reconsole-pty" \
  cargo-zigbuild test --release --locked -p reconsole --target "$target.2.17" --test smoke -- --ignored
```

CI checks the ELF requirements of the extracted CLI, host and SDK test executable, then exercises them in CentOS 7 user space. Containers share their runner's kernel; this is not a boot test of a CentOS kernel or a test of its systemd user manager.

## Connect from Rust

Depend on `reconsole`, not this package. `Runtime::open` selects `reconsole::unix::UnixBackend` on Linux and macOS.

```rust
use reconsole::Runtime;
use std::io::{self, Write};

fn main() -> io::Result<()> {
    let runtime = Runtime::open("my-editor")?;
    let session = runtime.session("shell").get_or_start("/bin/sh", &["-i"])?;
    let terminal = session.attach_sized(100, 30)?;
    terminal.input(b"echo hello\n")?;
    let mut buf = [0; 4096];
    let n = terminal.read(&mut buf, 3000)?;
    io::stdout().write_all(&buf[..n])?;
    drop(terminal); // Disconnect without terminating the shell.
    Ok(())
}
```

Use the same namespace, UID and private, symlink-free `XDG_RUNTIME_DIR` across restarts. The default is `/tmp/reconsole-UID` on Linux and `/private/tmp/reconsole-UID` on macOS. Both peers check UID and PID (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` and `LOCAL_PEERPID` on macOS) and a per-session key over private Unix sockets. Do not put the host in a job or cgroup that is killed with the editor.

Only one interactive stream can attach. Reattaching restores the title, visible cells, cursor, mouse and input modes before live output, even for quiet programs on the normal screen. Full-screen jobs also receive a repaint request. The host keeps the current page and bounded rows scrolled off the main screen, including while detached. It does not record screen changes or replay old queries, notifications or clipboard writes. Use `attach_view` and `history_page` to page backward; standalone `snapshot` is unsupported. Existing sessions keep the host they started with.

Call `session.terminate()` to stop the program. After a normal exit or termination, `session.info()?.status` becomes `reconsole::Status::Exited`; `session.forget()` releases the name for reuse.
