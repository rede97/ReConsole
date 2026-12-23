# reconsole-platform-windows

Windows support for [ReConsole](https://github.com/rede97/ReConsole). This is a low-level library, not a terminal, service installer or remote transport. Application developers normally depend on [reconsole](https://docs.rs/reconsole).

[Workspace guide](https://github.com/rede97/ReConsole/tree/main/crates) · This crate depends on `reconsole-tty` for the host protocol. Only the `service` feature adds `reconsole-protocol`; the SDK and Windows host do not require that feature.

- `ipc` checks Windows access tokens and executable identity, and provides local overlapped named pipes. A connection from another logon is not an owner request.
- `host` resolves Windows v1 session names and accepts local terminal connections. A key-protected session authenticates every channel separately.
- `account` resolves the user's profile, per-instance policy and manager lease. Account settings may cross logons; host capabilities may not.
- `credential` creates private host key files. Use a trusted local parent directory and the same context when reopening them. The SSH logon protection mode requires the original logon to survive.
- The optional `service` feature enables `device` and the [service protocol](https://docs.rs/reconsole-protocol) for user-DPAPI device keys. Do not substitute a host capability for a device identity.

The supported targets are Windows x64 and ARM64 MSVC. Use the [ReConsole SDK](https://docs.rs/reconsole) for host operations. The `host` module supplies authenticated server endpoints for the separate `reconsole-tty-windows` executable. These APIs do not provide isolation from malicious code running as the same Windows account.

[API](https://docs.rs/reconsole-platform-windows) · Rust 1.89+ · MIT OR Apache-2.0
