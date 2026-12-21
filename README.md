# ReConsole

面向 Windows 的无头 OpenConsole 宿主。用 Rust 管理启动和生命周期，静态链接来自 [Microsoft Terminal v1.25.2733.0](https://github.com/microsoft/terminal/tree/v1.25.2733.0) 的 Console Host 与 ConDrv 服务端。一个会话一个宿主，适合运行交互式 Shell、TUI 和命令行 Agent。

**默认模式**可替换应用随附的无头 `OpenConsole.exe`，关闭行为不变。**实验模式**用 `reconsole start` 创建独立本机会话，允许断开后重新接入同一进程。不是微软发行版，也不是 `conpty.dll` 的重写。

## 如何工作

应用仍通过微软的 `conpty.dll` 创建伪控制台。DLL 从同目录启动 `OpenConsole.exe`，后者负责 Win32 Console API、输入事件、VT 处理、屏幕缓冲区及尺寸变化。ReConsole 不启动图形渲染线程，不编入 GDI 或 Atlas 绘制引擎。它保留一个不绘制内容的兼容窗口句柄，供依赖 `GetConsoleWindow()` 的程序使用。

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

将两份 EXE 保持在同一目录。独立托管直接启动宿主，不需要 `conpty.dll`。在 `cmd.exe` 中运行：

```cmd
cd target\release
reconsole start work --cols 120 --rows 30 -- cmd.exe /d /q
reconsole list
reconsole attach work
```

在会话中输入 `set MARK=alive`，按 **Ctrl+]** 分离。新开一个终端，运行 `reconsole attach work`，执行 `echo %MARK%`。这是同一个 Shell，不是按原命令重启。也可以在 TTerm 的本地配置里将命令设为 `reconsole.exe` 的完整路径加 `attach work`。这个用法是通过普通前台终端运行 CLI，并非修改了 TTerm 的原生后端。分离后 CLI 不必继续运行。

- `reconsole info work` 查看宿主 PID、尺寸和连接状态。名称限 1–64 个 ASCII 字母、数字、`-`、`_`，不区分大小写。一次只能有一个交互客户端。
- `reconsole resize work 100 32` 调整尺寸。列范围 2–500，行范围 2–300。交互式 `attach` 默认跟随当前控制台尺寸，也可指定 `--cols` 和 `--rows`。
- `reconsole detach work` 从其他命令行断开客户端，或直接关闭连接。`reconsole kill work` 请求关闭整个控制台。最后一个控制台进程退出即结束会话；**不能跨宿主退出、注销或重启恢复**。启动方的 Windows 作业对象若强制结束子进程，也会结束会话。
- `cargo test --release --test detached` 在仓库根目录运行真实会话测试，不需要图形终端。测试程序的一份子进程作为后台 TUI，验证离线查询、屏幕恢复、独占接入和跨写入的 VT 序列。

### 数据流与安全边界

每个宿主只管理一个会话。分离时继续更新原生屏幕，并响应支持的光标位置、尺寸、设备属性和颜色查询。**不定时生成整屏快照，也不积累原始 VT 输出日志。** 快照会重置客户端的终端状态，请使用专用标签页。

重连请求在控制台完成当前操作、即将释放最外层锁时处理。空闲时不必等待下一次输出。宿主把主屏和活动备用屏的快照排在实时 VT 之前，随后解锁，由独立线程写入管道。慢客户端积压过多或写入超时会被分离，不让 Shell 等待其消费。

- 如果应用使用同步输出（`CSI ? 2026 h` / `CSI ? 2026 l`），首屏优先等到同步更新结束。等待预算为 250 ms；应用迟迟不结束时显示当前已写入的内容，可能不是完整的一帧。没有同步标记时，宿主无法推断多次写入是否属于同一帧。
- 如果转义指令跨越连接时刻，超时后只展示已经写入屏幕的单元格，不转发残缺的指令后缀。等活动解析器回到正常状态后，再用完整快照衔接实时流。

快照覆盖可见字符、常见 SGR 样式、光标与部分输入模式，不恢复完整滚动历史、图片、超链接、自定义调色板、滚动边界或所有终端私有扩展。已连接时由前端回应应用发出的查询；协议客户端不能只读不回。普通 `--headless` 会话无法事后转换为独立会话。

控制管道 `\\.\pipe\reconsole.NAME.ctl` 每次连接收发一条以 LF 结尾的 JSON-RPC 2.0 请求和响应（请求最多 4096 字节，数字 id），读完响应后关闭。支持 `session.info`、`session.attach`、`session.resize`、`session.detach` 和 `session.terminate`。例如：

```json
{"jsonrpc":"2.0","id":1,"method":"session.attach","params":{"cols":120,"rows":30}}
```

收到成功响应后由**同一客户端进程**在 5 秒内连接 `\\.\pipe\reconsole.NAME.vt`，双向传输原始 UTF-8 VT 字节。关闭数据管道即分离。控制面和数据面都禁止远程客户端；管道 DACL 只放行本次登录 SID，双方还核对用户、登录会话和完整性级别。CLI 校验同目录的宿主映像及两条管道的服务端 PID。没有网络监听。

**同登录会话、同权限的本地代码属于信任范围。** 会话名不是密码。获准访问的进程可以读取屏幕、输入命令或关闭会话；不要把这些管道代理到不可信环境。

`openconsole-cli/` 是早期的独立 VT 文本快照工具，不在宿主运行路径中。

## TODO 与取舍

- [ ] **优先评估有界滚动历史。** 以能恢复约 1,000 行为体验目标，不预设固定截断行数。比较按行保留与按字节预算保留：以可独立恢复的快照为起点，保留其后的完整记录，按可恢复的段淘汰，不能从任意字节开始播放。验证宽字符、折行、缩放和备用屏切换，分别测量常驻内存、首屏延迟和传输量。长期运行的 Agent 不应默认回放全部输出；考虑先恢复当前屏幕，历史按需获取。
- [ ] TTerm 原生直连本地命名管道，省去前台 `reconsole attach` 转接。
- [ ] 先用 `omp` 做长时间运行与反复分离、重连测试，再评估 Codex 和 Claude Code。
- [ ] 按实际使用需求评估图片、超链接、自定义调色板及其他终端私有模式的恢复。

跨宿主退出、注销或重启恢复不在目标内。本地仍只允许一个交互客户端。若将来需要多方接入，接口注册、网络映射、鉴权与控制权仲裁可另行评估由独立代理负责；当前宿主不实现这些功能。

## 上游许可

`terminal/` 及本项目中从 Microsoft Terminal 改编的代码受微软 MIT 许可约束，见 [微软许可全文](LICENSE-Microsoft-Terminal)（[上游原文](https://github.com/microsoft/terminal/blob/v1.25.2733.0/LICENSE)）。再分发相关源码或二进制时请保留适用的版权和许可声明。
