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

## 安装

从 [Releases](https://github.com/rede97/ReConsole/releases) 选择对应架构的文件，使用同一版本的 `SHA256SUMS` 核对下载，或[从源码构建](https://github.com/rede97/ReConsole/blob/main/docs/building.md)。

| 平台 | 选择 |
| --- | --- |
| Linux · x64 / ARM64 | 手动部署选单文件；需要 systemd 用户服务或独立 PTY 宿主选完整 `.tar.xz`。要求 glibc 2.17+。 |
| Windows · x64 / ARM64 | 当前用户安装包或便携 ZIP，均包含持久终端宿主。 |
| macOS · Intel / Apple Silicon | 实验性 Rust SDK 和独立 PTY 宿主，暂不提供管理服务或 CLI。 |

### Linux

将 `reconsole-linux-x64-single` 或 `reconsole-linux-arm64-single` 重命名为 `reconsole`，执行 `chmod +x reconsole`，然后用 `./reconsole` 运行或将它放入 `PATH`。完整包解压后用普通用户执行 `./install.sh`，不使用 `sudo`。Linux 重新接入时接收后续输出，不补回离线期间的屏幕内容。

### Windows

安装程序会自动将安装目录加入当前用户的 `PATH`。便携 ZIP 不修改 `PATH`，请将其完整解压到可信目录，保留随附的可执行文件。Windows 还支持只读查看当前屏幕、可选的彩色回滚和串口会话。

## 跨设备接入

ReConsole 复用现有的 OpenSSH 登录，另行校验设备密钥，不新增监听端口。

1. **主机**：允许管理器接受 SSH 请求。手动管理且尚未运行的实例可用 `reconsole service start --allow-ssh` 启动。执行 `reconsole pair`。
2. **客户端**：运行 `reconsole --ssh user@host --device laptop.rckey pair request laptop`，按提示粘贴一次性配对 Key。
3. **主机**：运行 `reconsole devices`，核对两端指纹一致，在 10 分钟内用 `reconsole devices approve laptop 指纹` 批准。新设备可以管理该实例的**全部会话**，并以你的身份运行程序。

随后在客户端连接：

```sh
reconsole --ssh user@host --device laptop.rckey attach work
```

跨平台连接时，Linux 主机可指定 `--remote reconsole`，Windows 主机可指定 `--remote reconsole.exe`。同一用户的同一服务名只能运行一个管理器。需要独立工作区时，在两端使用相同的 `--service 实例名`。

## 进一步使用

- `reconsole watch` 订阅会话状态；`reconsole recent` 查看启动历史。重放历史会**新建**会话。
- [使用指南](https://github.com/rede97/ReConsole/blob/main/docs/guide.zh-CN.md)：安装与卸载、共享配置、设备配对与 SSH 按需启动。
- [TerraTerm](https://github.com/rede97/TerraTerm)：在桌面上管理本机和远程会话。
- [Rust SDK](https://github.com/rede97/ReConsole/tree/main/crates/reconsole) 用于嵌入终端；[服务协议](https://github.com/rede97/ReConsole/tree/main/crates/reconsole-protocol) 用于开发新的服务客户端。

采用 [MIT](https://github.com/rede97/ReConsole/blob/main/LICENSE-MIT) 或 [Apache-2.0](https://github.com/rede97/ReConsole/blob/main/LICENSE-APACHE) 许可。分发 Windows 宿主时请保留 [Microsoft Terminal 版权声明](https://github.com/rede97/ReConsole/blob/main/LICENSE-Microsoft-Terminal)。
