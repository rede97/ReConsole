# ReConsole

面向 Windows 的无头 OpenConsole 宿主。用 Rust 管理启动和生命周期，静态链接来自 [Microsoft Terminal v1.25.2733.0](https://github.com/microsoft/terminal/tree/v1.25.2733.0) 的 Console Host 与 ConDrv 服务端。一个会话一个宿主，适合运行交互式 Shell、TUI 和命令行 Agent。

**独立托管**：直接运行 `OpenConsole.exe --persistent work -- cmd.exe /d /q`，允许断开后重新接入同一进程。**默认兼容模式**：可替换应用随附的无头 `OpenConsole.exe`，关闭行为不变。不是微软发行版，也不是 `conpty.dll` 的重写。

**宿主管会话，客户端管布局。** ReConsole 的核心资源是会话（Session），没有窗格（Pane）、窗口树或分屏布局。桌面分屏、侧边栏书签和手机单屏都可以指向同一批独立会话。客户端按需连接和分离，只有需要改变应用看到的字符网格时才请求 `resize`。

## 为什么让会话独立于窗口

和 Agent 一起编程时，人可以守着一个终端反复输入、查看结果。让多个 Agent 在后台连续工作几小时后，人的问题变成了：**哪些会话需要我，现在从哪里接手，处理完能否直接离开？** 启动命令只是第一步。我们希望人离开时，Agent 能继续运行，图形界面和渲染缓存则可以全部释放，把内存留给任务本身。

多会话管理与 SSH 客户端位于 `reconsole-service` crate，生成 `rcs.exe`。它与单会话宿主分开运行，采用普通用户身份，不注册 Windows SCM 服务。当前支持本机管理及 SSH 回环验证；跨设备移动客户端仍需单独实现。

当前 ReConsole 只支持 Windows 本机托管。`reconsole-view` 是验证客户端能否随时退出、重新接入的单窗口原型，不是远程入口。[架构与安全设计](docs/architecture.md) 说明了预研依据、跨平台宿主与鉴权路线，以及远程访问的安全边界。

## 如何工作

- **独立托管**：`OpenConsole.exe` 自行创建 ConDrv 服务端并直接启动指定程序。命名管道、身份校验、快照和可选历史都在这个进程内。不调用 `CreatePseudoConsole`，不依赖 `conpty.dll`，不需要常驻 CLI、前端或代理。分离后只有宿主和应用自己的进程树。
- **兼容模式**：终端应用仍可通过微软 `conpty.dll` 创建伪控制台。DLL 从同目录启动 `OpenConsole.exe --headless`。此模式不开放管理管道，不保活。

两种模式共用 Win32 Console API、输入处理、VT 解析和屏幕缓冲区。ReConsole 不启动图形渲染线程，不编入 GDI 或 Atlas 绘制引擎。它保留一个不绘制内容的兼容窗口句柄，供依赖 `GetConsoleWindow()` 的程序使用。

即使没有图形渲染，宿主仍会解析 VT 并更新活动屏幕。可以通过 `ReadConsoleOutputW` 读回字符和传统颜色属性。这不等于保存了前端的全部状态：ConPTY 的缓冲区通常与视口等大，滚出内容不保证留存，部分终端查询仍需前端响应。

## 构建

需要 Windows x64、Rust stable（`x86_64-pc-windows-msvc`）、Git、Visual Studio 2022 Build Tools 的 C++ 桌面工具链和 Windows SDK 10.0.26100.0。在仓库根目录用 `cmd.exe` 操作：

```cmd
git clone --recurse-submodules https://github.com/rede97/ReConsole.git
cd ReConsole
cargo build --release
```

已有副本可以用 `git submodule update --init --recursive` 补齐 `terminal/`。不要使用缺失上游 tag 的浅克隆。首次构建可能需要通过 Git 和 NuGet 下载 fmt、GSL 和 WIL。构建不用 PowerShell，不修改微软源码。

生成 `target\release\OpenConsole.exe` 和 `target\release\reconsole.exe`，运行时无需分发本项目的 C++ 静态库。Cargo 不会生成或下载 `conpty.dll`。

### 工作区与单独构建

| Cargo 包 | 产物与职责 | 单独构建 |
| --- | --- | --- |
| `crates/reconsole-host` | `OpenConsole.exe`，创建控制台、管理会话、快照与历史 | `cargo build --release -p reconsole-host` |
| `crates/reconsole-protocol` | Rust 库，本地管道、身份校验、凭据与客户端请求 | `cargo build --release -p reconsole-protocol` |
| `crates/reconsole-cli` | `reconsole.exe`，可选启动器和交互客户端 | `cargo build --release -p reconsole-cli` |
| `crates/reconsole-service` | `rcs.exe`，用户级后台服务、多会话管理与 SSH 客户端 | `cargo build --release -p reconsole-service` |

服务端和客户端均检查对端映像路径。部署时将 `rcs.exe`、`reconsole.exe` 与 `OpenConsole.exe` 放在同一目录。

只有宿主需要构建微软 Terminal 的 C++ 代码。Rust 前端可直接依赖 `reconsole-protocol`，通过 `client::control`、`client::attach`、`client::snapshot` 和 `client::history` 管理会话、打开 VT 流、读取历史，不需要启动 CLI。协议库在连接时会核验调用程序同目录的 `OpenConsole.exe`。

### 预研：单窗口 CPU 客户端

`crates/reconsole-view` 是独立的 Windows 客户端，默认构建不包含它。它使用 [CPUI](https://github.com/DEEIX-AI/cpui) 的 CPU 画布，参考 [ELYTerminal](https://github.com/ELY-Open-Source/ELYTerminal) 将 VT 解析和窗口绘制分开。`alacritty_terminal` 只解析已连接的 VT 流，不启动 PTY。客户端直接连接本机管道，不需要 `reconsole.exe` 或 `conpty.dll`。

```cmd
cargo build --release -p reconsole-host -p reconsole-view
cd target\release
reconsole-view start work -- cmd.exe /d /q
```

关闭窗口或按 **Ctrl+]** 只分离，不结束后台程序。重新接入时可调整字体：

```cmd
reconsole-view attach work --font "Consolas, 'JetBrainsMono NF', 微软雅黑" --font-size 16
```

- 每个进程只打开一个窗口、接入一个会话。窗口大小决定后台网格，重连恢复当前屏幕；滚轮只浏览本次连接的少量滚动内容，不下载宿主历史。
- 只提供 VS Code Dark+ 终端配色。`--font` 按顺序指定本机字体族，缺字时依次回退；默认是 Consolas、JetBrainsMono NF、Microsoft YaHei。字号按逻辑像素设置，范围 8–36。未打包字体，Nerd Font 图标需要本机安装对应字体。
- `start`、`attach` 均可加 `--namespace NAME`、`--key-file PATH`，创建会话时用新文件，重连时读取原文件。`start` 还可用 `--history 256KiB` 开启宿主历史。参数均在 `-- PROGRAM` 前指定。退出 Shell 或使用 `reconsole kill work` 才结束会话。

## 在终端应用中试用

1. 使用应用的独立测试副本，确认它加载同目录的微软 `conpty.dll`。保留原始 DLL，备份原宿主。
2. 仅用 `target\release\OpenConsole.exe` 替换测试副本中的同名文件，启动本地终端标签。
3. 查看新宿主进程的实际映像路径，排除回退到系统 `conhost.exe`。退出测试应用后恢复原文件即可回滚。

已经在 [TTerm](https://github.com/rede97/tterm) Debug 的独立副本上验证过此方式。应用若只调用系统提供的 `CreatePseudoConsole`，在旁边放置 EXE 并不能指定宿主。**不要修改 System32。**

也支持直接以 `OpenConsole.exe --headless --width 120 --height 30 -- cmd.exe /d /q` 启动。调用方应提供并持续读写 VT 管道；它不是一个会弹出窗口的终端应用。关闭输入或信号管道可能结束会话。

## 验证兼容性

使用 x64 Native Tools Command Prompt，在仓库根目录运行以下命令。先将可信的、与上游兼容的 x64 微软 `conpty.dll` 放在 `target\release\`；探针使用固定版本的 `PseudoConsole` 私有句柄布局以及 `ConptyReleasePseudoConsole` 导出，不适用于任意 DLL。

```cmd
cargo fmt --check
cargo build --release
cl /nologo /std:c++17 /EHsc /W4 /O2 /Fotarget\host-probe.obj /Fetarget\host-probe.exe tools\host-probe.cpp
target\host-probe.exe target\release\OpenConsole.exe target\release\conpty.dll
```

探针使用真实 Win32 客户端，核对宿主映像路径、Unicode 输入输出、Ctrl+C、光标继承、主备屏切换、颜色与擦除、滚屏、缩放和关闭。它还输出宿主的工作集、峰值工作集、私有提交、线程和句柄数。与原版对比时，在另一个目录放置原版 EXE 与相同 DLL，再将两个路径一起传给探针。

## 实验：本机分离与重连
## 用户级多会话服务与 SSH

`rcs` 默认只管理它启动的会话，按服务实例使用独立命名空间。每个会话有自己的 DPAPI 密钥；记录包含启动目录、命令参数和运行状态。服务退出不会结束 Shell；服务重启后可重新读取凭据并管理活着的宿主。

```cmd
cd target\release
rcs service start
rcs start work --cwd D:\ReConsole -- cmd.exe /d /q
rcs start coding --cwd D:\ReConsole --history 1MiB -- omp.exe
rcs list
rcs snapshot work
rcs attach work
```

支持 `info`、`detach`、`resize NAME COLS ROWS`、`kill`、`forget NAME` 和 `service stop`。交互中按 **Ctrl+]** 分离。`--service NAME` 选择服务实例，`--cwd` 必须指定远端存在的绝对工作目录。`snapshot` 是不接管屏幕的读取，但没有独立的只读凭据。

远程命令通过系统 OpenSSH 执行固定的 `rcs bridge`，再连接同用户的本地服务；不使用网络监听或端口转发，主机密钥、身份认证和加密由 SSH 提供：

```cmd
rcs service start --allow-ssh
rcs --ssh user@server list
rcs --ssh user@server attach work
rcs --ssh user@server --remote D:/ReConsole/target/release/rcs.exe list
```

默认仅接受同登录会话的客户端；`--allow-ssh` 显式允许同用户的其他登录接入。`--ssh-config FILE` 可指定 SSH 配置；`--remote` 仅允许远端绝对 `rcs.exe` 路径，不包含参数或 shell 表达式。命令参数保存在用户本地会话记录中，不要用命令行传密码。服务以中等完整性运行并拒绝提权令牌；不要从管理员终端启动。

## 实验：本机分离与重连

只需要 `OpenConsole.exe` 即可创建会话。在交互式 `cmd.exe` 中运行：

```cmd
cd target\release
OpenConsole.exe --persistent work -- cmd.exe /d /q
OpenConsole.exe --persistent coding --namespace tterm --history 1MiB --auth key --key-file "%LOCALAPPDATA%\coding.rckey" --width 120 --height 30 -- omp.exe
```

`--persistent NAME` 必须在最前面，隐含无头模式和 120×30。把命名空间、历史与鉴权选项放在尺寸参数前，`--` 后指定应用。直启的进程就是常驻宿主，不输出就绪 JSON；若父程序会等待子进程退出，使用非阻塞创建方式。`cmd.exe` 脚本中可用 `start "" OpenConsole.exe ...`。接入前以 `session.info` 确认就绪。

管理命令是可选客户端。使用时把 `reconsole.exe` 放在宿主同目录，便于验证服务端映像。`reconsole start work --cols 120 --rows 30 -- cmd.exe /d /q` 是第一条命令的替代方式，会等待宿主就绪、输出 JSON 并退出，不要重复创建同名会话。

```cmd
reconsole list
reconsole attach work
```

在会话中输入 `set MARK=alive`，按 **Ctrl+]** 分离。新开一个终端，运行 `reconsole attach work`，执行 `echo %MARK%`。这是同一个 Shell，不是按原命令重启。也可以在 TTerm 的本地配置里将命令设为 `reconsole.exe` 的完整路径加 `attach work`。这个用法是通过普通前台终端运行 CLI，并非修改了 TTerm 的原生后端。分离后 CLI 不必继续运行。

- `reconsole info work` 查看宿主 PID、尺寸和连接状态。名称限 1–64 个 ASCII 字母、数字、`-`、`_`，不区分大小写。一次只能有一个交互客户端。
- `reconsole resize work 100 32` 主动调整应用看到的列数和行数（列 2–500，行 2–300）。会话分离后仍可调整；分离本身不重置尺寸。
- `reconsole detach work` 从其他命令行断开客户端，或直接关闭连接。`reconsole kill work` 请求关闭整个控制台。最后一个控制台进程退出即结束会话；**不能跨宿主退出、注销或重启恢复**。启动方的 Windows 作业对象若强制结束子进程，也会结束会话。
- `cargo test --release --test detached` 在仓库根目录运行真实会话测试，不需要图形终端。测试程序的一份子进程作为后台 TUI，验证离线查询、屏幕恢复、独占接入和跨写入的 VT 序列。

### 接入时的尺寸策略

| 命令 | 对后台会话的影响 |
| --- | --- |
| `reconsole attach work` 或 `reconsole attach work --size-policy fit` | 默认跟随本地控制台的字符网格，窗口变化时自动调整。输出重定向且未指定尺寸时保留原网格。 |
| `reconsole attach work --cols 48 --rows 36` | 覆盖初始尺寸，之后仍跟随本地窗口的变化。 |
| `reconsole attach work --size-policy preserve` | 接入时和本地窗口变化时都不发送尺寸调整；不能同时指定 `--cols`、`--rows`。 |

`preserve` 只约束当前客户端，不锁定会话，也不是只读模式。其他获授权的调用者仍可主动 `resize`。前端视口较小时，如何平移或缩放画面由前端决定，CLI 不会自动缩放字体。

初始尺寸在数据管道通过身份核验后、生成首屏前生效。只申请连接却没有打开数据管道，不会改变正在运行的应用。主屏按原生规则重排，备用屏通常由应用重新绘制。历史记录不会扩大原生屏幕；缩小时被裁掉的内容不能靠放大找回。

### 只读查看当前屏幕

```cmd
reconsole snapshot work
reconsole snapshot work --format json
```

读取当前活动页，不占用交互连接，不改尺寸，不需要历史，已有客户端不会被分离。默认输出各行纯文本；JSON 包含 `cols`、`rows`、`page`（`main` 或 `alternate`）、`cursor`（零起点的 `x`、`y` 和 `visible`）及 `text`。这是读取时的原生屏幕，不等待应用完成下一帧，不含颜色、隐藏页或滚出行。沿用原会话授权，**只读操作不等于只读凭据**。

### 可选的内存历史

默认不记录，等同于 `--history 0`。只在创建独立会话时选择预算，不能给已运行的会话补录过去的内容。

```cmd
reconsole start build --history 1MiB -- cmd.exe /d /q
reconsole history build
reconsole history build --format json --limit 256KiB
reconsole info build
```

- `history` 默认只打印**主屏已经滚出的文本行**，软换行会拼接。它不包含当前可见屏幕，也不把备用屏的反复重绘当作日志。因此新会话或仅在原地刷新的 TUI 可能没有文本历史。
- `--format json` 导出按时间排序的快照、显示增量、滚出行和尺寸变化。终端指令经过 JSON 转义，不直接执行。用于分析或在隔离视图中恢复，不要把解码后的内容直接写回自己的 Shell。
- `--history` 和 `--limit` 接受整数字节数或 `B`、`KiB`、`MiB`，上限 `64MiB`。预算是软目标：只淘汰最旧的完整段，最新段可以单独超额。`--limit` 选择最近的完整段，不修改宿主预算，也不是输出文件字节数的硬上限。
- `info` 的 `history` 字段报告记录预算、占用、段数、已淘汰段数和丢失区间计数。它不是整个宿主进程的内存用量。记录仅在宿主存活期间有效。
- 历史读取不需要 `attach`，不占用交互席位，不改变尺寸。普通 `attach` 始终只恢复当前屏幕。使用与其他命令相同的 `--namespace`、`--key-file`。历史可能包含敏感输出，按需开启，并保护好导出的文件。

### 命名空间与可选密钥

个人 PC 默认使用 `default` 命名空间和 `user` 模式，只做本机 Windows 身份检查，不创建凭据。可以给所有会话命令和 `list` 加 `--namespace NAME`。不同命名空间可使用相同会话名；命名空间是分组，不是密码。`info` 中的 `owner` 是宿主的 Windows 用户 SID，不能用命令行冒充。当前还要求相同登录会话和完整性级别。

如果需要额外授权，在可信本地目录中选择一个**不存在**的凭据文件。以下命令在 `target\release` 下执行：

```cmd
reconsole start work --namespace tterm --auth key --key-file "%LOCALAPPDATA%\work.rckey" -- cmd.exe /d /q
reconsole list --namespace tterm --key-file "%LOCALAPPDATA%\work.rckey"
reconsole attach work --namespace tterm --key-file "%LOCALAPPDATA%\work.rckey"
```

按 `Ctrl+]` 分离后，在新进程中使用相同的命名空间和文件即可重连。结束会话：

```cmd
reconsole kill work --namespace tterm --key-file "%LOCALAPPDATA%\work.rckey"
```

- `--key-file PATH` 隐含 `--auth key`。显式 `--auth key` 必须提供文件；`--auth user` 不可同时指定文件。选项放在 `-- PROGRAM` 前，之后的参数原样交给应用。
- `OpenConsole.exe --persistent` 或 `reconsole start` 为每个受保护的会话生成独立随机密钥，用当前用户的 Windows DPAPI 保护，不覆盖已有文件。其他命令只读取文件。不要传明文密钥、提交凭据或使用不可信目录。退出或 `kill` 不自动删除文件；确认会话已结束后自行删除。
- `list` 仅列出所选命名空间中以当前方式能访问的会话。无密钥时不显示受保护的会话；带文件时仅显示该凭据可访问的会话。Windows 仍可枚举管道名称。
- 遗失凭据后没有免密接管或重置接口。能以同一用户身份读取文件的本机程序也可能解密它；密钥模式并不隔离恶意同用户进程。

### 数据流与安全边界

每个宿主只管理一个会话。分离时继续更新原生屏幕，并响应支持的光标位置、尺寸、设备属性和颜色查询。**不定时生成整屏快照，也不积累原始 VT 输出日志。** 开启历史时按增量数据量建立检查点。接入快照会重置客户端的终端状态，请使用专用标签页。

重连请求在控制台完成当前操作、即将释放最外层锁时处理。空闲时不必等待下一次输出。宿主把主屏和活动备用屏的快照排在实时 VT 之前，随后解锁，由独立线程写入管道。慢客户端积压过多或写入超时会被分离，不让 Shell 等待其消费。

- 如果应用使用同步输出（`CSI ? 2026 h` / `CSI ? 2026 l`），首屏优先等到同步更新结束。等待预算为 250 ms；应用迟迟不结束时显示当前已写入的内容，可能不是完整的一帧。没有同步标记时，宿主无法推断多次写入是否属于同一帧。
- 如果转义指令跨越连接时刻，超时后只展示已经写入屏幕的单元格，不转发残缺的指令后缀。等活动解析器回到正常状态后，再用完整快照衔接实时流。

快照覆盖可见字符、常见 SGR 样式、光标与部分输入模式，不恢复完整滚动历史、图片、超链接、自定义调色板、滚动边界或所有终端私有扩展。已连接时由前端回应应用发出的查询；协议客户端不能只读不回。普通 `--headless` 会话无法事后转换为独立会话。

控制管道 `\\.\pipe\reconsole.v1.OWNER.LOGON.NAMESPACE.NAME.ctl` 每次连接收发一条以 LF 结尾的 JSON-RPC 2.0 请求和响应（请求最多 4096 字节，数字 id），读完响应后关闭。密钥模式先在每条管道上完成双向认证。支持 `session.info`、`session.snapshot`、`session.history`、`session.attach`、`session.resize`、`session.detach` 和 `session.terminate`。例如：

```json
{"jsonrpc":"2.0","id":1,"method":"session.attach","params":{"cols":120,"rows":30}}
```

收到成功响应后由**同一客户端进程**在 5 秒内连接同前缀的 `.vt` 管道，双向传输原始 UTF-8 VT 字节。关闭数据管道即分离。等待数据连接时仍可查询、取消或终止会话；预留期间拒绝第二次接入和并发缩放。`session.history` 与 `session.snapshot` 分别使用 `.hist` 和 `.snap` 导出管道。所有管道都拒绝远程连接，CLI 还校验同目录的宿主映像和服务端 PID。没有网络监听。旧实验版使用不同管道名称；升级前请用旧 CLI 处理仍在运行的旧会话。

**终端输入等价于以会话用户身份执行命令。** `user` 模式信任同登录会话、同权限的本地代码；`key` 模式还要求持有密钥。不要把这些管道代理到不可信环境。

## 多会话压力探针

```cmd
target\release\host-stress.exe --sessions 2 --history 0,256KiB --idle-ms 200 --lines 200 --tui-ms 200 --cycles 4 --drop-every 2
```

按预算分别创建真实会话，采集空闲、滚屏、原地刷新和反复接入时的宿主指标。按宿主分别看工作集与私有提交，勿把应用或前端算入。短命令只用于验证采集路径，评估长时间运行时请增加采样时长和轮次。

## TODO 与取舍

- [ ] 对比持续滚屏、原地重绘与空闲三种负载下的历史保留量、常驻内存、首屏延迟和传输量；评估约 1,000 行所需预算。
- [ ] 验证大量后台会话仅按需打开视图时的资源占用、接入延迟和状态一致性。
- [ ] 为 Linux、macOS 设计会话后端和本机鉴权，明确各平台能提供的身份保证。
- [ ] 先用 `omp` 做长时间运行与反复分离、重连测试，再评估 Codex 和 Claude Code。
- [ ] 按实际使用需求评估图片、超链接、自定义调色板及其他终端私有模式的恢复。

跨宿主退出、注销或重启恢复不在目标内。本地仍只允许一个交互客户端。若将来需要多方接入，接口注册、网络映射、鉴权与控制权仲裁可另行评估由独立代理负责；当前宿主不实现这些功能。

## 上游许可

`terminal/` 及本项目中从 Microsoft Terminal 改编的代码受微软 MIT 许可约束，见 [微软许可全文](LICENSE-Microsoft-Terminal)（[上游原文](https://github.com/microsoft/terminal/blob/v1.25.2733.0/LICENSE)）。再分发相关源码或二进制时请保留适用的版权和许可声明。
