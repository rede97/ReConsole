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

`reconsole history` shows the service's scrollback limit. Use `reconsole history --rows 10000` to change it for new sessions, or `--rows 0` to disable host history. On Windows and Linux the host keeps rows that leave the main screen, not a timeline of screen updates. A paging client can scroll back after reconnecting.

## Install

Choose a build for your architecture from [Releases](https://github.com/rede97/ReConsole/releases) and verify it against `SHA256SUMS`, or [build from source](https://github.com/rede97/ReConsole/blob/main/docs/building.md).

| Platform | What to use |
| --- | --- |
| Linux · x64 / ARM64 | Single executable for manual deployment, or the full `.tar.xz` with a systemd user unit and standalone PTY host. Requires glibc 2.17+. |
| Windows · x64 / ARM64 | Per-user installer or portable ZIP. Both include the persistent console host. |
| macOS · Intel / Apple Silicon | Experimental Rust SDK and standalone PTY host only. No session manager or CLI. |

### Linux

Install the single-file build for your account **without sudo**. [Review the script](packaging/linux/install-single.sh) before running it.

```bash
curl -fL https://raw.githubusercontent.com/rede97/ReConsole/main/packaging/linux/install-single.sh -o install-single.sh
bash install-single.sh
```

The installer checks `SHA256SUMS`, installs `~/.local/bin/reconsole` and updates your shell path. Reconnect to pick it up. For the full package, extract the archive and run `./install.sh`. Linux restores the title, visible screen and input modes on reattachment, not the full output history. [Deployment prompt for an agent](docs/deploy-agent.md)

### Windows

Setup adds the installation folder to your user `PATH`. The portable ZIP leaves `PATH` unchanged; extract it to a trusted directory and keep the executables together. Windows also supports read-only screen observation, optional scrollback and serial sessions.

## Work across machines

Remote access requires a ReConsole SSH v2 handshake. Update the client and remote executable together, then restart the remote manager. Software releases may differ; incompatible protocol majors or an older service without a handshake are rejected. Optional features are negotiated per channel.

**The client chooses compression.** ReConsole offers optional Zstd for terminal output and large replies. TerraTerm uses these capabilities, but third-party clients can use SSH zlib alone or no compression. The bridge and manager neither detect nor configure SSH compression.

ReConsole uses the authenticated SSH account, without a network listener or a second login. A remote request starts the manager when needed. Anyone with SSH access to that account can manage **all its sessions** and start programs as that user. Make sure `reconsole` is on the host’s non-interactive SSH `PATH`.

```sh
# Client: verify the SSH host key first
reconsole --ssh user@host --client laptop ps
reconsole --ssh user@host --client laptop attach work
```
Run `reconsole clients` on the host to see active connections. Client names are labels, not credentials. [SSH access and public keys](https://github.com/rede97/ReConsole/tree/main/crates/reconsole-service#ssh)

Use `--remote reconsole` for a Linux host or `--remote reconsole.exe` for Windows if the client's default differs. Each account can run one manager per service name. Use `--service NAME` on both sides to select a separate workspace.

## Explore

- `reconsole watch` streams session status; `reconsole recent` lists past launches. Replaying a launch creates a **new** session.
- [TerraTerm](https://github.com/rede97/TerraTerm) provides a desktop workspace for local and remote sessions.
- [Embed a terminal](https://github.com/rede97/ReConsole/tree/main/crates/reconsole) with the Rust SDK, or [build a service client](https://github.com/rede97/ReConsole/tree/main/crates/reconsole-protocol) using the wire protocol.

[MIT](https://github.com/rede97/ReConsole/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/rede97/ReConsole/blob/main/LICENSE-APACHE). The Windows host also carries the [Microsoft Terminal notice](https://github.com/rede97/ReConsole/blob/main/LICENSE-Microsoft-Terminal).

<details>
<summary>Zstandard and Rust binding licenses (BSD-3-Clause)</summary>

Zstandard (libzstd and its generated bindings)

Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved.

Redistribution and use in source and binary forms, with or without modification,
are permitted provided that the following conditions are met:

 * Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.
 * Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.
 * Neither the name Facebook, nor Meta, nor the names of its contributors may
   be used to endorse or promote products derived from this software without
   specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
(INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON
ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

Rust bindings (zstd, zstd-safe, zstd-sys)

Copyright (c) 2026, Alexandre Bury

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.
3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

</details>
