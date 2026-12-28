# reconsole-protocol

Rust codecs for the **ReConsole service v1** protocol used by local and SSH clients. This crate does not run a service, implement SSH or open a listener. The [local terminal host protocol](https://docs.rs/reconsole-tty) is a different interface.

[Workspace guide](https://github.com/rede97/ReConsole/tree/main/crates) · This crate has no internal dependencies. The service and launcher use it. A client can decode watch events without linking the terminal SDK.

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

Each frame starts with a little-endian `u32` length. Ordinary requests are limited to 64 KiB and replies to 16 MiB. After `run`, `recent.run`, `profile.run`, `attach`, `attach_for` or `open` succeeds with `{"ok":true}`, output is raw VT. Client input remains framed: decode it with `Input::decode`. An empty input frame detaches; an empty `watch` or `observe` frame is a heartbeat.

## Launching sessions

CLI `run -d --name work -- cmd.exe` sends `{"op":"start","name":"work","command":["cmd.exe"],"history":"0"}` and gets session info. Use `"op":"run"` for `run -it` to enter the `attach` stream instead. `command` is the program followed by exact string arguments. `history` is a scrollback budget string (for example `"0"` or `"1MiB"`). Supply an existing absolute server directory as `cwd`; absent or null uses the service's working directory. Interactive requests can supply `cols` and `rows` together.

Omit `name` (do not send null) to create a fresh, independently addressable session on every launch. Its generated name is available in session info and `list`. The service removes the registration after confirmed exit. An explicit `name` creates a persistent registration and must be free. CLI `start work` sends `{"op":"restart","name":"work"}` to relaunch an exited registration without attaching. `{"op":"open","name":"work"}` relaunches only if exited, then follows the `attach` handshake.

`attach`, `attach_for` and `detach` never start a process. Their error response includes `"code":"session_exited"` on confirmed exit; do not infer exit from a broken connection.

When acting on a selected row, send `{"op":"attach_for","name":"work","pid":123}`. `pid` is required: the live **host** PID from `info`, `list` or `watch`, not the shell PID. It must be an integer in `1..=4294967295`. Optional `cols` and `rows` still travel together. Like `attach`, this rejects an occupied seat without detaching anyone. The service checks the host on the connection before attaching or resizing. A PID does not confer access or identify a process forever.

Use the distinct operation so older managers reject the request instead of ignoring an unknown field. Do not send a PID with the original name-only `attach`. Refresh the row after a mismatch; never fall back to `attach` or `open` on failure.

After explicit confirmation, send `{"op":"kill_for","name":"work","pid":123,"attached":false}` to stop the selected session. Both the nonzero host PID and the boolean seat state are required. Use `true` only when the user confirmed stopping an occupied session. The manager checks the PID on the authenticated host connection; the host checks the seat as it accepts shutdown. A pending attachment, a mismatch, or an older manager or host fails without stopping the session. On failure refresh the selection; **never** fall back to name-only `kill`. Success returns `{"ok":true}`; query again to confirm exit.

## SSH requests

Authenticate the SSH host and account first. Open `reconsole bridge SERVICE` without a PTY for each operation. Send one length-prefixed JSON request with an additional `client` object, for example:

```json
{"op":"watch","client":{"name":"laptop","app":"terraterm","platform":"windows"}}
```

Each of the three labels is 1–64 ASCII letters, digits, underscores or hyphens. Labels are for display, **not authentication**. There is no device challenge. The bridge alone sends `SSH_HELLO` on its local IPC connection, then forwards the request. A valid request starts a missing manager automatically. The manager checks the OS account and bridge marker independently. Upgrade the client, bridge and manager together. Do not retry a failed operation automatically.

Only the local owner can request `{"op":"clients"}`. Its `ok` array groups active SSH channels by `name`, `app` and `platform` with a `connections` count. The SSH-only `ssh.install_key` operation takes a `public_key` field with a single public key line and returns `{"ok":{"added":true,"fingerprint":"SHA256:…"}}`. An existing key reports `added:false`. Confirm the account and fingerprint before submitting. This grants SSH access to the whole account; never send a private key.

## Shared profiles

Omit the top-level session `name`. Each profile is `{"name":"Work","command":["tool","two words",""]}`. An alias is case-insensitive, 1–64 characters without controls or surrounding whitespace. Directory, device and history budget are selected at launch, not stored in the template. Do not store credentials. Each serialized profile may occupy up to 30 KiB; the catalog is limited to 8 MiB.

| Request | `ok` payload |
| --- | --- |
| `{"op":"profile.list"}` | Current profiles in creation order |
| `{"op":"profile.list","launcher":true}` | `{home, history, login, saved, discovered}` for an interactive launcher |
| `{"op":"profile.create","profile":{"name":"Work","command":["tool"]}}` | `true`; existing names conflict |
| `{"op":"profile.update","old":{"name":"Work","command":["tool"]},"profile":{"name":"Dev","command":["tool","-i"]}}` | `true`; `old` must match exactly |
| `{"op":"profile.remove","old":{"name":"Dev","command":["tool","-i"]}}` | `true`; rejects a stale snapshot |
| `{"op":"profile.start","alias":"Work","cwd":"/srv/app","history":"0"}` | New detached session info |
| `{"op":"profile.run","alias":"Board","port":"COM5","history":"1MiB","cols":100,"rows":30}` | `true`, then the `attach` stream |

`home` is the server account's absolute home. `history` is a boolean: when false, send a zero scrollback budget; this does not disable recent launches. `login` is a profile for the Linux account shell (system `/bin/sh` if unavailable), or null if none is usable. `saved` is the regular profile array. `discovered` lists other installed programs, omitting aliases already saved or used by the default shell. Detection does not start a process or write profiles. Use `profile.start` by alias for saved templates and `start` with the supplied `command` array for `login` and `discovered`. Older managers may return the plain array; use `fs.home` to get the initial directory.

For Windows serial, `command` is `["reconsole:serial-profile:v1","{\"baud\":115200,\"mode\":\"Terminal\",\"flow\":\"None\",\"bits\":8,\"parity\":\"None\",\"stops\":1}"]` (SDK `serial::profile_command`). Select the host COM port using `port` instead of `cwd`. For a shell, absent or null `cwd` uses the service's working directory. Launches expand the current template into the ordinary generated-session and recent-history flow. Changing or deleting a profile never changes old replay commands.

Serial `mode` is either a classic preset (`"Terminal"`, `"Log"`, `"At"`) or a custom text object such as `{"input":"Echo","enter":"Lf","newline":"CrInLf","vt":false}`. All four fields are required for custom modes. `input` accepts `Direct`, `Echo`, `Line`; `enter` accepts `Cr`, `Lf`, `CrLf`; `newline` accepts `Keep`, `CrInLf`, `LfInCr`, `CrLf`, `Lf`, `Cr`, `Strip`. The SDK encodes exact presets with the original strings. Legacy objects with `vt:true` always mean `"Terminal"`: VT owns both directions, so text options do not affect the session or create separate history entries.

## Recent launches

Successful new `start` and `run` requests, including named ones, are remembered per user and service. Pass the optional boolean `"remember":false` (CLI `--no-recent`) to skip this update. This does not hide live session metadata, disable named restart or change scrollback. Avoid secrets in arguments. Failed launches do not add entries, and upgrading does not import existing registrations.

Send no session `name` on these requests. An `id` is an opaque string of 1–64 ASCII letters, digits, hyphens or underscores, not a list position. Use the exact ID returned by `recent.list`.

| Request | `ok` payload |
| --- | --- |
| `{"op":"recent.list"}` | Newest first, e.g. `[{"id":"A_b-2","cwd":"/srv/app","command":["tool","two words",""],"history":1048576,"last_used_ms":1767225600000}]` |
| `{"op":"recent.start","id":"A_b-2"}` | New detached session info |
| `{"op":"recent.run","id":"A_b-2","cols":100,"rows":30}` | `true`, then the `attach` stream; omit both dimensions for the default grid |
| `{"op":"recent.remove","id":"A_b-2"}` | `true` or a not-found error for a missing entry |
| `{"op":"recent.clear"}` | `true` |

One entry represents the initial absolute directory and exact program/argument array, regardless of session name or number of instances. `history` in the response is the scrollback budget in bytes; `last_used_ms` is Unix time in milliseconds. Replay starts a **new unnamed session**, never attaches to an existing one, and moves the same ID to the front on success. Removing or clearing entries never stops sessions or deletes named registrations.

`info` and `list` include `auto_remove` (generated instance) and `remember` (launch history policy). Clearing the recent list does not change either flag. A legacy registration defaults to false for both.

For a live session, `info` and `list` may also include `host.title`, `host.cwd` (a live working directory hint) and `host.started_at_ms` (host process creation time, Unix milliseconds). Treat titles and directory hints as untrusted display text; never execute them or use them to open a path. `host.profile` is the full alias if exactly one current template matches the registered command and arguments, excluding the selected serial port. This is a display hint, not a record of how the session was launched. The top-level `cwd` is the original directory, not the shell's current directory.

## Directory picker

Use server-native absolute UTF-8 paths, not client-side canonicalization. No file contents or filesystem mutations are exposed. Symlinks, Windows reparse points, UNC paths and parent traversal are rejected.

| Request | `ok` payload |
| --- | --- |
| `{"op":"fs.roots"}` | `{"path":"","entries":[{"name":"/","path":"/","type":"directory"}]}` on Linux; accessible local drive roots on Windows |
| `{"op":"fs.home"}` | `{"path":"/home/alice"}` |
| `{"op":"fs.list","path":"/srv","limit":1}` | `{"path":"/srv","entries":[{"name":"app","path":"/srv/app","type":"directory"}],"next":"app"}` |
| `{"op":"fs.stat","path":"/srv/app"}` | `{"path":"/srv/app","type":"directory"}` |

`limit` defaults to 200 (1–500). Entries are sorted by UTF-8 name. For each subsequent page, send the preceding `next` as `after` on the same path until `next` is null. Pages are not a filesystem snapshot. Pass a selected entry's `path` unchanged as `cwd` in `start` or `run`; creation can still fail if permissions or contents change.

## Observe

On a Windows server, send `{"op":"observe","name":"work","pid":123}` on a separate authenticated connection. Both fields are required. Use the same `host.pid` as for `attach_for`. Linux services return an explicit unsupported error.

After `{"ok":true}`, read ordinary length-prefixed frames up to 16 MiB. Send **nothing** else. The first nonempty data frame and every replacement are complete screen snapshots like `{"text":"ready","cols":80,"rows":24,"page":"main","cursor":{"x":5,"y":0,"visible":true}}`, not `ok` wrappers, `watch` deltas or VT. Render `text` as plain text. Other fields depend on the host. Ignore empty heartbeat frames. An `{"error":"…"}` frame or EOF ends the stream; discard the page and refresh state rather than following a reused name. Close the connection to unsubscribe.

This samples the active page, not history or every intermediate write. A reader never acquires the interactive seat and may coexist with its occupant. Input, resize and detach frames are **not** supported on this channel. To interact, open a separate authorized `attach_for` connection. Upgrade both the server's manager and SSH bridge together; the native v1 host needs no change.

## Watch

Send `{"op":"watch"}` or `{"op":"watch","name":"work"}` over an authenticated service connection. After the `{"ok":true}` response, consume frames on a worker thread. This never attaches or forwards terminal bytes.

The `initial` event includes the manager's `platform` (for example `linux` or `windows`), even if the session list is empty. This is not the connecting device's `client.platform`. Linux managers can also report `distro`, the `ID` from `os-release`. Treat absent or unfamiliar values as unknown. `change` events do not repeat these fields.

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

For `reconsole watch` subprocess output, pass each parsed JSON line to `State::apply` instead. `initial` replaces all rows; `change` replaces complete rows by name and drops removed names. Live rows include `host.pid`, `host.cols`, `host.rows` and optional `host.title`, `host.cwd`, `host.started_at_ms` and `host.telemetry` (activity, command and VT counters). A change of title, current directory or creation time updates the row. Elapsed time alone does not; compute uptime locally. Watch omits the launch command, launch directory and profile. Match `list` entries by name and host PID to supplement those details. Missing telemetry means unknown, not idle. Discard state on EOF or malformed input and start a new subscription on reconnect. The stream samples current state, not a lossless event history.

[API](https://docs.rs/reconsole-protocol) · [Protocol details](https://github.com/rede97/ReConsole/blob/main/docs/architecture.md) · Rust 1.89+ · MIT OR Apache-2.0
