# ReConsole 使用指南

[中文首页](../README.zh-CN.md) · [会话管理](#会话管理) · [安装与卸载](#安装与卸载) · [远程接入](#远程接入) · [Rust SDK](#rust-sdk) · [从源码构建](building.md)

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
- **最近启动**：由服务端按账户和服务实例保存，最多 100 项、8 MiB，最近使用的在前。只比较初始绝对目录与完整命令数组（包括程序、参数顺序、空参数），不按标签标题、PID 或当前 Shell 目录区分。重放会沿用最近一次的回滚预算。`ID` 是列表提供的稳定标识，不是序号。删除或清空历史不影响任何运行中的会话。
- **隐私**：`--no-recent` 不写入或更新最近启动，不影响会话注册，也不删除已有历史。历史不保存环境变量、宿主密钥或终端输出，**但会保存命令参数，不要把密码或令牌放在命令行里**。`--history` 只控制输出回滚，与启动历史无关。
- **远程**：`reconsole --ssh user@server --device phone.rckey recent --json` 读取远端服务的列表。其他 `recent` 命令可使用相同连接参数。未命名启动和历史操作仅允许本机所有者和未限定会话的管理设备。客户端无需维护副本。

### 共享启动配置

把常用程序和参数保存为配置，每次启动时再选择目录。Windows 串口配置保存波特率、帧格式、流控和模式，不绑定 COM 号。配置由主机按账户和服务实例保存，在 SDK 与命令行间共享，仅限本机所有者和未限定会话的管理设备访问。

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

`run` 创建新注册。`-d` 让程序在后台运行，`-it` 立即接入交互终端，两者必选其一。`-w` / `--cwd` 指定工作目录。Windows 的 `--history` 接受字节、KiB 或 MiB，最大 64 MiB。`--` 后的参数原样交给程序。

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

查看远端时，在子命令前加上相同的连接参数，例如 `reconsole --ssh alice@server --remote reconsole --device laptop.rckey fs home`。CLI 和 GUI 可以用 [目录查询接口](../crates/reconsole-protocol/README.md#directory-picker) 逐页选取 `path`，直接传给 `-w`。只列目录，不读取文件内容、不跟随符号链接或 Windows 重解析点；Windows 只接受本地卷路径。除本机所有者外，只有**未限定会话的管理设备**可查询。不要只为浏览目录就给不受信任的设备授予执行程序的权限。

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

GUI 可以订阅一条 `watch` 流获取所有获准会话的状态；仅获单个会话授权的设备使用 `watch work`。CLI 逐行输出 JSON。第一条 `initial` 是完整基线，后续 `change` 只包含变化的 `sessions` 和移除的名称 `removed`。`exited` 表示注册仍在。重新连接时丢弃旧基线。Rust 客户端可以直接使用 [状态订阅接口](../crates/reconsole-protocol/README.md#watch) 合并事件，不必启动终端界面。[协议示例](architecture.md#状态订阅已实现)

Windows 上，GUI 还可用 [observe 接口](../crates/reconsole-protocol/README.md#observe) 持续只读查看所选会话的当前屏幕，即使别的客户端正在输入。`watch` 仍只报告状态；`reconsole snapshot work` 仍是单次读取。观察流不支持输入或调整大小，也不会抢占交互连接。

使用该接口或按宿主 PID 接入（`attach_for`）前，请在服务器上同时升级管理器和 SSH 桥接程序（同一个 `reconsole.exe`）；旧管理器会拒绝新操作。手动部署时先执行 `reconsole --service NAME service stop`，替换管理程序后执行 `reconsole --service NAME service start --allow-ssh`（仅本机使用时省略 `--allow-ssh`）。不用替换正在运行的 `OpenConsole.exe`，也不用重建会话。

## 安装与卸载

**每位用户独立安装、独立运行。** 不需要以管理员身份运行 ReConsole，也没有一个以 SYSTEM 身份替所有人执行命令的进程。Alice 和 Bob 可以各自选择版本、设置和会话名称。

### Windows

在 [GitHub Releases](https://github.com/rede97/ReConsole/releases) 选择安装包或完整便携包。Intel 和 AMD 的 64 位电脑选 `x64`，Windows on ARM 选 `arm64`。用同一发布页的 `SHA256SUMS` 核验下载。若尚无对应构建，见[源码构建](building.md)。

| 部署方式 | 文件 | 用法 |
| --- | --- | --- |
| 当前用户安装 | `reconsole-setup-{x64,arm64}.exe` | 默认安装到 `%LOCALAPPDATA%\Programs\ReConsole`，自动加入当前用户的 `PATH`。登录自启和立即启动可选，SSH 默认关闭。 |
| 完整便携包 | `reconsole-windows-{x64,arm64}.zip` | 解压到可信目录，执行 `reconsole service start`。不自动添加启动项或修改 PATH。 |

两种包都包含 `reconsole.exe`、`luncher.exe` 和持久版 `OpenConsole.exe`，无需另行下载组件。嵌入应用只需将对应架构的宿主及微软许可放在应用旁。不要替换 Windows 系统文件。

**升级或卸载前**，先用 `reconsole list` 找出需要保留的任务。仅分离不会释放宿主程序文件。等任务完成或有意结束会话后，关闭客户端，停止使用同一目录的其他实例，再运行升级包或从 Windows「已安装的应用」卸载。

安装包只管理 `default` 实例。在「任务管理器 → 启动应用」中可开关 **ReConsole**，下次登录生效。卸载会停止默认管理器、移除它注册的启动项、SSH 冷启动设置和安装器添加的 PATH 条目，保留用户配置和设备凭据。

从旧版安装包原地升级时，安装器会迁移本目录的登录启动项，或核验旧启动器并移除原计划任务。便携版若注册过 `luncher.exe`，先用旧版 `luncher.exe stop` 停止管理器及常驻启动器，再原地替换文件并重新执行 `luncher.exe install`（需要 SSH 时带 `--allow-ssh`）。更早的计划任务版本请先用旧目录的 `reconsole-login.exe stop` 和 `reconsole-login.exe uninstall` 清理。删除便携版前先停止管理器、移除自启设置并确认宿主退出。

<details>
<summary><strong>什么时候需要 luncher.exe？</strong></summary>

`luncher.exe`（Cargo 包 `reconsole-launcher`）负责当前用户的登录启动和配置。它无窗口启动 `reconsole.exe`，确认服务就绪后就退出。日常管理会话、手动启动服务和已授权的 SSH 冷启动都不依赖常驻启动器。

在 `cmd.exe` 中使用 `start /wait` 等待工具退出并检查 `%ERRORLEVEL%`：

```cmd
start "" /wait luncher.exe status
start "" /wait luncher.exe install
start "" /wait luncher.exe start
```

- `install [--allow-ssh] [--disabled]` 注册或更新登录配置，不立即启动。`enable` / `disable` 添加或移除当前用户的启动项，不保存密码。`status` 的 `startup_entry` 表示已注册的启动项名称，是否允许它运行以任务管理器为准。
- `start` / `stop` / `restart` 管理的是服务，**不是 Shell**。管理器异常退出后不会自动重启。在原 Windows 登录中用 `luncher.exe start` 按已保存的设置重新启动服务，即可管理仍存活的宿主。
- `uninstall` 移除桌面启动注册，不停止已有会话，也不删除程序。单独启用的 SSH 按需启动用 `ssh-disable` 关闭。
- 两个程序都接受 `--service NAME`。配置位于 `%USERPROFILE%\.reconsole\service-<实例名>.json`。手动执行 `reconsole service start` 或 `service run` 不读取登录配置。

</details>

### Linux

从 [Releases](https://github.com/rede97/ReConsole/releases) 下载 `SHA256SUMS` 和对应架构的一个文件。两种版本都要求 glibc 2.17+，都提供管理服务、CLI 和 SSH 桥接。以下以 x64 为例，在下载目录用普通用户运行，不要用 `sudo`。确认校验通过后再继续。

| `uname -m` | 单文件，手动管理服务 | 完整包，含安装器和独立 SDK 宿主 |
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

- **默认**：安装到 `~/.local/lib/reconsole/`，命令入口在 `~/.local/bin/`。启用并启动 `reconsole@default.service`，默认只接收本机请求。需要 SSH 配对时用 `./reconsole-dist/install.sh --allow-ssh`。用 `systemctl --user restart reconsole@default.service` 重启管理器，已运行的 PTY 在独立作用域中继续运行。
- **按需或便携**：`--no-enable` 安装单元但不启动、不启用。没有可用的 systemd 用户管理器时可用 `--portable`，之后手动 `reconsole service start`。这不是注销保活机制。glibc 兼容不代表旧发行版具备现代 systemd 用户服务功能。
- **不修改命令目录**：如果 `~/.local/bin` 已有同名程序或允许其他用户写入，首次安装加 `--no-link`。改用 `~/.local/lib/reconsole/current/reconsole`，或把 `~/.local/lib/reconsole/current` 加到个人 PATH。无需放宽权限。
- **升级**：重新解压新包并用原选项安装。不要覆盖正在使用的宿主。版本切换后保留旧目录；为旧路径授权的按需启动不会自动迁移，先用旧版关闭再用新版授权。
- **卸载**：先处理所有活跃会话和其他实例；开启过按需启动时先执行 `reconsole service ssh-disable`。再运行 `~/.local/lib/reconsole/current/uninstall.sh`。仅分离不算退出。保留配置、设备记录和旧版本目录，不改系统 SSH 或 linger。

### macOS

嵌入应用从 `reconsole-tty-unix-macos-{x64,arm64}.tar.gz` 取出 `reconsole-pty`，放到应用旁并保留可执行权限。Linux 嵌入应用从完整包提取同名文件即可。它由 SDK 启动，不是独立管理服务。

## 远程接入

ReConsole 复用系统 OpenSSH，不监听额外端口。SSH 验证主机和账户，ReConsole 验证已配对的设备及其权限。**SSH 登录为 Alice，就只访问 Alice 的服务。** 未安装 ReConsole 不影响普通 SSH 登录，但该账户无法运行 ReConsole 桥接命令。

<details>
<summary><strong>第一次配对：从另一台电脑接入 work</strong></summary>

先配置可非交互登录的 OpenSSH，并验证服务器的主机密钥。在宿主机启用 SSH 访问。Windows 受管实例用 `luncher.exe install --allow-ssh` 后 `luncher.exe restart`，Linux 受管实例用 `install.sh --allow-ssh`，然后直接执行下方 `pair`。手动管理的实例先停掉原管理器，再执行：

```cmd
reconsole service start --allow-ssh
reconsole pair
```

二维码和可复制的配对 Key 内容完全相同。需要手动输入时改用 `reconsole pair --digits`，仅生成 8 位数字码。每次只有一份有效凭据，只能使用一次。请私下传递，**从生成起 10 分钟内必须完成审批**。重新生成、取消、累计五次错误或重启服务都会使原凭据失效。批准后，设备可以管理此实例的全部现有和未来会话，包括以你的身份运行程序。

客户端只需本机 CLI 和系统 OpenSSH。跨平台访问时，连 Linux 加 `--remote reconsole`，连 Windows 加 `--remote reconsole.exe`；若 SSH 登录环境没有对应 PATH，使用无空格、无 Shell 表达式的绝对路径，如 `--remote /home/alice/.local/bin/reconsole`。选择尚不存在的本地密钥文件，运行以下命令并在提示时粘贴配对 Key：

```cmd
reconsole --ssh user@server --device phone.rckey pair request phone
```

在宿主机运行 `reconsole devices`，核对设备名和两端显示的完整公钥指纹。仅在一致时批准，将 `FINGERPRINT` 换成客户端显示的 `SHA256:…`：

```cmd
reconsole devices approve phone FINGERPRINT
```

之后在客户端连接：

```cmd
reconsole --ssh user@server --device phone.rckey attach work
```

新版不再为新配对选择角色或单个会话。以前授予的受限访问不会自动扩大。

`reconsole pair cancel` 取消邀请。`reconsole devices revoke phone` 撤销设备并断开其交互流、状态订阅和屏幕观察流，不终止程序。Windows 密钥受 DPAPI 保护；Linux 使用当前用户的 `0600` 私钥文件，请放在仅本人可写的目录。丢失后应撤销并重新配对。

两端使用相同 `--service NAME`。远端程序不在 PATH 时可指定 `--remote D:/Tools/reconsole.exe`，路径不能含空格或 Shell 表达式。`--ssh-config FILE` 指定本地 SSH 配置。

</details>

<details>
<summary><strong>Linux：SSH 按需启动与断线保活</strong></summary>

先在同一实例上用 `--allow-ssh` 完成配对。若已启用常驻单元，先执行 `systemctl --user disable --now reconsole@default.service`；手动管理时用 `reconsole service stop`。再以该用户执行：

```bash
reconsole service ssh-enable
reconsole service ssh-status
```

以后已批准的设备发起获准请求，桥接才通过 `systemd-run --user` 启动管理器。设备仍需通过管理器的第二次认证。关闭 SSH 连接后，重新 `attach` 即可接回仍在运行的 Shell。没有任何注册或活动连接时，管理器空闲约 30 秒退出。`reconsole service ssh-disable` 只关闭后续冷启动。

**断开一个连接不等于最后一次注销。** 如果这是账户的最后一个登录，系统可能停止整个用户管理器并回收运行目录。需要无人登录时仍能保活，请按主机策略显式启用 `loginctl enable-linger "$USER"`，用 `loginctl show-user "$USER" -p Linger` 检查。此设置影响该用户的全部服务，安装器不会修改。无可用用户管理器时按需启动失败，不会退回到可能随 SSH 退出的后台进程。[部署与生命周期](architecture.md#linux-用户服务部署设计)

</details>

<details>
<summary><strong>Windows：首次授权的 SSH 请求到达时再启动</strong></summary>

先用独立实例完成配对和批准，停止空服务，再在宿主机的 `cmd.exe` 中执行：

```cmd
start "" /wait luncher.exe ssh-enable
start "" /wait luncher.exe ssh-status
```

同一实例不要同时配置登录自启。`ssh-enable` 仅为同目录的 `reconsole.exe` 授权，不安装 OpenSSH，也不添加桌面启动项。配置完成后由 `reconsole.exe bridge` 直接拉起管理器，不执行 `luncher.exe`。托管会话的机器仍需部署持久版 `OpenConsole.exe`。

在获准管理该名称的设备上，可以直接通过独立的 SSH 连接创建并接入会话：

```cmd
reconsole --ssh user@server --device admin.rckey run -d --name work -- cmd.exe /d /q
reconsole --ssh user@server --device admin.rckey attach work
```

第一条命令结束后，SSH 通道已关闭，管理器和宿主仍在运行。Windows 必须允许新管理器脱离 SSH 作业；若主机策略禁止脱离，冷启动将失败。普通的 `ssh host reconsole service start` 不是这一保活机制。

**断开 SSH 和管理器崩溃不同。** 连接断开不影响独立运行的管理器。若管理器本身崩溃，下一个获准的请求可以启动新管理器，但新 SSH 登录不能直接接管旧登录下的宿主。需要长期保留桌面会话时，建议使用桌面登录启动并允许配对设备访问。

桥接程序先验证设备签名和请求权限，再启动该用户的管理器。管理器仍会独立认证。没有注册和活动连接时，按需启动的管理器空闲约 30 秒后退出；已退出但未 `forget` 的注册仍然计数。`ssh-disable` 只阻止以后的冷启动，不撤销授权或停止已有进程。

</details>

> [!CAUTION]
> 终端输入等同于以该用户身份执行命令。设备授权不是针对完整 SSH Shell 的沙箱；若要限制账户能执行的命令，请在 OpenSSH 侧设置访问策略。[安全模型](architecture.md#设备配对与授权)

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
