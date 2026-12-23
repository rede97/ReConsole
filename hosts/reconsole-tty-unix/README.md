# reconsole-tty-unix

`reconsole-pty` is the standalone **Linux** host for the [ReConsole terminal protocol v1](https://docs.rs/reconsole-tty). Each process owns one PTY and its application. All client code lives in the [reconsole SDK](https://docs.rs/reconsole). There is no host library or macOS implementation.

## Install the host

On Linux, build the host from the repository root in the separate hosts workspace:

```sh
cargo build --manifest-path hosts/Cargo.toml --release --locked -p reconsole-tty-unix
```

Ship `hosts/target/release/reconsole-pty` beside the executable that uses the SDK. Building the SDK does not build or install the host. The host expects an inherited bootstrap socket on standard input; it is not an interactive CLI. Launch requires Linux 5.11 or newer for `close_range(CLOSE_RANGE_CLOEXEC)` and access to `/dev/pts`.

## Connect from Rust

Depend on `reconsole`, not this package. `Runtime::open` selects `reconsole::unix::LinuxBackend` on Linux.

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

Use the same namespace, UID and `XDG_RUNTIME_DIR` across restarts. Without that variable the SDK and host use a private `/tmp/reconsole-UID` directory. Both peers check `SO_PEERCRED` and a per-session key over private Unix sockets. Do not put the host in a job or cgroup that is killed with the editor.

Only one interactive stream can attach. The host continues draining output while detached. Reattachment resumes live bytes; it does **not** reconstruct missed output. Screen snapshots and nonzero history budgets return `Unsupported`.

Call `session.terminate()` to stop the program. After a normal exit or termination, `session.info()?.status` becomes `reconsole::Status::Exited`; `session.forget()` releases the name for reuse.
