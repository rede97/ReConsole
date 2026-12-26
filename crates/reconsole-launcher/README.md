# reconsole-launcher

[项目导览](../README.md) · [安装与卸载](../../docs/guide.zh-CN.md#安装与卸载) · [SSH 按需启动](../../docs/architecture.md#ssh-按需启动)

Windows 无窗口启动器。Cargo 包名是 `reconsole-launcher`，安装后的程序名是 **`luncher.exe`**，避免输入 `reconsole` 时出现多个补全候选。它在桌面登录时启动管理器，确认就绪后退出。它不创建终端会话，也不持有宿主密钥。

## 代码入口

- [main.rs](src/main.rs)：区分安装管理命令、桌面启动和 SSH 按需启动策略配置。
- [startup.rs](src/startup.rs)：管理当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 启动项与 `.reconsole` 配置。任务管理器的启用开关由 Windows 管理。
- [runtime.rs](src/runtime.rs)：无窗口调用同目录的 `reconsole.exe service start`、`stop` 或 `status`，只等待命令完成，不监督管理器。

## 依赖与运行条件

直接依赖 [reconsole-platform-windows](../reconsole-platform-windows/) 获取普通用户身份和按需启动设置，依赖 [reconsole-protocol](../reconsole-protocol/) 校验实例名。与 [reconsole-service](../reconsole-service/) 是**运行时进程关系**，不是 Cargo 依赖。

手动执行 `reconsole service start` 无需启动器。`luncher.exe ssh-enable` 只写入授权设置，之后由 `reconsole.exe bridge` 验证设备并直接启动脱离 SSH 作业的管理器。实例锁由管理器持有。断开 SSH 不会结束管理器，但管理器异常退出时没有常驻进程自动恢复它。

## 构建与查看状态

在仓库根目录使用 Windows MSVC 工具链。启动器是无窗口程序，在 `cmd.exe` 中用 `start /wait` 等待结果：

```cmd
cargo build --release --locked -p reconsole-launcher -p reconsole-service
cargo test --release --locked -p reconsole-launcher
start "" /wait target\release\luncher.exe status
```

`luncher.exe restart` 控制管理器，`reconsole start NAME` 才会从已退出的会话配置重新启动程序。两者都不会恢复已退出进程的内存状态。
