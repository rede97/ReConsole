# ReConsole

ReConsole 是面向 Shell、TUI 和 AI Agent 的多会话管理服务。它按需接入后台程序，不保存窗口或分屏布局。关闭前端、断开 SSH 或停止管理服务，不等于终止会话。重新接入的是同一进程，而不是一份旧日志。

目前可运行的服务端是 Windows x64。平台无关的会话注册和通信协议分别位于 `reconsole-core` 和 `reconsole-protocol`。Windows 单会话宿主、直连工具和 Named Pipe SDK 已拆到 [openconsole-rs](https://github.com/rede97/openconsole-rs)。Linux、macOS 宿主和移动 App 尚未提供。

## 为什么让会话独立于窗口

和 Agent 一起编程时，人可以守着一个终端反复输入、查看结果。让多个 Agent 在后台连续工作几小时后，人的问题变成了：**哪些会话需要我，现在从哪里接手，处理完能否直接离开？** 启动命令只是第一步。我们希望人离开时，Agent 能继续运行，图形界面和渲染缓存则可以全部释放，把内存留给任务本身。

## 构建与部署

使用 Windows x64 Rust stable 与 MSVC。根目录运行 `cargo build --release` 生成 `target\release\reconsole.exe`，包含用户级服务和客户端，不注册 Windows SCM 服务。构建 ReConsole 不编译微软 Terminal。运行时需要同目录、同版本协议的 `OpenConsole.exe`，不需要 `conpty.dll` 或直连 CLI。

首次部署可将两个仓库并排放置，在 ReConsole 根目录执行：

```cmd
git clone https://github.com/rede97/openconsole-rs.git ..\openconsole-rs
git -C ..\openconsole-rs switch --detach 666fd2b46948e9cd70de12c3553a5569bc91df09
cargo build --release --manifest-path ..\openconsole-rs\Cargo.toml -p openconsole-host
cargo build --release
copy /Y ..\openconsole-rs\target\release\OpenConsole.exe target\release\
```

Windows 宿主的构建环境见 [openconsole-rs 构建说明](https://github.com/rede97/openconsole-rs#构建)。只有使用原生宿主工具或开发 Windows 后端才需要了解[宿主协议](https://github.com/rede97/openconsole-rs/blob/main/docs/architecture.md)。

**从旧版本升级**：先用原 `rcs.exe service stop` 停止旧服务，保留宿主及注册目录，再换用 `reconsole.exe service start`。旧的直连命令 `reconsole.exe` 现称 `openconsole-cli.exe`，由 openconsole-rs 提供。旧的独立会话不会自动注册到服务。若需保留旧工具，请用独立部署目录，避免覆盖。

## 管理会话

从普通用户的 `cmd.exe` 执行：

```cmd
cd target\release
reconsole service start
reconsole start work -- cmd.exe /d /q
reconsole start coding --history 1MiB -- omp.exe
reconsole list
reconsole snapshot work
reconsole attach work
```

按 **Ctrl+]** 分离。`info NAME` 查看状态，`resize NAME COLS ROWS` 改变后台网格，`detach NAME` 释放交互连接。`snapshot NAME` 读取当前活动页，不接管输入。`stop NAME` 终止指定会话；`forget NAME` 只清理已退出会话的记录和凭据。**`service stop` 只停止管理服务**。服务重启后，使用相同用户、登录和 `--service NAME` 可重新管理仍在运行的宿主，不能恢复已经退出的程序。

服务只管理自己创建的会话。`--cwd DIR` 指定服务器工作目录；命令行参数会写入本地注册记录，不要传明文凭据。每个宿主只接受一个交互客户端，多个客户端可以查询其他会话或读取快照。当前没有仅允许观察的独立凭据。

## 通过 SSH 访问

远端用 `reconsole service start --allow-ssh` 启动服务，允许同一用户的其他登录接入。已在运行的服务需先停止再启动。提前配置 SSH 密钥和可信的主机指纹，客户端执行：

```cmd
reconsole --ssh user@server list
reconsole --ssh user@server attach work
reconsole --ssh user@server --remote D:/Tools/reconsole.exe snapshot work
```

`--remote` 指定远端与服务相同的可执行文件，路径不能含空格或 shell 表达式。`--ssh-config FILE` 选择本地 OpenSSH 配置。当前仅通过 SSH 非 PTY 命令通道运行 `reconsole.exe bridge SERVICE`，不监听网络端口，不提供端口转发。允许 SSH 后，同一用户的其他受信登录可执行完整管理操作。设备配对和多观察者协议属于[设计方案](docs/architecture.md)，不是已开放的接口。

## 图形客户端

[ConView](https://github.com/rede97/conview) 是独立的 GPL-3.0-or-later 单窗口客户端，使用 CPUI 在 CPU 上绘制。它通过本机管道直连 [openconsole-rs](https://github.com/rede97/openconsole-rs) 宿主，不依赖 ReConsole 服务。`conview start` 创建的会话不会自动注册到 `reconsole list`。安装、字体、快捷键与窗口交互见 [ConView 使用说明](https://github.com/rede97/conview#readme)。

## 验证

```cmd
cargo fmt --check
cargo check --release -p reconsole-core -p reconsole-protocol
cargo check --release -p reconsole-service
cargo test --release -p reconsole-service -p reconsole-protocol
```

## 上游许可

另行分发 `OpenConsole.exe` 或其他 Microsoft Terminal 衍生代码时，请保留相应的[微软 MIT 许可](LICENSE-Microsoft-Terminal)和版权声明。
