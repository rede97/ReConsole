# ReConsole

ReConsole 是面向 Shell、TUI 和 AI Agent 的多会话管理服务。它按需接入后台程序，不保存窗口或分屏布局。关闭前端、断开 SSH 或停止管理服务，不等于终止会话。重新接入的是同一进程，而不是一份旧日志。

目前可运行的服务端是 Windows x64。平台无关的会话注册和通信协议分别位于 `reconsole-core` 和 `reconsole-protocol`。Windows 单会话宿主、直连工具和 Named Pipe SDK 已拆到 [openconsole-rs](https://github.com/rede97/openconsole-rs)。Linux、macOS 宿主和移动 App 尚未提供。

## 为什么让会话独立于窗口

和 Agent 一起编程时，人可以守着一个终端反复输入、查看结果。让多个 Agent 在后台连续工作几小时后，人的问题变成了：**哪些会话需要我，现在从哪里接手，处理完能否直接离开？** 启动命令只是第一步。我们希望人离开时，Agent 能继续运行，图形界面和渲染缓存则可以全部释放，把内存留给任务本身。

## 构建与部署

只需克隆 ReConsole。使用 Windows x64 Rust stable 和 MSVC，在仓库根目录执行：

```cmd
cargo build --release --locked
```

产物 `target\release\reconsole.exe` 包含用户级服务和客户端，不注册 Windows SCM 服务。构建只依赖本仓库和 crates.io 包，不拉取 openconsole-rs、微软 Terminal 或任何子模块，也不下载可执行文件。

**只有运行 Windows 会话的机器需要宿主。** 从 [openconsole-rs v0.1.0](https://github.com/rede97/openconsole-rs/releases/tag/v0.1.0) 下载与系统匹配的 ZIP，按对应 `.sha256` 校验后，只需将 `OpenConsole.exe` 放到 `reconsole.exe` 同一可信目录。无需 `conpty.dll`、`openconsole-cli.exe` 或常驻终端。仅通过 SSH 连接其他机器的客户端只需 `reconsole.exe` 和系统 OpenSSH。

ReConsole 使用[本机协议 v1](https://github.com/rede97/openconsole-rs/blob/v0.1.0/docs/architecture.md)，不是任意同名的 Windows 系统程序。请勿替换系统文件。升级时先在独立目录验证宿主兼容性；已有宿主在退出前仍需保留原安装路径。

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

服务只管理自己创建的会话。`--cwd DIR` 指定服务器工作目录；命令行参数会写入本地注册记录，不要传明文凭据。每个宿主只接受一个交互客户端，其他已授权设备可以查询或读取快照。

### 不接管终端查看活动

`reconsole list` 一次列出本服务的会话，`reconsole info NAME` 查看其中一个。支持状态查询的 Windows 宿主在 `host.telemetry` 返回 `activity.kind`、`activity.percent`、`command.state`、`command.exit_code`，以及 `vt.bytes_per_second`、`vt.bytes_total`、`vt.last_output_ms_ago`。无需打开终端、下载屏幕或启用历史。旧宿主（包括 v0.1.0）没有该字段，不能当作空闲。

`status` 表示会话连接状态，与命令是否成功、是否仍有输出相互独立。进度和命令结果来自应用主动发送的 OSC 标记，不是进程诊断；计算中也可能没有输出。按会话授权的设备使用 `info NAME`。

### 订阅状态变化

```cmd
reconsole watch
reconsole watch work
reconsole --ssh user@server --device phone.rckey watch work
```

`watch` 输出 JSON Lines。首条 `initial` 包含当前授权范围内的会话；之后 `change` 只包含新增或变化的 `sessions` 和已清理的名称 `removed`。客户端按 `name` 替换整条记录，收到 `initial` 时重建列表。`exited` 表示已退出但尚未 `forget`。指定名称时可在会话创建前开始等待。

多个订阅共享服务端约每秒一次的状态采样，不占交互席位，不读取屏幕或历史。只有“距最后输出多久”随时间增加时不会重复推送。短于采样间隔的变化可能合并；这是当前状态，不是任务审计日志。按 **Ctrl+C** 停止订阅，不影响后台程序。连接断开后重新运行命令即可重新同步。

## 配对设备和 SSH

本机同登录、同权限的管理命令无需配对。跨登录或 SSH 访问要求相同 Windows 用户、预先验证 SSH 主机密钥、配置 SSH 非交互登录，并通过设备配对。先在宿主机执行（已经启动的服务需先 `reconsole service stop`）：

```cmd
reconsole service start --allow-ssh
reconsole pair --control --session work
```

电脑显示二维码和八位手输码，二者共用一份两分钟有效、最多五次尝试的邀请。`pair --json` 供其他前端读取。`pair cancel`、重新发码或服务重启都会作废旧邀请。请勿分享屏幕截图或保存邀请日志。

在另一台 Windows 设备上选一个不存在的本地凭据文件，在提示时粘贴扫码内容或输入手输码，不要放进命令行参数：

```cmd
reconsole --ssh user@server --device phone.rckey pair request phone
```

核对设备端返回的 `confirmation`，在宿主机执行 `reconsole devices` 查看待批准的名称、权限和范围，再把下面的 `CHECK` 换成设备上的校验码（不是邀请手输码）：

```cmd
reconsole devices approve phone CHECK
```

之后在设备端复用自己的凭据：

```cmd
reconsole --ssh user@server --device phone.rckey snapshot work
reconsole --ssh user@server --device phone.rckey attach work
```

- 默认仅观察（`list`、`watch`、`info`、`snapshot`）；`--control` 增加交互、分离和缩放；`--manage` 再增加创建、停止和清理会话。按名称限定 `--session work` 后不允许枚举其他会话，只能显式订阅 `watch work`。同名重建仍在授权范围内。输入权等同于以会话用户身份执行命令。
- 宿主机执行 `reconsole devices revoke phone` 撤销设备并断开其交互流，不停止 Agent。设备密钥由客户端 Windows DPAPI 保护。丢失文件需撤销、重新配对。设备授权不限制已经拥有同账号 Shell 的人；如需限制 SSH 登录本身，应在 SSH 服务端单独限制权限。
- 省略 `--ssh`、保留 `--device` 可在本机走相同签名流程。`--service NAME` 必须在两端相同。`--remote D:/Tools/reconsole.exe` 指定与远端服务相同的程序路径，不允许空格或 shell 表达式；`--ssh-config FILE` 选择本地 OpenSSH 配置。
- SSH 仅运行 `reconsole.exe bridge SERVICE`，不分配 PTY、不监听网络端口或转发端口。未配对的旧版桥接客户端不能接入。移动 App 与 WebSocket 尚未提供，[协议和权限说明](docs/architecture.md)。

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
