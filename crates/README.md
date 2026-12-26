# ReConsole 项目导览

[项目首页](../README.zh-CN.md) · [构建](../docs/building.md) · [部署](../docs/guide.zh-CN.md#安装与卸载) · [架构与安全](../docs/architecture.md) · [独立宿主](../hosts/)

**给应用加一个可重连的终端，从 [`reconsole`](reconsole/) 开始。** 只有需要管理服务的客户端才需要理解服务协议；只有实现本机终端适配器或宿主时，才需要直接使用 `reconsole-tty`。

## 先看哪里

| 目标 | Cargo 包 | 主要入口 |
| --- | --- | --- |
| 在编辑器中创建、分离和接回会话 | [reconsole](reconsole/README.md) | [`Runtime`、`Session`](reconsole/src/lib.rs) · [注册与重建](reconsole/src/registry.rs) · [终端视图](reconsole/src/view.rs) |
| 对接本机终端宿主，处理 VT、历史和快照 | [reconsole-tty](reconsole-tty/README.md) | [`SessionBackend`、`Terminal`](reconsole-tty/src/lib.rs) · [控制消息](reconsole-tty/src/control.rs) · [输出解码](reconsole-tty/src/output.rs) |
| 开发服务客户端，订阅会话列表和状态变化 | [reconsole-protocol](reconsole-protocol/README.md) | [服务帧](reconsole-protocol/src/lib.rs) · [设备签名](reconsole-protocol/src/device.rs) · [状态合并](reconsole-protocol/src/watch.rs) |
| 处理 Windows 身份、命名管道与受保护的凭据 | [reconsole-platform-windows](reconsole-platform-windows/README.md) | [本机 IPC](reconsole-platform-windows/src/ipc.rs) · [宿主通道](reconsole-platform-windows/src/host.rs) · [凭据](reconsole-platform-windows/src/credential.rs) |
| 修改 Windows / Linux CLI、服务、SSH 桥接或设备授权 | [reconsole-service](reconsole-service/README.md) → `reconsole.exe` / `reconsole` | [命令行](reconsole-service/src/cli.rs) · [客户端](reconsole-service/src/client.rs) · [请求分发](reconsole-service/src/server/dispatch.rs) |
| 修改 Windows 登录启动和 SSH 冷启动设置 | [reconsole-launcher](reconsole-launcher/README.md) → `luncher.exe` | [命令入口](reconsole-launcher/src/main.rs) · [启动项](reconsole-launcher/src/startup.rs) · [无窗口启动](reconsole-launcher/src/runtime.rs) |

## 从 crates.io 使用

在消费项目中按需选择一个入口。应用一般只需要第一行，其余行分别面向宿主、管理服务客户端和 Windows 底层适配器开发者。

| 用途 | 添加依赖 | 包与 API |
| --- | --- | --- |
| 嵌入会话 | `cargo add reconsole` | [crates.io](https://crates.io/crates/reconsole) · [docs.rs](https://docs.rs/reconsole) |
| 实现本机宿主 | `cargo add reconsole-tty` | [crates.io](https://crates.io/crates/reconsole-tty) · [docs.rs](https://docs.rs/reconsole-tty) |
| 对接管理服务 | `cargo add reconsole-protocol` | [crates.io](https://crates.io/crates/reconsole-protocol) · [docs.rs](https://docs.rs/reconsole-protocol) |
| 直接使用 Windows 平台能力 | `cargo add reconsole-platform-windows` | [crates.io](https://crates.io/crates/reconsole-platform-windows) · [docs.rs](https://docs.rs/reconsole-platform-windows) |

## Cargo 依赖

箭头从使用方指向**直接依赖**。仅画本目录内的包；构建工具、第三方库和测试依赖不在图中。`reconsole-service`（Windows / Linux）和 `reconsole-launcher`（Windows）是应用，不发布到 crates.io。

```mermaid
flowchart TD
    Service[reconsole-service] --> SDK[reconsole]
    Service --> Protocol[reconsole-protocol]
    Service -->|Windows service| Win[reconsole-platform-windows]
    Service -->|Linux unix| TTY
    Launcher[reconsole-launcher] --> Win
    Launcher --> Protocol
    SDK --> TTY[reconsole-tty]
    SDK -. Windows .-> Win
    Win --> TTY
    Win -. service 功能 .-> Protocol
```

- **只嵌入 SDK**：`reconsole` 在 Windows 上使用平台库，在 Linux 和 macOS 上启用 `reconsole-tty` 的 `unix` 功能。它不依赖管理服务或启动器。
- **两套协议各有用途**：`reconsole-protocol` 连接客户端与管理服务；`reconsole-tty` 连接 SDK 与单会话宿主。两个协议包彼此独立。设备授权不能代替宿主身份校验。
- **按需启用 Windows 设备支持**：`reconsole-platform-windows` 只在 `service` 功能开启时依赖 `reconsole-protocol`。启动器直接用协议库校验实例名，不负责处理设备请求。

## 运行时还需要什么

构建 SDK 不会生成宿主。宿主位于单独的 [hosts 工作区](../hosts/Cargo.toml)，每个进程只持有一个会话。将对应平台的宿主放在启动会话的应用旁边：

| 平台 | 宿主项目 | 运行文件 | 本机通信 |
| --- | --- | --- | --- |
| Windows | [reconsole-tty-windows](../hosts/reconsole-tty-windows/README.md) | 持久版 `OpenConsole.exe` | 命名管道 |
| Linux、macOS | [reconsole-tty-unix](../hosts/reconsole-tty-unix/README.md) | `reconsole-pty` | Unix 域套接字 |

Windows 的 `luncher.exe` 完成登录启动后退出。Linux 使用 [Bash 安装脚本与用户单元](../packaging/linux/)。远端 OpenSSH 只执行 `reconsole bridge SERVICE`（Windows 为 `reconsole.exe`）；经授权的桥接可按需启动管理器，无需监听 TCP 端口。

在仓库根目录用 `cargo tree -p reconsole --depth 1` 查看当前目标的 SDK 依赖；用 `cargo tree -p reconsole-service -e features` 查看服务开启的功能。
