# reconsole

Embed a persistent terminal in a Rust application without running a management service. A separate native host owns each session. Closing the editor drops the interactive stream; reopening the same namespace can reconnect to the original process.

```toml
[dependencies]
reconsole = "0.1"
```

```rust
use reconsole::Runtime;
use std::io::{self, Write};

fn main() -> io::Result<()> {
    let runtime = Runtime::open("my-editor")?;
    let builder = runtime.session("build");
    #[cfg(windows)]
    let session = builder.get_or_start("cmd.exe", &["/d", "/q"])?;
    #[cfg(target_os = "linux")]
    let session = builder.get_or_start("/bin/sh", &[])?;
    let mut tty = session.attach_sized(100, 30)?;
    tty.write_all(b"echo hello\r")?;
    let mut buf = [0; 4096];
    let n = tty.read(&mut buf, 3000)?;
    io::stdout().write_all(&buf[..n])?;
    Ok(())
}
```

An interactive application should keep reading VT bytes, render them, and forward input and resize events. `get_or_start` starts only unregistered names. Inspect `runtime.sessions()` and `session.info()` for existing registrations. To reuse an exited name, call `forget()` after confirming `Status::Exited`. `terminate()` requests shutdown, not deletion.

## Deploy the host

Cargo builds the library, not the adjacent host. Install the host in a trusted directory **next to the application executable**. Keep that location, identity and namespace stable across upgrades. Do not put secrets in arguments: the registry records them and the working directory.

| SDK 0.1 | Local host | Capabilities |
| --- | --- | --- |
| Windows x64 / ARM64 MSVC | Persistent `OpenConsole.exe`, local v1 | Live VT, native screen snapshot, optional bounded history |
| Linux (experimental) | `reconsole-pty` from `reconsole-tty-unix` 0.1 | Live PTY and reattachment; no screen snapshot or scrollback |

Use the Windows `reconsole-tty-windows-{x64,arm64}.zip` from [ReConsole Releases](https://github.com/rede97/ReConsole/releases). The persistent host from [openconsole-rs v0.1.0](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0) is also compatible. The standard headless ConPTY host is not. Never replace a system executable. On Linux see [host installation](https://docs.rs/reconsole-tty-unix).

Namespaces group sessions; they are not a sandbox. Windows hosts require the same logon and integrity level. Reattachment is not recovery after host exit, logout or a system reboot.

[API](https://docs.rs/reconsole) · [Repository](https://github.com/rede97/ReConsole) · Rust 1.89+ · MIT OR Apache-2.0
