# reconsole-tty

Platform-neutral Rust interfaces and codecs for the **local terminal host protocol v1**. Use [reconsole](https://docs.rs/reconsole) to manage sessions in an application. Use this crate when building a terminal adapter or a compatible host.

[Workspace guide](https://github.com/rede97/ReConsole/tree/main/crates) · This crate has no internal dependencies. The SDK and both native hosts use it. Service clients use `reconsole-protocol` instead.

`SessionBackend` exposes native operations and returns typed `HostInfo` and `Snapshot` values. `Terminal` provides wire reads, input, resize and optional scrollback paging. The application owns registration and lifecycle policy. This crate does not create processes, open endpoints or emulate a screen.

## Add the dependency

For the [crates.io release](https://crates.io/crates/reconsole-tty), run:

```sh
cargo add reconsole-tty
```

The control message example below also uses `serde_json` (`cargo add serde_json`).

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

The Windows and Unix implementations live in the separate [hosts workspace](https://github.com/rede97/ReConsole/tree/main/hosts). The SDK contains their clients. The optional `unix` feature exposes Linux and macOS address, peer-credential and I/O deadline helpers without building a PTY host.

## Channel contract

1. Verify the OS identity and kernel-reported PIDs of both peers on every channel. In key mode, authenticate **every** connection with `authenticate_client` or `authenticate_server` within a total 1,500 ms proof deadline. `read_reply` requires key-mode identity. Only an explicitly selected, OS-verified user-scope connection may omit the proof and use `read_user_reply`. Never retry an authentication failure in another mode.
2. Send one UTF-8 JSON-RPC request and response per `ctl` connection. The maximum line length is 4,096 bytes including LF.
3. After a reservation, the same client process connects to the same host PID within five seconds on `vt`, `snap` or `hist`. Exports use little-endian `u32` lengths, chunks up to 32 KiB and a required zero-length terminator.

The proof authenticates possession of the local key, not subsequent traffic. Never expose this protocol on a network. The [service protocol](https://docs.rs/reconsole-protocol) uses different framing and credentials.

### Session metadata and conditional shutdown

On a Windows host built with title support, `session.info` includes `title` when the native console title is nonempty. This is application-controlled text, including while detached. The host removes control characters and limits it to 512 Unicode scalar values to fit the control line. An absent title does not identify the program. The Windows SDK adds `started_at_ms` from the verified OS process handle, not from a clock running in a client.

To stop a selected host conditionally, verify its expected PID on the control connection, then request `session.terminate_if` with exactly `{"attached":false}` or `{"attached":true}`. The host accepts shutdown only if the seat state matches and no attachment is pending. Success returns `true`; an attachment conflict returns `-32001`. An older host rejects the unknown method. Do not retry with `session.terminate`, which has no parameters or seat guard.

### Windows serial extension

A key-authenticated serial host additionally returns `serial` in `session.info`, containing the current `serial::Settings`. Use `session.configure_serial` with the complete settings object as `params` and the same port. A successful reply is `true`; an unsupported host returns `-32601`, invalid settings `-32602`, and an unsuccessful driver change `-32006`. This is a control operation, never terminal input. Ordinary hosts do not advertise `serial`.

`mode` may be `"Terminal"`, `"Log"`, `"At"` or a complete text-mode object, e.g. `{"input":"Line","enter":"Cr","newline":"CrInLf","vt":false}`. Legacy objects with `vt:true` are read and reported as `"Terminal"`. In VT mode input, Enter and output belong to the native terminal; there is no text conversion or local echo. A mode-only update does not touch the physical link. The interactive stream, snapshot and history contracts are unchanged.

## Viewer output

`SessionBackend::attach` stays raw in both directions. `attach_view` returns a stream and its `Capabilities`. At the wire level request `session.attach` with `{"cols":100,"rows":30,"scrollback":1,"activity":1}`. The grid and each extension are independently optional. Pass the verified result to `Capabilities::negotiate`. An old host may confirm neither extension, and a host without history may confirm only `activity: 1`. Never infer framing from VT contents.

Use one `OutputDecoder::new(&caps)` per attachment. Feed every read into `feed`, preserve callback order and call `finish` at EOF, not on a timeout. Stop on malformed data. Input always stays raw. Without extensions, output is also raw. Otherwise each little-endian `u32` introduces one record:

- `1..=16777216`: that many VT bytes. `Output::Bytes` borrows the input, so a record or UTF-8 character can span callbacks. Only these bytes go to the terminal parser.
- `0`, only with `scrollback: {"version":1,"session_id":"…"}`: four little-endian `u64` values, `sequence`, `generation`, `oldest_line_id` and `next_line_id`. `Output::Commit` marks history consistent with the preceding display update. Repeated sequences are valid.
- `0xffffffff`, only with activity: four bytes `kind`, `value`, `initial`, `0`. `Output::Activity` carries a display hint, **not** trusted command state. The initial hint restores the current state; it does not announce a new completion.

## Paging above the live main screen

Call `Terminal::history_page(mark.generation, mark.next, rows)` using a live commit. For wire adapters, reserve `session.history` with `{"format":"lines","session_id":"0123456789abcdef0123456789abcdef","generation":0,"before":580,"rows":128}` and pass those same arguments to `read_page` on `hist`. Use the exact negotiated 32-digit hex ID. It protects against name reuse, not impersonation. No `limit` is accepted. The JSON cap is 4 MiB.

Request 1–128 rows at a time. `HistoryPage` returns them oldest first. The host may shorten the page to fit its 128 KiB text and expanded-style budget; one larger row may stand alone. `before` is exclusive: request the previous page using the first returned line ID. Text is not a VT replay. A `StyleRun` starts at a UTF-8 byte offset, not a column, and ends at the next change or line end.

A download can race new output. Its boundary describes the download, **not** the current display. A stale cursor or generation returns an empty page with the host's current boundary. Ignore stale results, discard cached lines outside the live `first..next` range after a clear or eviction, and show a gap rather than joining generations. Without negotiated scrollback, paging returns `Unsupported`.

[API](https://docs.rs/reconsole-tty) · [Local host protocol v1](https://github.com/rede97/ReConsole/blob/main/docs/architecture.md#公共本机终端协议-v1) · Rust 1.89+ · MIT OR Apache-2.0
