# reconsole-protocol

Rust codecs for ReConsole service requests and the **SSH v2.0 handshake**. This crate does not run a service, implement SSH or open a listener. The [local terminal host protocol](https://docs.rs/reconsole-tty) is a different interface and remains v1.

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

CLI `run -d --name work -- cmd.exe` sends `{"op":"start","name":"work","command":["cmd.exe"],"history":"0","history_default":true}` and gets session info. Use `"op":"run"` for `run -it` to enter the `attach` stream instead. `command` is the program followed by exact string arguments. Omit `history` to inherit service settings, or use the example's zero plus `history_default:true` for older managers that require a budget. An explicit `history` alone (e.g. `"0"` or `"1MiB"`) overrides the memory guard; zero disables scrollback. Supply an existing absolute server directory as `cwd`; absent or null uses the service's working directory. Interactive requests can supply `cols` and `rows` together.

Omit `name` (do not send null) to create a fresh, independently addressable session on every launch. Its generated name is available in session info and `list`. The service removes the registration after confirmed exit. An explicit `name` creates a persistent registration and must be free. CLI `start work` sends `{"op":"restart","name":"work"}` to relaunch an exited registration without attaching. `{"op":"open","name":"work"}` relaunches only if exited, then follows the `attach` handshake.

`attach`, `attach_for` and `detach` never start a process. Their error response includes `"code":"session_exited"` on confirmed exit; do not infer exit from a broken connection.

When acting on a selected row, send `{"op":"attach_for","name":"work","pid":123}`. `pid` is required: the live **host** PID from `info`, `list` or `watch`, not the shell PID. It must be an integer in `1..=4294967295`. Optional `cols` and `rows` still travel together. Like `attach`, this rejects an occupied seat without detaching anyone. The service checks the host on the connection before attaching or resizing. A PID does not confer access or identify a process forever.

Use the distinct operation so older managers reject the request instead of ignoring an unknown field. Do not send a PID with the original name-only `attach`. Refresh the row after a mismatch; never fall back to `attach` or `open` on failure.

After explicit confirmation, send `{"op":"kill_for","name":"work","pid":123,"attached":false}` to stop the selected session. Both the nonzero host PID and the boolean seat state are required. Use `true` only when the user confirmed stopping an occupied session. The manager checks the PID on the authenticated host connection; the host checks the seat as it accepts shutdown. A pending attachment, a mismatch, or an older manager or host fails without stopping the session. On failure refresh the selection; **never** fall back to name-only `kill`. Success returns `{"ok":true}`; query again to confirm exit.

## SSH requests

Authenticate the SSH host and account first. Open `reconsole bridge SERVICE` without a PTY for each operation. Even on a pooled SSH connection, each new channel starts with its own `hello` and reply. Frame both as little-endian `u32` length and UTF-8 JSON, at most 4,096 bytes per body. Never send an operation, terminal input, command arguments or a public key before accepting the reply.

```json
{"op":"hello","client":{"name":"laptop","app":"terraterm","platform":"windows"},"protocol":{"major":2,"minor":0},"capabilities":["scrollback","observe","recent","install_key","status","zstd","zstd_frames"]}
```

A Linux manager might respond:

```json
{"ok":{"protocol":{"major":2,"minor":0},"version":"0.2.0","platform":"linux","capabilities":["scrollback","recent","install_key","status","zstd","zstd_frames"]}}
```

`version` is the software release, not a compatibility check. Protocol components are unsigned 16-bit integers with a nonzero major. Require equal majors and use the lower minor. A major mismatch returns `{"error":"incompatible protocol","code":"protocol_mismatch","protocol":{"major":2,"minor":0}}` with the **server's** version. Close on mismatch, missing or malformed hello, or a legacy response such as `ok:true`. Do not retry without negotiation. Upgrade the client, bridge and manager together.

`protocol_required` rejects a missing or invalid greeting. `manager_unavailable` means the bridge could not reach the manager: check its status, executable permissions and installation rather than assuming an older protocol. Neither permits a second frame.

Capabilities are the intersection of both offers. Ignore unknown future names, not malformed or duplicate names. Without `scrollback`, omit `view` on `attach_for` and do not request `history.*`. Without `observe`, omit read-only `observe` and `snapshot`. `recent` enables `recent.*` and `install_key` enables `ssh.install_key`. Ordinary interactive attach, watch, list, profiles and session management do not depend on these options.

After a successful handshake send **one** ordinary operation on that channel, e.g. `{"op":"watch"}`, without a second `client` field. Its reply and subsequent stream follow the operation's own framing. A new operation needs a new channel. Native local owner calls do not use the SSH handshake.

Each client label is 1–64 ASCII letters, digits, underscores or hyphens. Labels are for display, **not authentication**. The bridge alone sends `SSH_HELLO` on local IPC. A valid hello can start a missing manager. The manager checks the OS account, restricted bridge marker and negotiation independently before dispatch.

Only the local owner can request `{"op":"clients"}`. Its `ok` array groups active SSH channels by `name`, `app` and `platform` with a `connections` count. The SSH-only `ssh.install_key` operation takes a `public_key` field with a single public key line and returns `{"ok":{"added":true,"fingerprint":"SHA256:…"}}`. An existing key reports `added:false`. Confirm the account and fingerprint before submitting. This grants SSH access to the whole account; never send a private key.

## Choosing compression

SSH negotiates transport compression before the ReConsole handshake. The bridge and manager do not inspect that negotiation. The client decides whether to request either of the two independent Zstd capabilities below. Advertising a capability in `hello` does not select it.

TerraTerm uses application-level Zstd for Remote. A third-party client can instead request SSH zlib (for example, with `ssh -C`) or use no compression. In either case, omit `zstd` and `zstd_frames` from the offer and omit `compression` and `accept_zstd` from operations. Keep the v2 handshake and any other capabilities you need. The same operations remain available without a Zstd decoder.

## Compressed terminal output

The optional `zstd` capability permits, but does not select, download compression. Check `hello::Negotiated.capabilities.zstd` on **this channel**. If absent, omit `compression` or close the channel if compression is required. Only an SSH `attach_for` may select it, independently of `view:1`. For example:

```json
{"op":"attach_for","name":"work","pid":123,"compression":"zstd"}
```

Read the usual uncompressed, length-prefixed JSON reply. Require `{"ok":{"compression":"zstd"}}` for raw VT, or the same `compression` field alongside the confirmed [view fields](#paged-scrollback), e.g. `{"ok":{"compression":"zstd","activity":1}}`. Without a request the field must be absent and the original `ok:true` or view reply applies. Reject missing, unknown or unsolicited compression acknowledgments. Never infer the format from the first output bytes or retry the operation after an error.

After confirmation, read **one standard Zstd frame** until EOF, without an outer length. The manager uses level 1, a window of at most 1 MiB, a content checksum and no dictionary. It flushes after each terminal read and ends the frame on normal close. Use a fresh streaming decoder per attachment with a 1 MiB window limit and bounded output buffers. Feed only decoded bytes to the VT or view decoder, in order. Check the checksum, frame completion, absence of trailing bytes and completion of any view records. On failure close the channel; do not switch to plaintext.

This stream format never applies to input, resize, detach, local calls or other operations. The native terminal host does not need compression support.

## Compressed JSON frames

`zstd_frames` is independent of `zstd`. `hello::request` offers both, but neither enables compression by itself. Only if **this channel** negotiated `zstd_frames` may the operation include `"accept_zstd":true`, for example `{"op":"list","accept_zstd":true}`. Otherwise omit the field; `false`, `null`, other types, use in `hello` or local requests, and use on any other operation are invalid.

| Operation | Frames eligible after opt-in | Additional capability |
| --- | --- | --- |
| `list` | Single JSON reply | None |
| `history.page` | Single JSON reply | `scrollback` |
| `snapshot` | Single JSON reply | `observe` |
| `watch` | Events only | None |
| `observe` | Events only | `observe` |

There is no extra acknowledgment. The subscription's opening reply (success or error), empty heartbeats, `status.watch`, and all requests remain uncompressed. The manager writes ordinary IPC frames. The SSH bridge may compress each eligible frame independently, without waiting for another. Always accept ordinary frames too, including from an older bridge. An older manager that omits the capability still supports the original operation when its own requirements are met.

Read the little-endian `u32` length:

- Bit 31 clear: read that many original JSON bytes, as before.
- Bit 31 set (`ZSTD_FRAME_FLAG`): the low 31 bits give **N**, the entire encoded body size. Read a little-endian `u32` decoded length **D**, then exactly **N − 4** bytes containing one standard Zstd frame (level 1, window at most 1 MiB, required content checksum, no dictionary). **D** counts the original JSON bytes only, excluding their length prefix. The sender uses this representation only when **D ≥ 1024** (`ZSTD_FRAME_MIN`) and **N < D**.

Reject a flag without both negotiation and explicit opt-in, or on an ineligible frame. Before allocating, require **4 < N < D ≤ limit** and **D ≥ 1024**. The limit is 4 MiB + 7 bytes for the `history.page` reply including its `ok` wrapper, 16 MiB otherwise. Validate the standard header, window, dictionary absence and checksum, require exactly **D** decoded bytes, and reject truncation, concatenated frames and trailing bytes. Parse the original JSON only after verification. On failure close the channel without retrying or logging the payload.

Rust: `supports_zstd_frame(op)` checks the operation list, not channel capabilities. `read_frame` and `watch::read_event` handle ordinary framing only. Omit `accept_zstd` when using those readers directly.

## On-demand host status

`status` is an optional v2.0 capability, not permission to invoke the local-owner `status`, `stop` or `clients` operations. Only when a status view opens, negotiate a **separate** bridge, send exactly `{"op":"status.watch"}`, and require `{"ok":true}`. A peer without this capability can still use terminal sessions and ordinary `watch`; do not send this operation or poll `list` as a substitute.

Read full `event:"status"` JSON snapshots (little-endian u32 byte length, maximum 65,536 bytes per body). There are no heartbeats, deltas or additional requests. The first sample is taken on demand; concurrent subscribers to one manager share a sample for about one second. Keep both channel directions open. Close the channel on page exit or disconnect: stdin EOF or any further input cancels this stream. A malformed frame or EOF ends the subscription. Never merge snapshots across channels.

```json
{"event":"status","sampled_at_ms":1783000000012,"hostname":"build-node","os":"Linux","arch":"x86_64","uptime_seconds":86400,
 "cpu":{"model":null,"physical_cores":4,"logical_cores":8,"usage_percent":null},
 "memory":{"used_bytes":4294967296,"total_bytes":8589934592},
 "gpus":[{"name":"PCI 1002:73bf","usage_percent":null,"used_bytes":null,"total_bytes":null}],
 "manager":{"namespace":"lab","version":"0.2.0","pid":231,"uptime_seconds":120,"sessions":3,"attached":1,"detached":2}}
```

- `sampled_at_ms` is Unix time in milliseconds. Both uptimes are seconds. CPU and GPU load are percentages (0–100). Missing or `null` readings, including the first interval of a delta counter, are unknown, **not zero**.
- Physical memory use is total minus available. GPU byte counts refer to dedicated VRAM, never shared system memory. At most 64 adapters, stable order for a subscription, including duplicate model names. An empty `gpus` array means no visible adapters. Do not use a model name as a unique ID.
- `manager` identifies the current instance, not the SSH bridge. Counts are live sessions only: `sessions = attached + detached`. If a complete count cannot be established all three are absent or null. No terminal content, launch arguments, client labels or credentials are included.
- Rust: `status::request()`, then `status::read_event(&mut stream)` or `status::parse(&body)` after the ACK. Kotlin: `client.watchStatus(bridge) { sample -> ... }` on a blocking I/O thread. Callers own the bridge.

## Paged scrollback

`{"op":"history.get"}` returns `{"ok":{"rows":10000}}`. `{"op":"history.set","rows":1000,"expected":10000}` changes the limit for future launches in this service. Omit `expected` for an unconditional update. Valid range: 0–100,000. Zero disables host history. The default safety budget is 16 MiB. These are rows leaving the main screen, not recordings of repaints or alternate pages.

Only when `scrollback` was negotiated, send `view:1` with the PID and grid in `attach_for`. Check the [native view negotiation](../reconsole-tty/README.md#viewer-output) fields in `ok`: `scrollback:{"version":1,"session_id":"…"}` and/or `activity:1` select native output records. `ok:true` or a [compression-only ACK](#compressed-terminal-output) means raw VT (for example, an older terminal host). Decode from the first output byte after any negotiated decompression, not from terminal contents. Client input framing does not change.

While the negotiated view is attached, use a separate authenticated channel to request `{"op":"history.page","name":"work","pid":123,"session_id":"…","generation":0,"before":700,"rows":128}`. `ok` is the [native lines page](../reconsole-tty/README.md#paging-above-the-live-main-screen) in JSON, not a VT replay. Start from the latest commit's exclusive `next_line_id`, and request 1–128 rows. Validate all IDs and discard late results outside the live generation/range. Clear the cache on disconnect. A page never moves the live boundary or acquires a seat.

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

## Selected session details

On the detail page only, request `{"op":"info","name":"work","pid":123}` on a fresh authenticated channel. `ok` is one session record. Reject a different name, a missing or different `host.pid`, and non-live states, even after a successful response: older managers ignore the PID on `info`. Never refresh a selection by name alone.

- `status` is `attached` or `detached`. `host.cols`, `host.rows`, `host.started_at_ms`, `host.title`, `host.cwd` and `host.profile` describe the running host. Top-level `cwd` is the launch directory; `auto_remove:false` marks a named registration. Preserve every `command` argument, including empty ones. Treat the entire vector as sensitive: do not log it or include it in diagnostic strings.
- Optional `host.history` may supply `budget_rows`, `stored_rows`, `budget_bytes` and `stored_bytes`. Do not confuse missing counters with zero or substitute current manager settings for this session's actual budget.
- Only PID-selected details can additionally report `occupant:{"name":"phone","app":"terraterm","platform":"android"}` for a live interactive SSH relay through this manager. This is a self-reported label, not proof of identity. Local SDK connections, other managers and older services have no such label. Windows reports `observers` as the number of established read-only streams through this manager for that exact host. Missing means unknown. Use negotiated `observe` for feature support, not the count.
- The Kotlin extensions are `client.info(bridge, target)` and `client.killFor(bridge, target, expectedAttached, confirmed)`. Use the exact selection and seat state from the confirmation prompt. A label is not a termination guard. To release your own seat, send an empty input frame on **your original attachment**, not a separate `detach` request.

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
