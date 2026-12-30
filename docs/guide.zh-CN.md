# ReConsole 使用指南

[中文首页](../README.zh-CN.md) · [会话管理](#会话管理) · [安装与卸载](#安装与卸载) · [远程接入](#远程接入) · [Rust SDK](#rust-sdk) · [从源码构建](building.md)

Windows 管理器应从普通权限的桌面会话启动。使用同一账户通过 SSH 登录后，即使 Shell 已提权，也可以直接运行 `reconsole service status`、`reconsole list` 和 `reconsole ps`。先用 `where.exe reconsole` 确认 CLI 和管理器来自同一目录。更改用户 PATH 后请重新登录 SSH。

同一账户下中等及以上完整性级别的本机程序都能管理实例，包括停止服务。通过 `--ssh` 发出的桥接请求仍不允许管理服务。已提权的 Shell 不能直接启动管理器。

以下命令以普通用户运行。没有指定 `--service` 时，实例名为 `default`。在 Linux 上，可将 Windows 示例中的 `cmd.exe /d /q` 换为 `/bin/sh`；终端快照、输出回滚和串口仅适用于 Windows。

## 服务实例

同一账户的同一实例名只运行一个管理器，名称不区分大小写。用 `reconsole --service lab service start` 创建独立的 `lab` 实例，之后的命令也要带上 `--service lab`。单文件版、完整包与图形客户端共用这条规则；要并行运行两套服务，请使用不同的名称。会话名称只需在所属实例内唯一。

管理器停止会断开客户端，不会请求宿主结束程序。恢复服务时使用原有账户、运行环境和实例名。请勿删除正在使用的 `manager.lock`；是否运行由操作系统的文件锁决定，而不是由文件是否存在决定。

## 会话管理

**一次启动一个实例，一种启动方式一条历史。** 不指定 `--name` 时，ReConsole 为每次启动分配独立名称。即使在同一目录同时打开五个相同的 Shell，也只会有一条最近启动记录。`ps` 查看正在运行的实例，`attach NAME` 接回其中一个，`recent run` 则新开一个，不接管已有连接。

```sh
reconsole run -it -w D:/projects -- cmd.exe /d /q
reconsole run -d --no-recent -- cmd.exe
reconsole recent --json
reconsole recent run -it ID
reconsole recent run -d ID
reconsole recent rm ID
reconsole recent clear
```

- **普通实例**：分离后继续运行。程序自行退出或 `stop` 后，ReConsole 确认宿主退出才自动清理注册和凭据。服务停机期间退出的实例会在下次启动管理器或打开同一 SDK 命名空间时清理。通信失败和凭据缺失不等于退出。
- **最近启动**：由服务端按账户和服务实例保存，最多 100 项、8 MiB，最近使用的在前。只比较初始绝对目录与完整命令数组（包括程序、参数顺序、空参数），不按标签标题、PID 或当前 Shell 目录区分。重放会新建会话并使用服务当前的回滚设置。`ID` 是列表提供的稳定标识，不是序号。删除或清空历史不影响任何运行中的会话。
- **隐私**：`--no-recent` 不写入或更新最近启动，不影响会话注册，也不删除已有历史。历史不保存环境变量、宿主密钥或终端输出，**但会保存命令参数，不要把密码或令牌放在命令行里**。`--history` 只控制输出回滚，与启动历史无关。
- **远程**：`reconsole --ssh user@server --client laptop recent --json` 读取远端服务的列表。其他 `recent` 命令可使用相同连接参数，客户端无需维护副本。

### 终端回滚

`reconsole history` 查看当前服务的默认行数。`reconsole history --rows 10000` 修改默认值。远端可用 `reconsole --ssh user@host --remote reconsole --service default history --rows 10000`。范围 0–100,000 行，默认 10,000；设为 0 可关闭宿主回滚。每个服务独立设置，不需要重启管理器。已运行的会话不会改变。

宿主只保留从主屏滚出的行，不录制应用重绘、光标移动和窗口缩放。历史行按滚出时的宽度保存；调整大小不会重新生成旧历史。每个会话默认有 16 MiB 内存保护，达到行数或内存上限时先移除最早的行。关闭客户端后宿主继续记录，重新接入先恢复当前屏幕，图形客户端向上滚动时再按需读取。备用屏与程序内的历史由应用管理，进程结束后宿主历史不再保留。

### 共享启动配置

把常用程序和参数保存为配置，每次启动时再选择目录。Windows 串口配置保存波特率、帧格式、流控和模式，不绑定 COM 号。配置由主机按账户和服务实例保存，在 SDK 与命令行间共享，可通过本机或SSH 桥接访问。

图形客户端可通过[启动器请求](../crates/reconsole-protocol/README.md#shared-profiles)获取登录 Shell、主目录和已安装的程序。Linux 优先使用账户设置的 Shell，不可用时使用 `/bin/sh`。这些建议不会写入 `reconsole profile`。Linux PTY 在首次接入时可交付启动后 5 秒内、最多 16 KiB 的初始输出，超时或超量时丢弃整个前缀。

重新接入 Linux 会话时，宿主先恢复当前标题、可见屏幕、光标、鼠标上报和输入模式，再转发实时输出。普通屏幕上的程序即使不主动重绘，也能恢复当前画面。对于 `btop` 等全屏程序，即使窗口大小没有变化也会通知前台任务重绘，不会向程序发送按键。不会回放离线期间的原始输出或剪贴板命令。升级前启动的会话沿用原宿主，需新建会话才能使用新版恢复功能。

```sh
reconsole profile add Work -- cmd.exe /d /q
reconsole profile run -it Work -w D:/projects
reconsole profile add Board --serial --baud 115200 --mode term --flow none
reconsole profile add Sensor --serial --mode log --input echo --enter lf --newline crlf --vt off
reconsole profile run -d Board --port COM5
reconsole profile
reconsole profile update Work -- cmd.exe /d
reconsole profile rename Work Shell
reconsole profile rm Shell
```

`term`、`log`、`at` 是串口预设。启用 VT 时由终端处理按键、回车和输出，保留原始 CR、LF 和控制序列。关闭 VT 后使用纯文本，才可分别设置输入方式、回车和输出换行。两者都可回看历史和重新接入。

`profile run` 每次新建独立实例。最近启动只保存展开后的程序与初始目录，或设备名与完整串口参数，不保存配置别名。重命名、修改或删除配置不影响历史重放，也不改变运行中的会话。配置名不区分大小写，不能覆盖同名配置。不要在参数中保存凭据。详见[命令行选项](../crates/reconsole-service/README.md#共享启动配置)。

### 保留可重启的具名会话

指定 `--name work` 时，即使程序退出，也会保留原启动定义，适合固定工作区和脚本。新建具名会话默认也会更新最近启动；`--no-recent` 的选择随该定义保留。旧注册继续作为具名会话使用，不自动导入历史。`recent rm` 和 `forget` 分别操作历史和具名注册，互不替代。

| 你想做什么 | 命令 | 程序已经退出时 |
| --- | --- | --- |
| 继续工作，必要时重新启动 | `reconsole open work` | 按原配置重建并接入 |
| 只接回原进程 | `reconsole attach work` | 提示如何重建，不执行程序 |
| 释放交互连接 | `reconsole detach work` | 提示已无连接可分离 |
| 在后台重新运行 | `reconsole start work` | 重建但不接入；运行中则拒绝。也可用 `restart` |
| 结束程序 | `reconsole stop work` | 注册仍保留 |
| 释放名称 | `reconsole rm work` | 删除注册和凭据；运行中则拒绝。也可用 `forget` |

`run` 创建新注册。`-d` 让程序在后台运行，`-it` 立即接入交互终端，两者必选其一。`-w` / `--cwd` 指定工作目录。可用 `--history` 单独覆盖本次启动的内存保护值（字节、KiB 或 MiB，最大 64 MiB，0 关闭），行数仍受服务设置限制。`--` 后的参数原样交给程序。

`start` 和 `open` 复用最初的程序、参数、工作目录和历史预算（旧注册未保存预算时为 0）。它们不会恢复已退出进程的变量或历史，也不会抢占已有连接。注册损坏、密钥缺失或宿主不可用时不会重建。启动失败后可修复原目录或程序再重试。旧脚本中创建会话的 `start NAME -- PROGRAM` 请改为 `run -d --name NAME -- PROGRAM`。`service start` 和 `direct start` 不变。

`reconsole service stop` 只停止管理服务，不终止会话。在同一用户、登录和服务实例下重新启动管理器，可以继续接入存活的宿主。**这不等于跨 Windows 注销或系统重启恢复会话。**

### 在指定目录启动

本机允许相对路径，远端请传**服务器上的绝对路径**。先查目录再创建，已有进程的工作目录不会被改变。

```sh
reconsole fs roots
reconsole fs home
reconsole fs ls /srv --limit 50 --json
reconsole fs stat "/srv/my project"
reconsole run -it --name build -w "/srv/my project" -- /bin/bash
```

查看远端时，在子命令前加上相同的连接参数，例如 `reconsole --ssh alice@server --remote reconsole --client laptop fs home`。CLI 和 GUI 可以用 [目录查询接口](../crates/reconsole-protocol/README.md#directory-picker) 逐页选取 `path`，直接传给 `-w`。只列目录，不读取文件内容、不跟随符号链接或 Windows 重解析点；Windows 只接受本地卷路径。

### 主机实时信息

用 `reconsole status-watch` 查看本机实例，或用 `reconsole --ssh user@host --service lab status-watch` 查看远端实例。每行是一份完整 JSON，包含系统、CPU、物理内存、各 GPU、管理器运行时间和活动会话统计。按 Ctrl+C 结束。它不是 `service status`，也不改变普通 `watch` 的输出。

仅在状态页打开时订阅；客户端共享约一秒一次的采样。字段不可用或尚未形成有效采样区间时显示未知，而非零。内存和显存以字节计，利用率为百分比。旧服务不支持 `status` 时，只停用这个页面。

### 只看状态，不接管输入

```cmd
reconsole ps
reconsole ps -a
reconsole ps -q
reconsole inspect work
reconsole snapshot work
reconsole watch
```

`ps` 只列出运行中的会话，`ps -a` 和 `list` 还包含已退出的具名注册及暂不可用的注册，不包含启动历史。`-q` 仅输出名称，每行一个，可与 `-a` 组合。`info work` 显示摘要，`inspect work` 输出完整 JSON。要在脚本中读取列表，使用 `ps -a --json`。

GUI 可以订阅一条 `watch` 流获取全部会话的状态；只关注指定会话时使用 `watch work`。CLI 逐行输出 JSON。第一条 `initial` 是完整基线，后续 `change` 只包含变化的 `sessions` 和移除的名称 `removed`。`exited` 表示注册仍在。重新连接时丢弃旧基线。Rust 客户端可以直接使用 [状态订阅接口](../crates/reconsole-protocol/README.md#watch) 合并事件，不必启动终端界面。[协议示例](architecture.md#状态订阅已实现)

Windows 上，GUI 还可用 [observe 接口](../crates/reconsole-protocol/README.md#observe) 持续只读查看所选会话的当前屏幕，即使别的客户端正在输入。`watch` 仍只报告状态；`reconsole snapshot work` 仍是单次读取。观察流不支持输入或调整大小，也不会抢占交互连接。

使用该接口或按宿主 PID 接入（`attach_for`）前，请在服务器上同时升级管理器和 SSH 桥接程序（同一个 `reconsole.exe`）；旧管理器会拒绝新操作。手动部署时先执行 `reconsole --service NAME service stop`，替换管理程序后执行 `reconsole --service NAME service start`。不用替换正在运行的 `OpenConsole.exe`，也不用重建会话。

支持[终端下行压缩](../crates/reconsole-protocol/README.md#compressed-terminal-output)的客户端可在 SSH 接入时请求 Zstd。只更新桥接程序不会让旧管理器获得此能力。以每条通道的握手和接入应答为准；未请求压缩的客户端仍收到原始格式。无需升级终端宿主。

会话列表、历史分页、屏幕快照及 `watch`、`observe` 的订阅事件可单独使用 [Zstd 逐帧压缩](../crates/reconsole-protocol/README.md#compressed-json-frames)。客户端在当前 SSH 通道协商到 `zstd_frames` 后，可在对应请求中加入 `"accept_zstd":true`。桥接程序只压缩至少 1 KiB 且压缩后更小的内容；订阅确认和心跳不变。旧管理器未提供此能力时省略该字段即可，旧桥接程序仍可返回原始数据。无需更改 SSH 配置。

## 安装与卸载

**每位用户独立安装、独立运行。** 不需要以管理员身份运行 ReConsole，也没有一个以 SYSTEM 身份替所有人执行命令的进程。Alice 和 Bob 可以各自选择版本、设置和会话名称。

### Windows

在 [GitHub Releases](https://github.com/rede97/ReConsole/releases) 选择安装包或完整便携包。Intel 和 AMD 的 64 位电脑选 `x64`，Windows on ARM 选 `arm64`。用同一发布页的 `SHA256SUMS` 核验下载。若尚无对应构建，见[源码构建](building.md)。

| 部署方式 | 文件 | 用法 |
| --- | --- | --- |
| 当前用户安装 | `reconsole-setup-{x64,arm64}.exe` | 默认安装到 `%LOCALAPPDATA%\Programs\ReConsole`，自动加入当前用户的 `PATH`。登录自启和立即启动可选。远程连接使用系统 SSH 认证，安装程序不会开启系统 SSH 服务。 |
| 完整便携包 | `reconsole-windows-{x64,arm64}.zip` | 解压到可信目录，执行 `reconsole service start`。不自动添加启动项或修改 PATH。 |

两种包都包含 `reconsole.exe`、`luncher.exe` 和持久版 `OpenConsole.exe`，无需另行下载组件。嵌入应用只需将对应架构的宿主及微软许可放在应用旁。不要替换 Windows 系统文件。

**升级或卸载前**，先用 `reconsole list` 找出需要保留的任务。仅分离不会释放宿主程序文件。等任务完成或有意结束会话后，关闭客户端，停止使用同一目录的其他实例，再运行升级包或从 Windows「已安装的应用」卸载。

安装包只管理 `default` 实例。在「任务管理器 → 启动应用」中可开关 **ReConsole**，下次登录生效。卸载会停止默认管理器、移除它注册的启动项和安装器添加的 PATH 条目，保留用户配置和 SSH 密钥。

从旧版安装包原地升级时，安装器会迁移本目录的登录启动项，或核验旧启动器并移除原计划任务。便携版若注册过 `luncher.exe`，先用旧版 `luncher.exe stop` 停止管理器及常驻启动器，再原地替换文件并重新执行 `luncher.exe install`。更早的计划任务版本请先用旧目录的 `reconsole-login.exe stop` 和 `reconsole-login.exe uninstall` 清理。删除便携版前先停止管理器、移除自启设置并确认宿主退出。

<details>
<summary><strong>什么时候需要 luncher.exe？</strong></summary>

`luncher.exe`（Cargo 包 `reconsole-launcher`）负责当前用户的登录启动和配置。它无窗口启动 `reconsole.exe`，确认服务就绪后就退出。日常管理会话、手动启动服务和已授权的 SSH 冷启动都不依赖常驻启动器。

在 `cmd.exe` 中使用 `start /wait` 等待工具退出并检查 `%ERRORLEVEL%`：

```cmd
start "" /wait luncher.exe status
start "" /wait luncher.exe install
start "" /wait luncher.exe start
```

- `install [--disabled]` 注册或更新登录配置，不立即启动。`enable` / `disable` 添加或移除当前用户的启动项，不保存密码。`status` 的 `startup_entry` 表示已注册的启动项名称，是否允许它运行以任务管理器为准。
- `start` / `stop` / `restart` 管理的是服务，**不是 Shell**。管理器异常退出后不会自动重启。在原 Windows 登录中用 `luncher.exe start` 按已保存的设置重新启动服务，即可管理仍存活的宿主。
- `uninstall` 移除桌面启动注册，不停止已有会话，也不删除程序。
- 两个程序都接受 `--service NAME`。配置位于 `%USERPROFILE%\.reconsole\service-<实例名>.json`。手动执行 `reconsole service start` 或 `service run` 不读取登录配置。

</details>

### Linux

**快速安装单文件版**：查看[用户安装脚本](../packaging/linux/install-single.sh)或使用[跨平台 Agent 部署提示词](deploy-agent.md)。

```bash
curl -fL https://raw.githubusercontent.com/rede97/ReConsole/main/packaging/linux/install-single.sh -o install-single.sh
bash install-single.sh
```

如需指定版本，用 `bash install-single.sh --version vX.Y.Z`。替换手工安装的旧文件时先确认路径、运行中实例与回滚方案，再传 `--replace`。请重新登录并从客户端检查 `ssh HOST 'command -v reconsole'`。旧发行版可能需要升级才能使用自动启动和新客户端协议。

**手动安装**：从 [Releases](https://github.com/rede97/ReConsole/releases) 下载 `SHA256SUMS` 和对应架构的一个文件。两种版本都要求 glibc 2.17+，都提供管理服务、CLI 和 SSH 桥接。以下以 x64 为例，在下载目录用普通用户运行，不要用 `sudo`。确认校验通过后再继续。

| `uname -m` | 单文件 | 完整包，含安装器和独立 SDK 宿主 |
| --- | --- | --- |
| `x86_64` | `reconsole-linux-x64-single` | `reconsole-linux-x64.tar.xz` |
| `aarch64` | `reconsole-linux-arm64-single` | `reconsole-linux-arm64.tar.xz` |

**单文件**是可直接执行的 ELF，不用解压，也不用另放 `reconsole-pty`。校验后可重命名为 `reconsole`。下面用单独的 `solo` 实例和目录，能与完整包的 `default` 实例同时运行：

```bash
grep '  reconsole-linux-x64-single$' SHA256SUMS | sha256sum -c -
mkdir -m 700 reconsole-single
mv reconsole-linux-x64-single reconsole-single/reconsole
cd reconsole-single
chmod +x reconsole
./reconsole --service solo service start
./reconsole --service solo run -d --name work -- /bin/bash
./reconsole --service solo service stop
./reconsole --service solo service start
./reconsole --service solo attach work
```

每个会话仍有独立的宿主进程，停止管理器不会结束 Shell。按 **Ctrl+]** 分离，或输入 `exit` 结束 Shell，再用 `./reconsole --service solo rm work` 删除已退出的注册。用 `./reconsole --service solo service stop` 停止管理器。单文件不安装自启单元，也不会把凭据和注册写进程序文件。需要登录自启或在应用旁部署 `reconsole-pty` 时选完整包。

**完整包**包含 `reconsole`、`reconsole-pty`、用户单元和安装卸载脚本。可直接在解压目录运行 `./reconsole service start`，也可按下列步骤安装：

```bash
grep '  reconsole-linux-x64\.tar\.xz$' SHA256SUMS | sha256sum -c -
mkdir reconsole-dist
tar -xJf reconsole-linux-x64.tar.xz -C reconsole-dist
./reconsole-dist/install.sh
export PATH="$HOME/.local/bin:$PATH"
reconsole service status
reconsole run -it --name work -w "$HOME" -- /bin/bash
```

- **默认**：安装到 `~/.local/lib/reconsole/`，入口在 `~/.local/bin/`。启用并启动 `reconsole@default.service`。用 `systemctl --user restart reconsole@default.service` 重启管理器，已运行的 PTY 在独立作用域中继续运行。
- **按需或便携**：`--no-enable` 安装单元但不启动、不启用。没有可用的 systemd 用户管理器时可用 `--portable`，之后手动 `reconsole service start`。这不是注销保活机制。glibc 兼容不代表旧发行版具备现代 systemd 用户服务功能。
- **不修改命令目录**：如果 `~/.local/bin` 已有同名程序或允许其他用户写入，首次安装加 `--no-link`。改用 `~/.local/lib/reconsole/current/reconsole`，或把 `~/.local/lib/reconsole/current` 加到个人 PATH。无需放宽权限。
- **升级**：重新解压新包并用原选项安装，不要覆盖正在使用的宿主。保留旧目录，记录回滚路径。
- **卸载**：先处理所有活跃会话和其他实例，再运行 `~/.local/lib/reconsole/current/uninstall.sh`。仅分离不算退出。保留用户配置和旧版本目录，不改系统 SSH 或 linger。

### macOS

嵌入应用从 `reconsole-tty-unix-macos-{x64,arm64}.tar.gz` 取出 `reconsole-pty`，放到应用旁并保留可执行权限。Linux 嵌入应用从完整包提取同名文件即可。它由 SDK 启动，不是独立管理服务。

## 远程接入

SSH 验证服务器和登录账户，不需要额外的配对步骤。**登录为 Alice，就只能通过桥接访问 Alice 的服务；同一账户下所有会话均可管理。** 旧设备权限不再生效。升级时请同时更新客户端、远端桥接和管理器。

SSH 登录之后必须通过 ReConsole v2.0 协议握手。软件发布版本不参与兼容判断。主协议版本不同或旧服务不支持握手时拒绝接入，请更新较旧的一端；远端升级后须重启对应管理器。次版本不同仍能连接，只使用共同支持的功能。原来已启动的终端宿主不必为此重启。

被访问的账户需要一个可用的 SSH 登录环境，并且非交互命令能运行 `reconsole`。第一次有效的桥接请求会自动启动尚未运行的服务；不需要管理员权限，也不必预先启动管理器。

```sh
# 客户端：先核对主机指纹
reconsole --ssh user@server --client laptop ps
reconsole --ssh user@server --client laptop attach work

# 可选：首次成功登录后安装自己的 SSH 公钥
reconsole --ssh user@server ssh-key install ~/.ssh/id_ed25519.pub
```

只上传自己的 `.pub`，私钥留在客户端。安装的公钥可用于登录整个 SSH 账户，不限于 ReConsole；后续仍由 SSH 验证，是否接受该密钥取决于服务端配置。删除授权请从该账户的 `~/.ssh/authorized_keys` 移除相应公钥。主机执行 `reconsole clients` 可查看活动连接；客户端名称、程序和平台由对端报告，不能作为授权依据。

跨平台时 Linux 主机可指定 `--remote reconsole`，Windows 主机可指定 `--remote reconsole.exe`。

两端使用相同 `--service NAME`。远端程序不在 PATH 时可指定 `--remote D:/Tools/reconsole.exe`，路径不能含空格或 Shell 表达式。`--ssh-config FILE` 指定本地 SSH 配置。

### Linux：SSH 启动与断线保活

用 `ssh user@host 'command -v reconsole'` 检查非交互 SSH 能否找到程序。如果只有交互终端能找到，请检查 `~/.bashrc` 是否在配置 PATH 前提前返回。管理器优先在 systemd 用户服务中运行。没有注册或活动连接时，自动启动的管理器空闲约 30 秒退出。

**断开一个连接不等于最后一次注销。** 如果这是账户的最后一个登录，系统可能停止整个用户管理器并回收运行目录。需要无人登录时仍能保活，请按主机策略显式启用 `loginctl enable-linger "$USER"`，用 `loginctl show-user "$USER" -p Linger` 检查。此设置影响该用户的全部服务，安装器不会修改。没有可用的 systemd 用户管理器时，能否在最后一次注销后保活取决于系统会话策略。[部署与生命周期](architecture.md#linux-用户服务部署设计)

### Windows：首次 SSH 请求自动启动

`reconsole.exe bridge` 在需要时直接启动管理器，不依赖 `luncher.exe`，不会安装 SSH 服务或添加登录启动项。托管会话的机器仍须部署持久版 `OpenConsole.exe`。

在客户端，可以直接通过独立的 SSH 连接创建并接入会话：

```cmd
reconsole --ssh user@server --client laptop run -d --name work -- cmd.exe /d /q
reconsole --ssh user@server --client laptop attach work
```

第一条命令结束后，SSH 通道已关闭，管理器和宿主仍在运行。Windows 必须允许新管理器脱离 SSH 作业；若主机策略禁止脱离，冷启动将失败。普通的 `ssh host reconsole service start` 不是这一保活机制。

**断开 SSH 和管理器崩溃不同。** 连接断开不影响独立运行的管理器。若管理器本身崩溃，下一个获准的请求可以启动新管理器，但新 SSH 登录不能直接接管旧登录下的宿主。需要长期保留桌面会话时，建议使用桌面登录启动。

桥接在已登录的账户下验证请求格式，管理器检查本机 IPC 身份。没有注册和活动连接时，按需启动的管理器空闲约 30 秒后退出；已退出但未 `forget` 的注册仍然计数。

> [!CAUTION]
> 终端输入等同于以该用户身份执行命令。请用系统 SSH 的账户和密钥策略管理访问。[安全模型](architecture.md#ssh-账户与客户端身份)

## Rust SDK

在编辑器或其他 Rust 应用中嵌入持久终端，只需从 [crates.io](https://crates.io/crates/reconsole) 添加 `reconsole`，不必安装管理服务。最低 Rust 版本为 1.89。

```sh
cargo add reconsole
```

[SDK API 文档](https://docs.rs/reconsole) · [接入示例](../crates/reconsole/README.md) · [部署宿主](../crates/reconsole/README.md#deploy-the-host)

Cargo 只添加 Rust 库。运行前还需将同架构的终端宿主放在应用可执行文件旁：Windows 使用持久版 `OpenConsole.exe`，Linux 和 macOS 使用 `reconsole-pty`。

```rust
use reconsole::Runtime;
use std::io::{self, Write};

fn main() -> io::Result<()> {
    let runtime = Runtime::open("my-editor")?;
    let session = runtime.get("build").or_else(|err| {
        if err.kind() != io::ErrorKind::NotFound {
            return Err(err);
        }
        #[cfg(windows)]
        let shell = "cmd.exe";
        #[cfg(unix)]
        let shell = "/bin/sh";
        runtime.session("build").get_or_start(shell, &[])
    })?;
    let mut tty = session.open_sized(100, 30)?;
    tty.write_all(b"echo hello\r")?;
    let mut buf = [0; 4096];
    let n = tty.read(&mut buf, 3000)?;
    io::stdout().write_all(&buf[..n])
}
```

`get_or_start()` 只在未注册时创建。`session.open()` 可重建已退出的注册；`session.attach()` 永远不启动程序。要绘制终端，请持续读取输出并转发输入和网格变化。需要彩色历史和活动事件时，用 [`attach_view()` 或 `open_view()`](../crates/reconsole/README.md#rendering-and-scrollback) 协商能力，再用同一个解码器消费整条流。

### 实现终端宿主或服务客户端

开发自定义终端宿主或适配器时，使用 [reconsole-tty](https://crates.io/crates/reconsole-tty) 的[本机终端协议](https://docs.rs/reconsole-tty)。普通 SDK 应用不需要额外添加这个库。

```sh
cargo add reconsole-tty
```

如果要连接 ReConsole 管理服务或订阅 `watch`，使用 [reconsole-protocol](https://crates.io/crates/reconsole-protocol) 的[服务协议](https://docs.rs/reconsole-protocol)。[reconsole-platform-windows](https://crates.io/crates/reconsole-platform-windows) 提供 Windows 身份、管道和凭据支持，SDK 会在 Windows 上自动引入。

[六个 crate 的源码入口与依赖图](../crates/README.md)区分了编译期依赖和运行时需要的程序。

| 项目 | 职责 |
| --- | --- |
| [reconsole](../crates/reconsole) | Rust 应用与管理服务共用的会话 API |
| [reconsole-tty](../crates/reconsole-tty) · [Windows 宿主](../hosts/reconsole-tty-windows) · [Unix 宿主](../hosts/reconsole-tty-unix) | 本机终端协议与各平台的单会话进程 |
| [reconsole-protocol](../crates/reconsole-protocol) · [reconsole-service](../crates/reconsole-service) | 客户端与服务之间的协议、授权、CLI 和 SSH 桥接 |
| [reconsole-platform-windows](../crates/reconsole-platform-windows) · [reconsole-launcher](../crates/reconsole-launcher) | Windows 本机身份、凭据与管道，以及用户登录启动与按需启动配置 |
| [openconsole-rs](https://github.com/rede97/openconsole-rs) | Windows 原生控制台内核。其标准无头 `OpenConsole.exe` 和 ReConsole 持久版用途不同 |
| [TerraTerm](https://github.com/rede97/TerraTerm) | 集成 ReConsole 的独立 Windows 图形客户端 |

<details>
<summary><strong>不注册会话，直接连接 Windows 宿主</strong></summary>

```cmd
reconsole direct start shell --namespace editor --history 1MiB --key-file shell.rckey -- cmd.exe /d /q
reconsole direct attach shell --namespace editor --key-file shell.rckey
reconsole direct history shell --namespace editor --key-file shell.rckey --format text
reconsole direct kill shell --namespace editor --key-file shell.rckey
```

`direct` 仅限本机，不走服务或 SSH，不保存可供 `restart` 重用的启动配置。未指定密钥文件时只检查用户、登录和完整性级别。指定 `--key-file` 后，每次接入都必须使用相同文件。

</details>
