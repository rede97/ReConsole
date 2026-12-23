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
    #[cfg(unix)]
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

## Rendering and scrollback

Use `session.attach_view(cols, rows)` instead of `attach_sized` to request host scrollback and activity events. This still acquires only one interactive seat. Keep one `view.decoder()` per connection. Feed it every nonempty `view.read_chunk()` result in order, across timeouts, and call `finish()` at EOF. The chunks are **not** necessarily raw terminal output.

- `Output::Bytes` is the only input to a VT renderer. A record may span multiple reads.
- `Output::Commit(mark)` establishes the boundary between scrollback and the current viewport. Fetch older rows on demand with `view.history_page(mark.generation, mark.next, 128)`. Use the first line ID as the next exclusive cursor. Discard stale replies after a generation change. Style offsets are UTF-8 byte positions, not columns.
- `Output::Activity(state, initial)` is a display hint. Restoring a state on attach (`initial == true`) is not a new completion notification.

The decoder also handles unframed hosts. Do not infer capabilities from VT bytes. `attach` and `attach_sized` still request only raw VT. See the [View example](https://docs.rs/reconsole/latest/reconsole/struct.View.html).

On Windows, `reconsole::windows::DirectSession` can open unregistered sessions without storing commands or creating a registry. Select `DirectAuth::KeyFile` for protected sessions. `DirectAuth::User` explicitly requests OS-only authentication; it is **not** a fallback for missing keys. Normal applications use `DirectHost::Adjacent`.

## Deploy the host

Cargo builds the library, not the adjacent host. Install the host in a trusted directory **next to the application executable**. Keep that location, identity and namespace stable across upgrades. Do not put secrets in arguments: the registry records them and the working directory.

| SDK 0.1 | Local host | Capabilities |
| --- | --- | --- |
| Windows x64 / ARM64 MSVC | Persistent `OpenConsole.exe`, local v1 | Live VT and native screen snapshot. Paged history and activity require negotiated extensions. |
| Linux and macOS (experimental) | `reconsole-pty` from `reconsole-tty-unix` 0.1 | Live PTY and reattachment; no screen snapshot or scrollback |

Choose `reconsole-tty-windows-{x64,arm64}.zip` or `reconsole-tty-unix-{linux,macos}-{x64,arm64}.tar.gz` from [ReConsole Releases](https://github.com/rede97/ReConsole/releases). For source builds see the [Windows](https://github.com/rede97/ReConsole/tree/main/hosts/reconsole-tty-windows) and [Unix](https://github.com/rede97/ReConsole/tree/main/hosts/reconsole-tty-unix) hosts. These names denote executables, not SDK dependencies. The persistent host from [openconsole-rs v0.1.0](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0) is also compatible. The standard headless ConPTY host is not. Never replace a system executable.

Linux releases target glibc 2.17 (CentOS 7 user space). To keep that baseline, link your final application and its native dependencies for the same target, e.g. `cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.17` or `aarch64-unknown-linux-gnu.2.17`. The SDK alone cannot set your executable's minimum glibc version.

The original v0.1.0 host does not advertise paged history or activity. Build the current persistent extension to use those features. An enabled history budget alone does not imply that paging is available.

Namespaces group sessions; they are not a sandbox. Windows hosts require the same logon and integrity level. Reattachment is not recovery after host exit, logout or a system reboot.

[API](https://docs.rs/reconsole) · [Repository](https://github.com/rede97/ReConsole) · Rust 1.89+ · MIT OR Apache-2.0
