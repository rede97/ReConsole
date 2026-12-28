<div align="center">

<img src="assets/banner.png" alt="ReConsole — Persistent terminal sessions" width="100%">

**English** · [简体中文](README.zh-CN.md) · [Releases](https://github.com/rede97/ReConsole/releases) · [Rust SDK](https://docs.rs/reconsole)

</div>

**ReConsole keeps terminal sessions running independently of your terminal window.** Start a shell on Linux or Windows, detach, then reconnect locally or over SSH. You return to the same process, with its working directory, environment and running jobs intact.

Each session has its own host process. Restarting the session manager disconnects clients but leaves the hosts running. One client at a time controls each terminal; others can follow session status without taking over.

## Try it

Use a regular user account. If the manager isn't already running, start it with `reconsole service start`. Then choose a shell:

```sh
# Linux
reconsole run -it --name work -- /bin/sh
```

```bat
:: Windows
reconsole run -it --name work -- cmd.exe /d /q
```

Press **Ctrl+]** to detach. Close the window, open another terminal and run:

```sh
reconsole ps
reconsole attach work
```

`attach` never starts a replacement process. If you type `exit` instead of detaching, the shell ends. Use `reconsole open work` only if you want to run the saved command again. Sessions do not survive a reboot.

## Install

Choose a build for your architecture from [Releases](https://github.com/rede97/ReConsole/releases) and verify it against `SHA256SUMS`, or [build from source](https://github.com/rede97/ReConsole/blob/main/docs/building.md).

| Platform | What to use |
| --- | --- |
| Linux · x64 / ARM64 | Single executable for manual deployment, or the full `.tar.xz` with a systemd user unit and standalone PTY host. Requires glibc 2.17+. |
| Windows · x64 / ARM64 | Per-user installer or portable ZIP. Both include the persistent console host. |
| macOS · Intel / Apple Silicon | Experimental Rust SDK and standalone PTY host only. No session manager or CLI. |

### Linux

For the single-file build, rename `reconsole-linux-x64-single` or `reconsole-linux-arm64-single` to `reconsole`, run `chmod +x reconsole`, then use `./reconsole` or put it on your `PATH`. For the full package, extract it and run `./install.sh` **without sudo**. Linux resumes the live byte stream, not output missed while detached.

### Windows

Setup adds the installation folder to your user `PATH`. The portable ZIP leaves `PATH` unchanged; extract it to a trusted directory and keep the executables together. Windows also supports read-only screen observation, optional scrollback and serial sessions.

## Work across machines

ReConsole uses your existing OpenSSH login and a separately approved device key. It does not open a new network port.

1. **Host:** enable SSH access for the manager (`reconsole service start --allow-ssh` for a stopped, manually managed instance). Run `reconsole pair`.
2. **Client:** run `reconsole --ssh user@host --device laptop.rckey pair request laptop` and paste the one-time key at the prompt.
3. **Host:** run `reconsole devices`, compare the fingerprints, then run `reconsole devices approve laptop FINGERPRINT` within 10 minutes. Approval allows the device to manage **all sessions** in that service and run programs as your account.

Now connect from the client:

```sh
reconsole --ssh user@host --device laptop.rckey attach work
```

Use `--remote reconsole` for a Linux host or `--remote reconsole.exe` for Windows if the client's default differs. Each account can run one manager per service name. Use `--service NAME` on both sides to select a separate workspace.

## Explore

- `reconsole watch` streams session status; `reconsole recent` lists past launches. Replaying a launch creates a **new** session.
- [TerraTerm](https://github.com/rede97/TerraTerm) provides a desktop workspace for local and remote sessions.
- [Embed a terminal](https://github.com/rede97/ReConsole/tree/main/crates/reconsole) with the Rust SDK, or [build a service client](https://github.com/rede97/ReConsole/tree/main/crates/reconsole-protocol) using the wire protocol.

[MIT](https://github.com/rede97/ReConsole/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/rede97/ReConsole/blob/main/LICENSE-APACHE). The Windows host also carries the [Microsoft Terminal notice](https://github.com/rede97/ReConsole/blob/main/LICENSE-Microsoft-Terminal).
