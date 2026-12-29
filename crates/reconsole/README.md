# reconsole

Embed a persistent terminal in a Rust application without running a management service. A separate native host owns each session. Closing the editor drops the interactive stream; reopening the same namespace can reconnect to the original process.

[Workspace guide](https://github.com/rede97/ReConsole/tree/main/crates) · The SDK uses `reconsole-tty` on every target, enabling its `unix` feature on Linux and macOS. On Windows it also uses `reconsole-platform-windows`. Neither the service nor the host is linked into your application.

## Add the dependency

For the [crates.io release](https://crates.io/crates/reconsole), run this in your application directory:

```sh
cargo add reconsole
```

To track development on GitHub instead, use `cargo add reconsole --git https://github.com/rede97/ReConsole.git`.

Cargo adds the library only. [Deploy the matching native host](#deploy-the-host) beside your executable before running the example.

## Independent instances and recent launches

Use `runtime.launch().cwd(dir).start(program, args)?` for an ordinary tab. Every successful call creates a distinct live session, even for the same launch. Use its generated `session.name()` to attach again after disconnecting. Once the host is confirmed gone, the runtime collects the registration and credential automatically. If the last SDK client or service stopped first, the next runtime opening that namespace resumes cleanup. `Unavailable` is not an exit.

`runtime.recent()?` returns up to 100 `LaunchInfo` entries (8 MiB total), newest first. Identity is the initial absolute `cwd` and the full program/argument vector. The latest scrollback budget and timestamp are metadata. `runtime.replay(&entry.id)?` starts a **new** instance; it cannot take over a running process. `runtime.forget_recent(&entry.id)?` and `runtime.clear_recent()?` remove only launch history. Do not treat a cached list index as an ID.

Both generated and explicitly named launches are remembered by default. Use `.remember(false)` to opt out, including on future restarts of that named registration. This does not suppress live registration metadata. Do not put secrets in arguments. No environment, host credentials or terminal output is saved in this list.

## Shared launch profiles

Use `runtime.profiles()?` to read the same per-account, per-namespace templates as `reconsole profile`. A `reconsole::Profile` contains `name` and `command: Vec<String>` only. `runtime.create_profile(&profile)?` never overwrites a case-insensitive alias. Use `runtime.update_profile(&old, &new)?` for edits or renames and `runtime.remove_profile(&old)?` for deletion. Pass the exact previous value; a concurrent modification is a conflict, not permission to overwrite it. Names are 1–64 characters with no controls or surrounding whitespace.

For a shell, supply the program and exact arguments as `command` and call `runtime.launch_profile("Work", Some(directory), history_bytes)?` with an absolute directory, or `None` for the caller's current directory. For Windows serial, set `command` using `serial::profile_command(&settings)?` and pass `Some(std::path::Path::new("COM5"))` when launching. The template does not store a port. `serial::from_command` decodes the template with `COM1` as a placeholder, not a selected device.

Each launch is an independent generated session. The recent list stores the expanded launch, never the alias. Different aliases launching identical settings share one entry. Editing or deleting a template does not change existing sessions or replay. Never save credentials in program arguments.

## Windows serial sessions

With a matching persistent `OpenConsole.exe`, `reconsole::serial::ports()?` lists COM names without opening them. Start a serial tab with `runtime.launch_serial(&settings, history_bytes)?`, then use the same `attach`, `attach_view`, `detach` and `terminate` methods as for a shell. No auxiliary executable is required. A missing or busy port is reported on the console and retried every two seconds. Only terminate the session when you want to release the port.

`session.serial_settings()?` reads live settings even after reconnecting. Change fields on that value and call `session.configure_serial(&settings)?`. The port is fixed. `Flow::Software` uses XON/XOFF and `Flow::Hardware` uses driver-managed RTS/CTS. Configuration is authenticated independently of keyboard input. Older hosts and ordinary shells return `Unsupported`.

`reconsole::serial::Mode::TERM` gives VT control of both directions. Literal CR, LF (Ctrl+J), CRLF and escape sequences stay distinct. There is no local echo, line editing or newline conversion. The native console interprets device output once and retains its normal snapshots, history and reattachment. Any mode with `vt: true`, including a legacy custom mode, resolves to `Mode::TERM`; the other fields are ignored.

Set `vt: false` for plain text and independent control of input, Enter and output newlines. Changing the mode does not reconfigure the UART or toggle modem lines. Switching modes discards a partially edited local line.

| Preset | `input` | `enter` | `newline` | `vt` |
| --- | --- | --- | --- | --- |
| `Mode::TERM` | VT | VT | VT | `true` |
| `Mode::LOG` | `Direct` | `Cr` | `CrInLf` | `false` |
| `Mode::AT` | `Line` | `CrLf` | `CrInLf` | `false` |

In plain text, `Input::Direct` forwards keys including Ctrl+A. `Echo` also displays the original input locally. `Line` edits and echoes locally before submission. `Enter::{Cr,Lf,CrLf}` selects the device terminator for Enter and pasted line breaks. Output is independent: `Newline::Keep` preserves endings, `CrInLf` adds CR before bare LF, `LfInCr` adds LF after **every** CR, `CrLf`/`Lf`/`Cr` normalize each ending, and `Strip` removes all CR and LF. Plain text suppresses device controls except tabs and line breaks.

```rust,no_run
use reconsole::serial::{Enter, Input, Mode, Newline};
fn configure(session: &reconsole::Session) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut settings = session.serial_settings()?;
        settings.mode = Mode {
            input: Input::Echo,
            enter: Enter::Lf,
            newline: Newline::CrInLf,
            vt: false,
        };
        session.configure_serial(&settings)?;
    }
    Ok(())
}
```

Use `serial::from_command(&entry.command)` to recognize a serial recipe. Serial history is keyed by canonical COM name and the complete **initial** settings, not the working directory or live changes. `runtime.replay(&entry.id)?` always starts a new instance. Valid older `terraterm-serial.exe` recipes reopen in the native host without executing the old helper path.

## Open a terminal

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

An interactive application should keep reading VT bytes, render them, and forward input and resize events. `get_or_start` starts only unregistered names. Inspect `runtime.sessions()` and `session.info()` for existing registrations. `terminate()` requests shutdown; only named registrations survive confirmed exit. Existing registrations created before launch history support stay named by default and are not imported into the recent list.

Applications that previously generated their own instance names can opt into `Runtime::open_with_legacy_instances(namespace, predicate)`. Match only the exact legacy naming scheme. The runtime rechecks host exit under the registry lock before removing a matching old record and its credential. Explicit lifecycle flags always take precedence.

For a known registration, `runtime.get("build")?.open()?` connects to the running host or, after a confirmed exit, launches a new process and connects. `open_sized(cols, rows)` and `open_view(cols, rows)` apply the same policy to sized terminals and display views. They never steal an occupied seat. Use `restart()` to relaunch in the background without attaching; it refuses to stop a live program.

Restart replays the saved program, arguments, original working directory and history budget (zero for older registrations), not shell state or previous scrollback. Only replay commands you intend to execute again. `attach()` and `detach()` never relaunch; `reconsole::is_session_exited(&error)` distinguishes a confirmed exit from a connection or credential failure. Use `forget()` after exit to discard the settings and free the name.

For an action on a selected live row, pass its nonzero `host.pid` to `session.snapshot_for(pid)`, `session.attach_for(pid, Some((cols, rows)))` (or `None` to preserve the size), or `session.attach_view_for(pid, cols, rows)`. These check the host on the connection itself. A different PID returns `AlreadyExists` before reading the screen, taking the seat or resizing. Refresh the selection rather than retrying by name. The PID is not a credential or a permanent identifier.

After confirmation, `session.terminate_for(pid)` applies the same PID check to shutdown. Prefer `session.terminate_if(pid, host.attached)` to also require the seat state the user confirmed. If the seat changed or an attach is pending the host returns `ResourceBusy`. Older hosts do not support the seat guard. Do not downgrade a guarded request on failure.

`runtime.sessions()` and `session.info()` expose live metadata through `host.extra`. On Windows, `started_at_ms` is the verified host's creation time in Unix milliseconds, and `title` is the current native console title when supported. Treat it as untrusted display text. `profile` is an optional alias inferred from a unique current launch template matching the saved arguments (ignoring the COM port); renamed or deleted profiles may change it. `SessionInfo::cwd` is the launch directory, not a live shell path.

## Rendering and scrollback

`runtime.history_rows()?` reads the per-account, per-namespace row limit (default 10,000). `runtime.set_history_rows(1000, Some(previous))?` updates it only if unchanged; pass `None` to overwrite. New launches, including profile launches and recent replay, inherit it. Zero disables host scrollback. The default 16 MiB guard can evict older rows sooner; `.history(bytes)` overrides it on an individual launch. Resizing does not invalidate stored rows. No ongoing snapshots or screen deltas are retained.

Use `session.attach_view(cols, rows)` instead of `attach_sized` to request host scrollback and activity events. This still acquires only one interactive seat. Keep one `view.decoder()` per connection. Feed it every nonempty `view.read_chunk()` result in order, across timeouts, and call `finish()` at EOF. The chunks are **not** necessarily raw terminal output.

- `Output::Bytes` is the only input to a VT renderer. A record may span multiple reads.
- `Output::Commit(mark)` establishes the boundary between scrollback and the current viewport. Fetch older rows on demand with `view.history_page(mark.generation, mark.next, 128)`. Use the first line ID as the next exclusive cursor. Discard stale replies after a generation change. Style offsets are UTF-8 byte positions, not columns.
- `Output::Activity(state, initial)` is a display hint. Restoring a state on attach (`initial == true`) is not a new completion notification.

The decoder also handles unframed hosts. Do not infer capabilities from VT bytes. `attach` and `attach_sized` still request only raw VT. See the [View example](https://docs.rs/reconsole/latest/reconsole/struct.View.html).

On Windows, `reconsole::windows::DirectSession` can open unregistered sessions without storing commands or creating a registry. Select `DirectAuth::KeyFile` for protected sessions. `DirectAuth::User` explicitly requests OS-only authentication; it is **not** a fallback for missing keys. Normal applications use `DirectHost::Adjacent`.

## Deploy the host

Cargo builds the library, not the adjacent host. Install the host in a trusted directory **next to the application executable**. Keep that location, identity and namespace stable across upgrades. Do not put secrets in arguments: the registry records them and the working directory.

On Windows, two installations can share a single trusted host directory. Pass `reconsole::windows::WindowsBackend::with_host_directory(namespace, directory)?` to `Runtime::from_backend` with the absolute local installation directory containing the service's `OpenConsole.exe`. It replaces the adjacent location for both launch and verification. Never derive this path from a session, a remote client or a PATH search. Host account, logon, integrity and key checks still apply.

| Platform | Local host | Capabilities |
| --- | --- | --- |
| Windows x64 / ARM64 MSVC | Persistent `OpenConsole.exe`, local v1 | Live VT and native screen snapshot. Paged history and activity require negotiated extensions. |
| Linux and macOS (experimental) | `reconsole-pty` from `reconsole-tty-unix` | Live PTY, visible page restoration and negotiated paged history; no standalone snapshot |

Build the [Windows](https://github.com/rede97/ReConsole/tree/main/hosts/reconsole-tty-windows) or [Unix](https://github.com/rede97/ReConsole/tree/main/hosts/reconsole-tty-unix) host, or extract it from [GitHub Releases](https://github.com/rede97/ReConsole/releases): `reconsole-windows-{x64,arm64}.zip`, `reconsole-linux-{x64,arm64}.tar.xz` or `reconsole-tty-unix-macos-{x64,arm64}.tar.gz`. The Linux installer and service are optional for SDK applications. On Windows deploy `OpenConsole.exe` with `LICENSE-Microsoft-Terminal`. The older persistent v0.1.0 host is also compatible. The standard headless ConPTY host is not. Never replace a system executable.

Linux releases target glibc 2.17 (CentOS 7 user space). To keep that baseline, link your final application and its native dependencies for the same target, e.g. `cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.17` or `aarch64-unknown-linux-gnu.2.17`. The SDK alone cannot set your executable's minimum glibc version.

The original v0.1.0 host does not advertise paged history or activity. Build the current persistent extension to use those features. An enabled history budget alone does not imply that paging is available.

Namespaces group sessions; they are not a sandbox. Windows hosts require the same logon and integrity level. Reattachment is not recovery after host exit, logout or a system reboot.

## Host status

`Runtime::session_counts()` returns the live `(attached, detached)` counts for a local namespace without reading commands or taking a terminal seat. For a remote status page, use `reconsole::status` on a dedicated, authenticated SSH bridge. Negotiate `status`, send `status::request()` and verify the ACK before `status::read_event(&mut stream)` (or `status::parse(&body)` with your own framing). Drop the bridge when the page closes. This is separate from session `watch`. See the [wire format and units](../reconsole-protocol/README.md#on-demand-host-status).

[API](https://docs.rs/reconsole) · [Repository](https://github.com/rede97/ReConsole) · Rust 1.89+ · MIT OR Apache-2.0
