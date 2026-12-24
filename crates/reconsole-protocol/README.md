# reconsole-protocol

Rust codecs for the **ReConsole service v1** protocol used by local and SSH clients. This crate does not run a service, implement SSH or open a listener. The [local terminal host protocol](https://docs.rs/reconsole-tty) is a different interface.

[Workspace guide](https://github.com/rede97/ReConsole/tree/main/crates) · This crate has no internal dependencies. The service, launcher and optional Windows device support use it. A client can decode watch events without linking the terminal SDK.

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

Each frame starts with a little-endian `u32` length. Ordinary requests are limited to 64 KiB and replies to 16 MiB. After `run`, `attach` or `open`, output is raw VT. Client input remains framed: decode it with `Input::decode`. An empty input frame detaches; an empty watch frame is a heartbeat.

CLI names and service v1 operations differ. `run -d --name work -- cmd.exe` uses the existing `start` request, which creates a registration and returns session info. `run -it` sends `{"op":"run","name":"work","command":["cmd.exe"],"history":"0"}` and enters the `attach` stream on success. It accepts optional `cwd`, `cols` and `rows`. CLI `start work` sends `{"op":"restart","name":"work"}` to relaunch an exited registration without attaching. `{"op":"open","name":"work"}` relaunches only if exited, then follows the `attach` handshake. All operations that can launch a process require manage access.

`attach` and `detach` never start a process. Their error response includes `"code":"session_exited"` on confirmed exit; do not infer exit from a broken connection.

For remote use, authenticate the SSH host and account first. Use the fixed `reconsole bridge SERVICE` command (`reconsole.exe` on Windows) with no PTY. Sign the exact request bytes for each fresh challenge. An optional `device::WAKE` challenge uses `device::wake_scope` and never replaces the live manager challenge. Verification proves key possession; the server must separately check approval, revocation, role and session scope. The fingerprint is for display, not authorization.

## Directory picker

Only the local owner and approved **unscoped manage** devices may use `fs.*`. Use server-native absolute UTF-8 paths, not client-side canonicalization. No file contents or filesystem mutations are exposed. Symlinks, Windows reparse points, UNC paths and parent traversal are rejected.

| Request | `ok` payload |
| --- | --- |
| `{"op":"fs.roots"}` | `{"path":"","entries":[{"name":"/","path":"/","type":"directory"}]}` on Linux; accessible local drive roots on Windows |
| `{"op":"fs.home"}` | `{"path":"/home/alice"}` |
| `{"op":"fs.list","path":"/srv","limit":1}` | `{"path":"/srv","entries":[{"name":"app","path":"/srv/app","type":"directory"}],"next":"app"}` |
| `{"op":"fs.stat","path":"/srv/app"}` | `{"path":"/srv/app","type":"directory"}` |

`limit` defaults to 200 (1–500). Entries are sorted by UTF-8 name. For each subsequent page, send the preceding `next` as `after` on the same path until `next` is null. Pages are not a filesystem snapshot. Pass a selected entry's `path` unchanged as `cwd` in `start` or `run`; creation can still fail if permissions or contents change.

## Watch

Send `{"op":"watch"}` or `{"op":"watch","name":"work"}` over an authenticated service connection. A scoped device must supply its authorized name. After the `{"ok":true}` response, consume frames on a worker thread. This never attaches or forwards terminal bytes.

```rust
use reconsole_protocol::watch::{read_event, State};
use std::io::{self, Read};

fn subscribe(stream: &mut impl Read) -> io::Result<()> {
    let mut state = State::default();
    loop {
        let rows = state.apply(read_event(stream)?)?;
        for (name, row) in rows {
            println!("{name}: {}", row["status"]);
        }
    }
}
```

For `reconsole watch` subprocess output, pass each parsed JSON line to `State::apply` instead. `initial` replaces all rows; `change` replaces complete rows by name and drops removed names. Live rows include `host.pid`, `host.cols`, `host.rows` and optional `host.telemetry` (activity, command and VT counters). Missing telemetry means unknown, not idle. Discard state on EOF, revocation or malformed input and start a new subscription on reconnect. The stream samples current state, not a lossless event history.

[API](https://docs.rs/reconsole-protocol) · [Protocol details](https://github.com/rede97/ReConsole/blob/main/docs/architecture.md) · Rust 1.89+ · MIT OR Apache-2.0
