# ReConsole

面向 Windows 的无头 OpenConsole 宿主。用 Rust 管理启动和生命周期，静态链接来自 [Microsoft Terminal v1.25.2733.0](https://github.com/microsoft/terminal/tree/v1.25.2733.0) 的 Console Host 与 ConDrv 服务端。一个会话一个宿主，适合运行交互式 Shell、TUI 和命令行 Agent。

**当前可以替换应用随附的无头 `OpenConsole.exe`。还不能在关闭客户端后保活、分离或重连。** 这是独立项目，不是微软发行版，也不是 `conpty.dll` 的重写。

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

生成 `target\release\OpenConsole.exe`。运行时无需分发本项目的 C++ 静态库。Cargo 不会生成或下载 `conpty.dll`。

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

## 后续方向：分离与重连

目标是让客户端退出后，原来的 Shell 或 Agent 继续运行，而不是重新启动命令并回放日志。计划保留当前兼容模式，另设显式启用的独立托管模式：通过受限的本机命名管道连接，先恢复屏幕，再转入实时 VT 输入输出。不新增网络监听，不要求另一个常驻进程维护第二套屏幕。

`openconsole-cli/` 是早期的独立 VT 文本快照工具，不在宿主运行路径中。

## 上游许可

`terminal/` 及本项目中从 Microsoft Terminal 改编的代码受微软 MIT 许可约束，见 [微软许可全文](LICENSE-Microsoft-Terminal)（[上游原文](https://github.com/microsoft/terminal/blob/v1.25.2733.0/LICENSE)）。再分发相关源码或二进制时请保留适用的版权和许可声明。
