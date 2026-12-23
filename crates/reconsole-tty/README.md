# reconsole-tty

Platform-neutral Rust interfaces and codecs for the **local terminal host protocol v1**. Use [reconsole](https://docs.rs/reconsole) to manage sessions in an application. Use this crate when building a terminal adapter or a compatible host.

`SessionBackend` exposes native operations and returns typed `HostInfo` and `Snapshot` values. `Terminal` provides raw VT reads, input and resize. The application owns registration and lifecycle policy. This crate does not create processes, open endpoints or emulate a screen.

```rust
use reconsole_tty::{read_request, write_request};
use serde_json::json;

fn main() -> std::io::Result<()> {
    let mut wire = Vec::new();
    write_request(&mut wire, "session.resize", &json!({"cols": 100, "rows": 30}))?;
    let request = read_request(&mut &wire[..])?;
    assert_eq!(request["params"]["cols"], 100);
    Ok(())
}
```

## Channel contract

1. Verify the OS identity and kernel-reported PIDs of both peers. Set a total 1,500 ms proof deadline and authenticate **every** connection with `authenticate_client` or `authenticate_server`.
2. Send one UTF-8 JSON-RPC request and response per `ctl` connection. The maximum line length is 4,096 bytes including LF.
3. After a reservation, the same client connects to the same host on `vt` (raw duplex bytes), `snap` or `hist` (bounded chunks with a zero-length terminator). Reject unsupported capabilities rather than emulating screen state from the output stream.

The proof authenticates possession of the local key, not subsequent traffic. Never expose this protocol on a network. The [service protocol](https://docs.rs/reconsole-protocol) uses different framing and credentials.

[API](https://docs.rs/reconsole-tty) · [Windows v1 reference](https://github.com/rede97/openconsole-rs/blob/v0.1.0/docs/architecture.md) · Rust 1.89+ · MIT OR Apache-2.0
