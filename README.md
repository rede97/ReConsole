# ReConsole

ReConsole 是面向 Shell、TUI 和 AI Agent 的持久终端 Rust SDK。可直接嵌入应用，也可通过 Windows 用户服务在多个客户端之间接管会话。关闭前端、断开 SSH 或停止管理服务，不等于终止会话。重新接入的是同一进程，而不是一份旧日志。

## 在 Rust 应用中嵌入终端

应用只依赖 `reconsole`（源码依赖示例：`reconsole = { path = "../ReConsole/crates/reconsole" }`）。不需要安装服务，也不需要 CLI。在应用可执行文件旁放置可信的同架构宿主。每个会话一个宿主，应用退出后由它持有真实终端。用稳定、独立的命名空间重新打开：

```rust
use reconsole::Runtime;
use std::io::{self, Write};

fn main() -> io::Result<()> {
    let runtime = Runtime::open("my-editor")?;
    let builder = runtime.session("project-a");
    #[cfg(windows)]
    let session = builder.history(256 * 1024).get_or_start("cmd.exe", &["/d", "/q"])?;
    #[cfg(unix)]
    let session = builder.get_or_start("/bin/sh", &[])?;
    let mut tty = session.attach_sized(100, 30)?;
    tty.write_all(b"echo hello\r")?;
    let mut buf = [0; 4096];
    let n = tty.read(&mut buf, 3000)?;
    io::stdout().write_all(&buf[..n])?;
    Ok(()) // 释放交互席位，保留会话
}
```

`Runtime::sessions()` 列举注册，`get()` 只查找；`get_or_start()` 只在未注册时创建。并发创建通过命名空间锁协调，已退出、缺密钥或不可用的注册不会被覆盖。`terminate()` 请求退出；确认 `Status::Exited` 后才能 `forget()`。名称不区分大小写，命名空间不是同一用户下的安全沙箱。应用升级应保留宿主路径、用户和运行目录，Windows 还需保留登录身份及完整性级别。

- Windows：`hosts/reconsole-tty-windows` 生成持久版 `OpenConsole.exe`，支持原生快照、历史分页和活动提示。不要使用仅支持无头 ConPTY 的同名程序，也不要替换系统文件。
- Unix：`hosts/reconsole-tty-unix` 为 Linux 和 macOS 分别生成 `reconsole-pty`。可交互、分离、缩放和接回原进程。当前只提供实时流，不还原断开期间的屏幕；快照和非零历史预算返回 `Unsupported`。这两个平台目前提供 SDK 和宿主，没有独立的服务或 CLI。
- 编写新宿主请看 `cargo doc -p reconsole-tty --no-deps --open` 和[本机协议与权限边界](docs/architecture.md)。`reconsole-tty` 与客户端到服务的 `reconsole-protocol` 是两个不同协议。

### 图形前端和历史分页

`session.attach_view(cols, rows)` 申请一个交互席位，并向宿主请求历史边界和活动提示。每条连接只创建一个 `view.decoder()`；依次将 `view.read_chunk()` 的非空数据交给 `decoder.feed()`，全部读完后调用 `decoder.finish()`。不要把协商后的数据块直接交给 VT 渲染器。

- 只将 `Output::Bytes` 送给终端解析器。`Output::Commit(mark)` 标识已提交的历史边界。用 `view.history_page(mark.generation, mark.next, 128)` 读首个历史页，继续向前时传上一页第一行的 `line_id`。行内样式偏移按 UTF-8 字节计，不是终端列数。代次变化、淘汰和清屏后不可拼接失效页面。
- `Output::Activity(state, initial)` 是应用报告的状态提示。`initial` 为真时只还原显示，不触发新通知。`capabilities()` 仅反映宿主明确同意的功能。
- 历史兼容包 openconsole-rs v0.1.0 和 Unix PTY 不提供上述扩展。客户端仍可通过同一个解码器读取原始 VT。当前 Windows 宿主支持两项扩展，分页需要非零历史预算。`attach()`、`attach_sized()` 和服务的交互协议不插入新帧。

## 为什么让会话独立于窗口

和 Agent 一起编程时，人可以守着一个终端反复输入、查看结果。让多个 Agent 在后台连续工作几小时后，人的问题变成了：**哪些会话需要我，现在从哪里接手，处理完能否直接离开？** 启动命令只是第一步。我们希望人离开时，Agent 能继续运行，图形界面和渲染缓存则可以全部释放，把内存留给任务本身。

**下一代终端应该把更多内存留给 Agent。** 在 Windows 上，[openconsole-rs](https://github.com/rede97/openconsole-rs) 已经维护了原生屏幕和光标。ReConsole 的持久版宿主可以在重连时直接读回屏幕，服务不必为每个后台会话再解析一遍 VT、维护另一份网格。需要回滚时再按会话分配有上限的历史缓冲。

## 构建与部署

[GitHub Releases](https://github.com/rede97/ReConsole/releases) 的 Windows 安装程序、便携包和独立宿主包使用相同架构的持久版宿主及微软许可。使用同一发布页的 `SHA256SUMS` 核对下载文件。

- `reconsole-setup-{x64,arm64}.exe`：仅安装给当前用户，默认目录为 `%LOCALAPPDATA%\Programs\ReConsole`。向导可选择添加到用户 PATH、登录自启动、立即启动和允许配对设备通过 SSH 访问。SSH 默认关闭。不启用自启动时注册禁用的任务，仍可手动启动。
- `reconsole-windows-{x64,arm64}.zip`：解压到可信本地目录。直接执行 `reconsole service start` 即可，不会修改任务计划、PATH 或登录设置。
- `reconsole-tty-windows-{x64,arm64}.zip`：仅含嵌入应用所需的宿主与许可，既不安装也不启动服务。
- `reconsole-tty-unix-linux-{x64,arm64}.tar.gz`：Linux 独立宿主，glibc 2.17 起（CentOS 7 用户态）。
- `reconsole-tty-unix-macos-{x64,arm64}.tar.gz`：macOS 独立宿主。Intel 选 x64，Apple Silicon 选 arm64。两个系统解压后都要保留 `reconsole-pty` 的可执行权限。

安装程序只管理 `default` 实例。升级或完整卸载前，先结束仍在使用这个目录下 `OpenConsole.exe` 的会话（仅分离不够），关闭客户端并停止其他服务实例。在“已安装的应用”中卸载不会删除用户配置和凭据。**如果要保留运行中的会话，只移除登录任务，不要卸载程序文件。**

从源码构建只需克隆 ReConsole。使用 Windows Rust stable 和 MSVC，在仓库根目录执行：

```cmd
cargo build --release --locked
```

`target\release\reconsole.exe` 包含用户级服务和客户端。登录管理工具 `reconsole-login.exe` 是独立的 Cargo 包。只构建运行时用 `cargo build --release --locked -p reconsole-service`，无需任务计划程序 COM 绑定。Cargo 构建不拉取 openconsole-rs、微软 Terminal 或任何子模块，也不下载可执行文件。

**只有运行会话的机器需要宿主。** 将 Windows 独立宿主包中的 `OpenConsole.exe` 放到 `reconsole.exe` 或嵌入应用的同一可信目录。无需 `conpty.dll`、单独的直连 CLI 或常驻终端。仅通过 SSH 连接其他机器的客户端只需 `reconsole.exe` 和系统 OpenSSH。

### 单独构建宿主

`hosts/Cargo.toml` 是独立工作区，有自己的锁文件和 `hosts/target/`。根工作区的 SDK、服务、CLI 均不编译宿主，两个宿主也不需要安装服务。

**Windows**：在独立的 [openconsole-rs](https://github.com/rede97/openconsole-rs) 工程运行 `bash tools/export-core.sh` 导出本机 Core 二进制 SDK。然后在 ReConsole 根目录用同一 Rust、架构和 MSVC 工具链执行（Git Bash，示例为相邻目录）：

```bash
export OPENCONSOLE_CORE_CONFIG="$(cygpath -am ../openconsole-rs/target/core-sdk/core.toml)"
bash packaging/windows/host.sh x64
cp hosts/target/release/OpenConsole.exe target/release/
```

ARM64 原生工具链使用 `arm64`。宿主工程只接收预编译的 Core、资源和清单，不下载或编译原生源码。标准版 `openconsole-rs` 仍只提供无头 ConPTY 入口。

**Linux 和 macOS**：原生开发构建运行 `cargo build --release --locked --manifest-path hosts/Cargo.toml -p reconsole-tty-unix`，将 `hosts/target/release/reconsole-pty` 与使用 `reconsole` SDK 的应用放在一起。

所有 ReConsole Linux 发布程序（含宿主和链接 SDK 的客户端）以 glibc 2.17 为基线。仅 Linux 使用 Zig 和 `cargo-zigbuild`，目标为 `x86_64-unknown-linux-gnu.2.17` 或 `aarch64-unknown-linux-gnu.2.17`。第三方应用也需按此基线链接最终可执行文件；依赖 SDK 不会自动降低系统库版本。见 [Unix 构建与验证](hosts/reconsole-tty-unix/README.md)。

ReConsole 使用[本机协议 v1](https://github.com/rede97/openconsole-rs/blob/v0.1.0/docs/architecture.md)，不是任意同名的 Windows 系统程序。请勿替换系统文件。升级时先在独立目录验证宿主兼容性；已有宿主在退出前仍需保留原安装路径。

**从旧版本升级**：先用原 `rcs.exe service stop` 停止旧服务，保留宿主及注册目录，再换用 `reconsole.exe service start`。历史组合包中的持久宿主仍可接入。原 `openconsole-cli` 的操作改用 `reconsole direct`，独立会话不会自动注册到服务。

### 不经过服务直连 Windows 宿主

```cmd
reconsole direct start shell --namespace editor --history 1MiB --key-file shell.rckey -- cmd.exe /d /q
reconsole direct attach shell --namespace editor --key-file shell.rckey
reconsole direct history shell --namespace editor --key-file shell.rckey --format text
reconsole direct kill shell --namespace editor --key-file shell.rckey
```

`direct` 只连接本机宿主，不经过管理器或 SSH。无密钥模式只检查 Windows 用户、登录和完整性级别；指定 `--key-file` 则额外检查会话密钥。启动时独占创建凭据文件，以后每次连接都要提供同一个文件。使用 `reconsole direct --help` 查看命令。

## Windows 用户登录自启动

`reconsole.exe` 只管理当前运行的服务，不安装、查询或修改系统任务。用同目录的 `reconsole-login.exe` 管理登录设置。便携部署示例（普通用户 `cmd.exe`，无窗口程序用 `start /wait` 等待退出并检查 `%ERRORLEVEL%`）：

```cmd
start "" /wait reconsole-login.exe install
start "" /wait reconsole-login.exe start
start "" /wait reconsole-login.exe status
```

每位用户单独注册任务，使用本人的普通交互令牌，不保存密码，不以 SYSTEM 运行，不需要注册 Windows SCM 服务。触发点是**当前用户登录**，不是无人登录开机。重启系统不恢复旧 Agent。不同用户可以使用相同的实例名。多个实例在两个程序中都用 `--service NAME`，例如 `reconsole-login --service dev install --allow-ssh` 和 `reconsole --service dev dashboard`。

| `reconsole-login` 命令 | 行为 |
| --- | --- |
| `install [--allow-ssh] [--disabled]` | 注册或更新本目录的任务，不立即启动。默认启用任务、仅本地访问；重复安装会按传入选项重新设置。 |
| `start` / `restart` | 使用已注册实例的配置启动或重启。任务启用时受监督；禁用时直接后台启动。 |
| `stop` | 正常停止管理进程，等待启动器退出，不结束宿主，不改变登录设置。 |
| `enable` / `disable` | 启用或禁用登录任务，不改变当前运行状态。 |
| `uninstall` | 只移除登录任务，保留程序文件、当前服务、会话、配置和凭据。 |
| `status` | 同时显示实际运行状态、任务名称、启用状态、配置路径和下次启动的 SSH 设置。 |

配置位于 `%USERPROFILE%\.reconsole\service-<实例名>.json`，默认实例为 `service-default.json`。修改 `{"allow_ssh":false}` 后执行 `reconsole-login restart` 生效。管理进程异常退出时，启动器分别等待 1、2、4 秒再试；稳定运行一分钟后重置计数。正常停止不触发恢复。

`reconsole service start [--allow-ssh]` 和 `reconsole service run [--allow-ssh]` 分别为独立后台和前台启动，不读取登录配置，也不受监督。`reconsole service status --json` 返回 `service`、`running`、`pid` 和 `allow_ssh`。服务管理操作仅供本机所有者，不能通过 `--device` 或 `--ssh` 调用。

便携版原地升级可先 `reconsole-login stop`，只替换同目录的 `reconsole.exe` 和 `reconsole-login.exe`，再 `reconsole-login start`。保留仍在使用的 `OpenConsole.exe` 和会话目录。已有计划任务沿用原路径；迁移目录前先从原目录移除任务。

## 管理会话

直接运行 `reconsole` 查看常用命令和示例。`reconsole start --help`、`reconsole help pair`、`reconsole service start --help` 查看各级参数。连接选项可以放在子命令前后；`start` 必须用 `--` 分隔程序及其参数，之后的 `--help`、`--json` 等选项原样交给程序。

交互终端默认显示易读结果：`list` 显示会话表，`info NAME` 显示详细状态，`snapshot NAME` 直接显示屏幕文本。需要完整数据时用 `reconsole list --json` 或 `reconsole --json info NAME`。重定向或管道中的普通查询和操作仍返回单行 JSON。`pair` 邀请默认保留二维码，机器读取请显式加 `--json`。`watch` 始终输出 JSON Lines；`attach` 使用终端字节流，`dashboard` 为交互界面。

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

### 多会话仪表盘

```cmd
reconsole dashboard
reconsole --service dev dashboard coding
reconsole --ssh user@server --device phone.rckey dashboard coding
```

在交互式控制台中打开列表。浏览时只订阅一条 `watch`，不接管会话、调整后台网格或读取屏幕。省略名称查看全部会话；限定会话的设备必须指定获准的名称。将结果交给脚本时用 `watch`，不要重定向 `dashboard`。

- **↑ / ↓** 或 **j / k** 选择，**PgUp / PgDn** 翻页，**Home / End** 跳到首尾。底部显示选中会话的宿主 PID、网格和累计 VT 输出。窄窗口每个会话占两行。
- **Enter** 接入选中的 `detached` 会话，等同于用相同的服务、SSH 和设备参数执行 `attach NAME`，应用网格会跟随当前终端。不会抢占其他客户端。只读设备需要另获控制权，接入失败会留在列表。
- 交互时按 **Ctrl+]** 分离并返回仪表盘，后台程序继续运行。程序退出或连接被释放时也会返回。列表保留筛选条件，并尽可能保持原来的选择。交互时其他按键由终端应用处理。
- **F** 切换全部与需关注的会话（错误、命令失败、暂停或暂不可用）。`CONNECTION`、`ACTIVITY` 和 `COMMAND` 分别是连接状态、应用提示和命令状态。`n/a` 表示宿主没有提供活动指标，不等于空闲。
- `VT/s` 为最近约一秒的输出速率，`LAST` 是距上次输出的时间，客户端根据采样值本地计时。`never` 表示还没有输出。静默不代表任务已结束。
- 订阅断线后清空旧列表，按 **R** 重新连接并获取完整列表。订阅授权拒绝或撤销会退出。在列表中按 **Q**、**Esc** 或 **Ctrl+C** 关闭，不影响后台会话。

## 配对设备和 SSH

本机同登录、同权限的管理命令无需配对。跨登录或 SSH 访问要求相同 Windows 用户、预先验证 SSH 主机密钥、配置 SSH 非交互登录，并通过设备配对。先在宿主机执行（已经启动的服务需先 `reconsole service stop`）：

```cmd
rem 以下为独立启动；受管实例改用 reconsole-login install --allow-ssh 和 reconsole-login restart
reconsole service start --allow-ssh
reconsole pair --control --session work
```

电脑显示二维码和八位手输码，二者共用一份两分钟有效、最多五次尝试的邀请。`pair --json` 供其他前端读取。`pair cancel`、重新发码或服务重启都会作废旧邀请。请勿分享屏幕截图或保存邀请日志。

在另一台 Windows 设备上选一个不存在的本地凭据文件，在提示时粘贴扫码内容或输入手输码，不要放进命令行参数：

```cmd
reconsole --ssh user@server --device phone.rckey pair request phone
```

核对设备端返回的 `confirmation` 和 `fingerprint`，在宿主机执行 `reconsole devices` 查看待批准的名称、公钥指纹、权限和范围，再把下面的 `CHECK` 换成设备上的校验码（不是邀请手输码）。指纹来自设备公钥，不是 SSH 主机指纹或硬件序列号。

```cmd
reconsole devices approve phone CHECK
```

之后在设备端复用自己的凭据：

```cmd
reconsole --ssh user@server --device phone.rckey snapshot work
reconsole --ssh user@server --device phone.rckey attach work
```

- 默认仅观察（`list`、`watch`、`dashboard`、`info`、`snapshot`）；`--control` 增加交互、分离和缩放；`--manage` 再增加创建、停止和清理会话。按名称限定 `--session work` 后不允许枚举其他会话，只能显式订阅 `watch work` 或 `dashboard work`。同名重建仍在授权范围内。输入权等同于以会话用户身份执行命令。
- 宿主机执行 `reconsole devices revoke phone` 撤销设备并断开其交互流，不停止 Agent。设备密钥由客户端 Windows DPAPI 保护。丢失文件需撤销、重新配对。设备授权不限制已经拥有同账号 Shell 的人；如需限制 SSH 登录本身，应在 SSH 服务端单独限制权限。
- 省略 `--ssh`、保留 `--device` 可在本机走相同签名流程。`--service NAME` 必须在两端相同。`--remote D:/Tools/reconsole.exe` 指定与远端服务相同的程序路径，不允许空格或 shell 表达式；`--ssh-config FILE` 选择本地 OpenSSH 配置。
- SSH 仅运行 `reconsole.exe bridge SERVICE`，不分配 PTY、不监听网络端口或转发端口。未配对的旧版桥接客户端不能接入。移动 App 与 WebSocket 尚未提供，[协议和权限说明](docs/architecture.md)。

### SSH 按需启动（Windows，可选）

**升级注意**：已批准设备现在按用户配置文件和实例保存于 `%USERPROFILE%\.reconsole\services\service-<实例名>\devices`，不再随 SSH 登录 SID 改变。旧版按登录保存的授权不会自动合并，避免把已在另一登录撤销的公钥重新放行。请使用新的设备文件重新配对。宿主会话和凭据仍绑定原登录。

使用独立的服务实例，先在服务器上通过 `service start --allow-ssh` 完成配对、批准并停止空服务；然后在同一目录执行：

```cmd
start "" /wait reconsole-login.exe ssh-enable
start "" /wait reconsole-login.exe ssh-status
```

非默认实例在两个程序中都加 `--service NAME`。这不安装任务、不配置 OpenSSH、不需要管理员权限。需要同目录的 `reconsole.exe`、`reconsole-login.exe` 和 `OpenConsole.exe`。用新版客户端照常执行 `reconsole --ssh user@server --device phone.rckey list`。服务不存在时，桥接先验证签名和请求权限，再按需启动；运行中仍需独立认证。不要同时为同一实例配置登录自启。仅运行桌面服务时不需要开启此选项。

- `ssh-disable` 禁止后续冷启动，不撤销设备、不停止当前进程。仅按需启动的管理器在没有任何注册和连接约 30 秒后自动退出。结束远程会话后记得 `forget`；有注册时不会自动放弃原登录。设备管理仍限管理器所在登录的本机所有者。
- 监督器在原 SSH 登录下恢复异常退出的管理器。Windows 作业策略不允许独立进程时冷启动失败；不会改用 SYSTEM、无密钥管道或其他账户。原登录彻底结束、宿主退出、系统重启都不能复活进程。按需启动不会接管另一个桌面登录中的宿主。

## 图形客户端

[ConView](https://github.com/rede97/conview) 是独立的 GPL-3.0-or-later 单窗口客户端，使用 CPUI 在 CPU 上绘制。`conview start work --runtime projects -- cmd.exe /d` 使用 SDK 注册命名会话；`conview attach work --runtime projects` 在相同部署目录重新接管。两者均无需管理服务。不使用 `--runtime` 时走 Windows 直连，默认不登记到服务；带外部密钥的会话须明确指定 `--key-file`。安装、字体、快捷键与窗口交互见 [ConView 使用说明](https://github.com/rede97/conview#readme)。

## 验证

```cmd
cargo fmt --check
cargo check --release -p reconsole-service -p reconsole-login
cargo test --release -p reconsole -p reconsole-tty -p reconsole-service -p reconsole-login -p reconsole-protocol
```

设置 `RECONSOLE_TEST_HOST` 为平台宿主的绝对路径，再执行真实多进程重连测试。在 Linux 和 macOS 上另执行 `cargo test --manifest-path hosts/Cargo.toml --release --locked -p reconsole-tty-unix --test pty`。Windows 独立宿主测试需要把新构建的 `reconsole.exe` 复制到 `hosts/target/release/`，并执行 `cargo --config "$OPENCONSOLE_CORE_CONFIG" test --release --locked --manifest-path hosts/Cargo.toml -p reconsole-tty-windows`。

```cmd
cargo test --release -p reconsole --test smoke -- --ignored --nocapture
```

### 制作 Windows 发布包

先构建 Release 并配置 `OPENCONSOLE_CORE_CONFIG`，在 Git Bash 下运行 `bash packaging/windows/package.sh x64` 或 `bash packaging/windows/package.sh arm64`。需要 Inno Setup 6.5+ 和系统 `tar.exe`；可用 `ISCC` 指定编译器、`RELEASE_DIR` 指定对应架构的 Rust 产物目录。脚本校验三个程序的 PE 架构，输出到 `target/dist/`。

[Windows 工作流](.github/workflows/windows.yml) 使用变量 `OPENCONSOLE_CORE_SDK_RUN` 指定可信的 openconsole-rs Windows 构建运行编号，读取其中的 `core-sdk-x64`、`core-sdk-arm64`。SDK 过期或编译器变更时需重新导出。未设置时普通 CI 只验证客户端和旧版兼容性，发布标签则拒绝打包，不会把旧宿主冒充为当前版本。推送匹配工作区版本的 `v<版本>` 标签时同时运行 [Unix 工作流](.github/workflows/unix.yml)，Linux 和 macOS 各自的 x86_64、ARM64 构建和测试全部通过后才发布二进制和 `SHA256SUMS`。

### Rust 库发布

发布 `reconsole`、`reconsole-tty`、`reconsole-platform-windows`、`reconsole-protocol` 四个库，首版 `0.1.0`，最低 Rust 1.89，edition 2024。两个宿主、服务和登录工具仅分发应用，不发布到 crates.io。使用 Cargo 1.90 或更新的稳定版，运行 `bash packaging/crates.sh` 在不上传的情况下检查四个包。未提交的工作树可用 `bash packaging/crates.sh dry-run --allow-dirty` 演练，正式发布不接受此选项。

- 首次发布：先在干净的版本标签签出中完成演练，确认同版本持久宿主包已可下载。在可信本机用 `cargo login` 登录 crates.io，不要把令牌写入仓库。执行 `bash packaging/crates.sh publish` 按依赖顺序发布四个库。已有版本不能覆盖；中途失败先核对已发布版本，不要盲目重发。
- 后续版本：为每个库配置 [Trusted Publishing](https://crates.io/docs/trusted-publishing)，仓库 `rede97/ReConsole`，工作流 `crates.yml`，环境 `crates-io`。在 GitHub 为环境设置审批人和标签限制。选择匹配版本的 `vX.Y.Z` 标签手动运行 **Rust crates** 工作流并勾选发布；默认只演练。没有设置受信发布时不能通过该流程上传。
- 升级工作区版本时同步调整各内部依赖的版本要求。Rust 包版本和宿主本机协议版本彼此独立；不要用标准无头 `OpenConsole.exe` 替代持久宿主。

## Rust 库许可

本项目的 Rust 库可由使用者选择 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。外部宿主和依赖保留各自许可。

## 上游许可

另行分发 `OpenConsole.exe` 或其他 Microsoft Terminal 衍生代码时，请保留相应的[微软 MIT 许可](LICENSE-Microsoft-Terminal)和版权声明。
