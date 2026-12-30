# reconsole-tty-windows

This package builds **`OpenConsole.exe`**, the Windows implementation of [ReConsole terminal protocol v1](../../crates/reconsole-tty/README.md). The library entry point `reconsole_tty_windows::run()` also supports the combined ConView host. The original persistent host and its integration tests came from `openconsole-rs` revision `d263d41715870a11d7cd945715422ffcc94cd548`.

The executable owns a single native console. `--persistent NAME` enables local reattachment, authenticated pipes, snapshots and optional bounded scrollback. Its standard `--headless` mode does not enable persistence. Do not replace Windows system files. The separate `openconsole-rs` **standard** binary does not have a persistent mode.

Scrollback contains only rows scrolled off the main screen. `direct history --format json` exports chronological `lines` with text, wrap flags and styles, plus retention counters and the current line boundary. It no longer returns segments of screen snapshots, deltas or resizes. Use `direct snapshot` for a one-time screen read. Building this host requires the current Core SDK with the line-only `History::commit` callback.

A burst of terminal output can briefly outrun a viewer. The Windows host bounds live output to 2 MiB including in-flight bytes and returns capacity as the pipe drains. If the viewer stops making progress, the host can disconnect it without terminating the shell. `session.info` includes cumulative `telemetry.vt` counters for queue waits (`pressure_waits`), prolonged stalls (`stall_disconnects`) and pipe write timeouts (`write_timeouts`). A wait alone does not mean output was lost.

## Build

Most applications need only the [reconsole SDK](../../crates/reconsole/README.md) and the persistent `OpenConsole.exe` with its Microsoft license from the matching Windows installation. Cargo never builds this host for SDK users. To build it separately, export a trusted precompiled Core SDK with `bash tools/export-core.sh` in the external openconsole-rs project. Use the exact same Rust compiler, target and MSVC toolset. No Microsoft Terminal checkout is needed in ReConsole.

From the ReConsole root in Git Bash:

```sh
export OPENCONSOLE_CORE_CONFIG="$(cygpath -am ../openconsole-rs/target/core-sdk/core.toml)"
bash packaging/windows/host.sh x64
cargo build --release --locked -p reconsole-service
cp target/release/reconsole.exe hosts/target/release/
cargo --config "$OPENCONSOLE_CORE_CONFIG" test --release --locked --manifest-path hosts/Cargo.toml -p reconsole-tty-windows
```

Use `arm64` with the native ARM64 toolchain. The local host ZIP includes the Microsoft Terminal license. Windows releases contain the installer and complete portable ZIP, not a separate host archive. The Core SDK is a compiler-specific build input, not an application runtime dependency.

## Serial deployment

Deploy the same release `OpenConsole.exe` for shells and `Runtime::launch_serial`. The serial client is built into that image; no `terraterm-serial.exe`, service or external driver library is needed. SDK launches use a detached host, with a native console for the client. Keep the previous compatible host available for existing sessions during upgrades; older hosts cannot launch or reconfigure serial sessions.

From the ReConsole root, exercise native serial reconnect and replay with an unused COM65535 (no serial hardware needed):

```sh
RECONSOLE_TEST_HOST="$PWD/hosts/target/release/OpenConsole.exe" cargo test --release --locked -p reconsole --test serial -- --ignored
```

## Run

Place the SDK client and host in the same trusted directory. From that directory use `reconsole direct start shell --history 1MiB --key-file shell.rckey -- cmd.exe /d /q`, then `reconsole direct attach shell --key-file shell.rckey`. `Ctrl+]` detaches. `reconsole direct kill shell --key-file shell.rckey` terminates the hosted console. Direct sessions do not create service registrations.
