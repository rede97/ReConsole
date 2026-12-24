# reconsole-service

[项目导览](../README.md) · [会话命令](../../README.md#会话管理) · [远程接入](../../README.md#远程接入)

Windows 应用包，产物是 **`reconsole.exe`**。同一程序既是命令行客户端，也是当前用户的会话管理服务和 SSH 桥接入口。它不注册系统服务，也不持有应用的原生控制台。

## 从一条命令看调用路径

以 `reconsole run -it --name work -- cmd.exe /d /q` 为例：

1. [cli.rs](src/cli.rs) 验证参数，[main.rs](src/main.rs) 构造请求。[client.rs](src/client.rs) 选择本机管道或系统 SSH，并在接入后转发输入输出。
2. [server.rs](src/server.rs) 区分本机所有者和签名设备。[devices.rs](src/devices.rs) 核验角色与名称范围，[server/dispatch.rs](src/server/dispatch.rs) 调用 SDK 创建并接入会话。
3. 退出客户端只释放连接。持久版 `OpenConsole.exe` 继续持有 Shell。只读客户端可以用 [watch.rs](src/watch.rs) 提供的状态流，不占用交互席位。

`direct` 走[直连路径](src/direct.rs)，不建立服务注册。管理器本身的启停在 [manage.rs](src/manage.rs)。[启动器](../reconsole-launcher/)负责一次性桌面启动和 SSH 冷启动配置；通过验证的 SSH 桥接直接启动独立管理器，不经过启动器。

## 直接依赖

- [reconsole](../reconsole/)：会话注册、启动、重建、接入和终端操作。
- [reconsole-protocol](../reconsole-protocol/)：服务消息帧、设备协议和状态事件。
- [reconsole-platform-windows](../reconsole-platform-windows/)（`service`）：Windows 身份与命名管道、设备密钥和用户范围设置。

## 构建

在仓库根目录使用 Windows MSVC 工具链：

```cmd
cargo build --release --locked -p reconsole-service
cargo test --release --locked -p reconsole-service
```

运行本机会话前，按[宿主部署说明](../../hosts/reconsole-tty-windows/README.md)将持久版宿主放到 `target\release\`。只作为 SSH 客户端时，本机不需要宿主。
