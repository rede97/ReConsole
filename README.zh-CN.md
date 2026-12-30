<div align="center">

<img src="assets/banner.png" alt="ReConsole — 持久终端会话" width="100%">

[English](README.md) · **简体中文** · [下载](https://github.com/rede97/ReConsole/releases) · [使用指南](https://github.com/rede97/ReConsole/blob/main/docs/guide.zh-CN.md) · [Rust SDK](https://docs.rs/reconsole)

</div>

**ReConsole 让终端会话独立于窗口运行。** 在 Linux 或 Windows 上启动 Shell，分离后关掉窗口。稍后从本机或通过 SSH 接回原来的进程，工作目录、环境变量和运行中的任务都还在。

每个会话有独立的宿主进程。重启管理器会断开客户端，但不会结束宿主。同一个终端一次只接受一个客户端的输入，其他客户端可以查看会话状态，不会抢占控制权。

## 快速上手

以普通用户运行。如果管理器尚未启动，先执行 `reconsole service start`。按平台选择一条命令：

```sh
# Linux
reconsole run -it --name work -- /bin/sh
```

```bat
:: Windows
reconsole run -it --name work -- cmd.exe /d /q
```

按 **Ctrl+]** 分离，关掉窗口。打开另一个终端，列出会话并接回：

```sh
reconsole ps
reconsole attach work
```

`attach` 只接回原进程。如果输入 `exit`，Shell 就会退出。只有确实需要重新执行原命令时才用 `reconsole open work`。会话不能跨系统重启恢复。

`reconsole history` 查看此服务的回滚行数。`reconsole history --rows 10000` 修改新会话上限，设为 `0` 关闭宿主历史。Windows 和 Linux 只保留滚出主屏的行，不保存逐帧快照和增量。支持分页的客户端重连后仍可向上滚动。

## 安装

从 [Releases](https://github.com/rede97/ReConsole/releases) 选择对应架构的文件，使用同一版本的 `SHA256SUMS` 核对下载，或[从源码构建](https://github.com/rede97/ReConsole/blob/main/docs/building.md)。

| 平台 | 选择 |
| --- | --- |
| Linux · x64 / ARM64 | 手动部署选单文件；需要 systemd 用户服务或独立 PTY 宿主选完整 `.tar.xz`。要求 glibc 2.17+。 |
| Windows · x64 / ARM64 | 当前用户安装包或便携 ZIP，均包含持久终端宿主。 |
| macOS · Intel / Apple Silicon | 实验性 Rust SDK 和独立 PTY 宿主，暂不提供管理服务或 CLI。 |

### Linux

以普通用户安装单文件版，不使用 `sudo`。运行前请[检查脚本](packaging/linux/install-single.sh)。

```bash
curl -fL https://raw.githubusercontent.com/rede97/ReConsole/main/packaging/linux/install-single.sh -o install-single.sh
bash install-single.sh
```

脚本自动选择架构、校验 `SHA256SUMS`、安装到 `~/.local/bin/reconsole` 并配置 PATH。请重新连接 SSH 使其生效。完整包解压后用 `./install.sh`。Linux 重新接入时会恢复当前标题、可见屏幕和输入模式，不回放完整输出历史。[交给 Agent 部署与检查](docs/deploy-agent.md)

### Windows

安装程序会自动将安装目录加入当前用户的 `PATH`。便携 ZIP 不修改 `PATH`，请将其完整解压到可信目录，保留随附的可执行文件。Windows 还支持只读查看当前屏幕、可选的彩色回滚和串口会话。

## 跨设备接入

远程接入要求 ReConsole SSH v2 握手。请同步更新客户端和远端程序，并重启远端管理器。软件版本可以不同；主协议版本不一致或旧服务没有握手时会拒绝连接。可选能力按通道协商。

**压缩策略由客户端决定。** ReConsole 为终端输出和大响应提供可选的 Zstd 能力。TerraTerm 使用这些能力，第三方客户端也可以只用 SSH zlib，或完全不压缩。桥接程序和管理器不检测、不配置 SSH 压缩。

通过 SSH 登录即可访问该账户的服务，无需额外的网络端口或第二次登录。首次远程请求自动拉起管理器。**能登录该账户的客户端可以管理全部会话，并以该账户运行程序。** 确认非交互 SSH 的 PATH 中可以找到 `reconsole`。

```sh
# 在客户端执行，先核对 SSH 主机指纹
reconsole --ssh user@host --client laptop ps
reconsole --ssh user@host --client laptop attach work
```
主机上运行 `reconsole clients` 查看活动连接。客户端名称只是标识，不是凭据。

跨平台连接时，Linux 主机可指定 `--remote reconsole`，Windows 主机可指定 `--remote reconsole.exe`。同一用户的同一服务名只能运行一个管理器。需要独立工作区时，在两端使用相同的 `--service 实例名`。

## 进一步使用

- `reconsole watch` 订阅会话状态；`reconsole recent` 查看启动历史。重放历史会**新建**会话。
- [使用指南](https://github.com/rede97/ReConsole/blob/main/docs/guide.zh-CN.md)：安装与卸载、共享配置、SSH 公钥与 SSH 按需启动。
- [TerraTerm](https://github.com/rede97/TerraTerm)：在桌面上管理本机和远程会话。
- [Rust SDK](https://github.com/rede97/ReConsole/tree/main/crates/reconsole) 用于嵌入终端；[服务协议](https://github.com/rede97/ReConsole/tree/main/crates/reconsole-protocol) 用于开发新的服务客户端。

采用 [MIT](https://github.com/rede97/ReConsole/blob/main/LICENSE-MIT) 或 [Apache-2.0](https://github.com/rede97/ReConsole/blob/main/LICENSE-APACHE) 许可。分发 Windows 宿主时请保留 [Microsoft Terminal 版权声明](https://github.com/rede97/ReConsole/blob/main/LICENSE-Microsoft-Terminal)。
