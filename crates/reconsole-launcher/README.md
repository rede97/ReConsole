# reconsole-launcher

[项目导览](../README.md) · [安装与卸载](../../README.md#安装与卸载) · [SSH 按需启动](../../docs/architecture.md#ssh-按需启动)

Windows 无窗口启动器。Cargo 包名是 `reconsole-launcher`，安装后的程序名是 **`luncher.exe`**，避免输入 `reconsole` 时出现多个补全候选。它只负责启动和监督管理器，不创建终端会话，也不持有宿主密钥。

## 代码入口

- [main.rs](src/main.rs)：区分安装管理命令、桌面启动和 SSH 冷启动，检查实例名及按需启动策略。
- [startup.rs](src/startup.rs)：管理当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 启动项与 `.reconsole` 配置。任务管理器的启用开关由 Windows 管理。
- [runtime.rs](src/runtime.rs)：调用同目录的 `reconsole.exe`，等待管理器退出并在异常退出时有限重试。正常停止管理器不会重启 Shell。

## 依赖与运行条件

直接依赖 [reconsole-platform-windows](../reconsole-platform-windows/) 获取普通用户身份、按需启动设置和实例锁，依赖 [reconsole-protocol](../reconsole-protocol/) 校验实例名。与 [reconsole-service](../reconsole-service/) 是**运行时进程关系**，不是 Cargo 依赖。

桌面启动由用户登录触发。SSH 冷启动由已验证设备的请求触发，桥接进程负责脱离 SSH 作业。仅手动执行 `reconsole service start` 时无需部署启动器。

## 构建与查看状态

在仓库根目录使用 Windows MSVC 工具链。启动器是无窗口程序，在 `cmd.exe` 中用 `start /wait` 等待结果：

```cmd
cargo build --release --locked -p reconsole-launcher -p reconsole-service
cargo test --release --locked -p reconsole-launcher
start "" /wait target\release\luncher.exe status
```

`luncher.exe restart` 控制管理器，`reconsole start NAME` 才会从已退出的会话配置重新启动程序。两者都不会恢复已退出进程的内存状态。
