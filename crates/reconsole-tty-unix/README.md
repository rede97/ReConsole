# reconsole-tty-unix

Experimental **Linux** backend for [reconsole](https://docs.rs/reconsole). The library connects to a separate `reconsole-pty` process per session. macOS and other Unix systems are not implemented.

## Install the host

The default library build does not install an executable. On Linux, build the matching 0.1 host and ship it next to the application that uses the SDK:

```sh
cargo install reconsole-tty-unix --version '0.1' --locked --features host --bin reconsole-pty
```

From the repository, use `cargo build --release --locked -p reconsole-tty-unix --features host --bin reconsole-pty`. The executable uses an inherited bootstrap socket; it is not an interactive CLI. The launcher needs Linux 5.11 or newer for `close_range(CLOSE_RANGE_CLOEXEC)` and access to `/dev/pts`.

`LinuxBackend` implements the [v1 terminal interface](https://docs.rs/reconsole-tty). Peers check `SO_PEERCRED` and a per-session key over private Unix sockets. Keep the same UID and `XDG_RUNTIME_DIR` across restarts. Without that variable a private `/tmp/reconsole-UID` directory is used. Do not put the host in a job or cgroup that is killed with the editor.

Only one interactive stream can attach. The host continues draining output while detached. Reattachment resumes live bytes; it does **not** reconstruct missed output. Screen snapshots and nonzero history budgets return `Unsupported`.

[API](https://docs.rs/reconsole-tty-unix) · Rust 1.89+ · MIT OR Apache-2.0
