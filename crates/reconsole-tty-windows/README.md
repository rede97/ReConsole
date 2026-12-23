# reconsole-tty-windows

Windows implementation of [reconsole-tty](https://docs.rs/reconsole-tty) for a persistent OpenConsole v1 host. Most applications should use [reconsole](https://docs.rs/reconsole), which selects this backend automatically on Windows.

## Deployment

For Windows x64 or ARM64 MSVC, extract the matching `reconsole-tty-windows-{x64,arm64}.zip` from [ReConsole Releases](https://github.com/rede97/ReConsole/releases). Place `OpenConsole.exe` in the same trusted directory as your executable. Retain the bundled Microsoft license. Do not replace Windows system files.

The 0.1 adapter works with the persistent host in [openconsole-rs v0.1.0](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0). A standard headless `OpenConsole.exe` with no `--persistent` support is not interchangeable. This backend does not download a binary, build Microsoft Terminal, or fall back to system ConPTY.

`WindowsBackend` checks the host image, user, logon, integrity level and pipe peer PID. Every channel uses a per-session credential. A dropped `WindowsTerminal` releases the interactive seat but does not shut down the shell. Keep the original installation path and Windows logon to reconnect. Activity metadata is optional; its absence is not an idle signal.

[API](https://docs.rs/reconsole-tty-windows) · Rust 1.89+ · MIT OR Apache-2.0
