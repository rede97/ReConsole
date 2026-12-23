# reconsole-tty-windows

Windows implementation of [reconsole-tty](https://docs.rs/reconsole-tty) for a persistent OpenConsole v1 host. Most applications should use [reconsole](https://docs.rs/reconsole), which selects this backend automatically on Windows.

## Deployment

For Windows x64 or ARM64 MSVC, extract the matching `reconsole-tty-windows-{x64,arm64}.zip` from [ReConsole Releases](https://github.com/rede97/ReConsole/releases). Place `OpenConsole.exe` in the same trusted directory as your executable. Retain the bundled Microsoft license. Do not replace Windows system files.

The 0.1 adapter works with the persistent host in [openconsole-rs v0.1.0](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0). A standard headless `OpenConsole.exe` with no `--persistent` support is not interchangeable. This backend does not download a binary, build Microsoft Terminal, or fall back to system ConPTY.

`WindowsBackend` checks the adjacent host image, user, logon, integrity level and pipe peer PID. Every managed channel uses a per-session credential. Dropping a `WindowsTerminal` releases the interactive seat but does not shut down the shell. Keep the original installation path and Windows logon to reconnect.

## Interactive views

`SessionBackend::attach` always returns raw VT. `attach_view` additionally requests history boundaries and activity hints. Pass its returned capabilities to `reconsole_tty::OutputDecoder` even on older hosts: the decoder passes through raw VT if the host accepts neither extension. Input remains raw. The absence of activity hints does not indicate an idle program.

When scrollback was negotiated, use `Terminal::history_page` with a committed generation and exclusive line cursor from the decoder. Read up to 128 rows at a time on a separate channel bound to that host. A downloaded page does not advance the live stream's commit boundary.

## Unregistered Windows sessions

`DirectSession` starts or attaches to a persistent host without registering the session. Choose `DirectHost::Adjacent` for a normal client. Only the combined `openconsole-cpui.exe` client can select `Embedded`: it starts its own image and can attach to that exact image or the adjacent persistent host.

- `DirectAuth::KeyFile` uses the host's DPAPI credential. Supply a **new** file in a trusted local directory for `start_view`, and the existing file for `attach_view`. Protect the file and keep it for reconnects.
- `DirectAuth::User` trusts other processes of the same Windows user, logon and integrity level without requiring a key. Choose it only when this trust is appropriate. A failed key check never falls back to user mode.

[API](https://docs.rs/reconsole-tty-windows) · Rust 1.89+ · MIT OR Apache-2.0
