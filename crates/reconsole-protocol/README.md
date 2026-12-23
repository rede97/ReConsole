# reconsole-protocol

Rust codecs for the **ReConsole service v1** protocol used by local and SSH clients. This crate does not run a service, implement SSH or open a listener. The [local terminal host protocol](https://docs.rs/reconsole-tty) is a different interface.

```rust
use reconsole_protocol::{read_frame, write_frame, MAX_REQUEST};

fn main() -> std::io::Result<()> {
    let mut wire = Vec::new();
    write_frame(&mut wire, br#"{"op":"list"}"#)?;
    let request = read_frame(&mut &wire[..], MAX_REQUEST)?;
    assert_eq!(request, br#"{"op":"list"}"#);
    Ok(())
}
```

Each frame starts with a little-endian `u32` length. Ordinary requests are limited to 64 KiB and replies to 16 MiB. After attach, output is raw VT. Client input remains framed: decode it with `Input::decode`. An empty input frame detaches; an empty watch frame is a heartbeat.

For remote use, authenticate the SSH host and account first. Use the fixed `reconsole.exe bridge SERVICE` command with no PTY. Sign the exact request bytes for each fresh challenge. An optional `device::WAKE` challenge uses `device::wake_scope` and never replaces the live manager challenge. Verification proves key possession; the server must separately check approval, revocation, role and session scope. The fingerprint is for display, not authorization.

[API](https://docs.rs/reconsole-protocol) · [Protocol details](https://github.com/rede97/ReConsole/blob/main/docs/architecture.md) · Rust 1.89+ · MIT OR Apache-2.0
