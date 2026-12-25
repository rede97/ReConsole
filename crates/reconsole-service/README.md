# reconsole-service

[项目导览](../README.md) · [会话命令](../../README.md#会话管理) · [远程接入](../../README.md#远程接入)

Windows 和 Linux 应用包，产物是 **`reconsole.exe`** 或 **`reconsole`**。同一程序既是命令行客户端，也是当前用户的会话管理服务和 SSH 桥接入口。它不注册系统服务，也不持有控制台或 PTY。

## 启动和最近使用

```cmd
reconsole run -it -w D:/projects -- cmd.exe /d /q
reconsole run -d --name work -- cmd.exe /d /q
reconsole run -d --no-recent --history 1MiB -- cmd.exe
reconsole recent
reconsole recent run -it ID
reconsole recent run -d ID
reconsole recent rm ID
reconsole recent clear
```

不指定 `--name` 时，每次启动都是独立会话。用 `ps` 查看服务分配的名称，用 `attach NAME` 接回运行中的会话。按 Ctrl+] 分离不会停止程序；程序退出后服务自动清理未命名会话的注册和凭据。指定 `--name work` 则保留注册，退出后可用 `start work` 重启或 `open work` 重启并接入。

`recent`（等同于 `recent list`）按最近使用顺序列出当前用户在所选服务上成功新建的启动项，包括指定名称的启动。相同的初始绝对工作目录、程序和完整参数只占一项。把上例中的 `ID` 换成列表中的启动项 ID，不是行号或会话名。`recent run` 使用已保存的设置启动新的未命名会话并将原项移到最前，不会接入已有会话。`recent rm` 和 `recent clear` 不影响会话或具名注册。

`--no-recent` 只阻止本次启动写入或更新列表，不删除旧项，不影响 `--history` 控制的终端回滚，也不会隐藏会话元数据中的参数。不要把密钥写进命令行。

可用 `--service` 选择实例，或用 `reconsole --ssh user@host --device phone.rckey recent --json` 查询远端列表。非交互命令支持 `--json`。未命名启动和最近使用命令仅限本机所有者或未限定会话的管理设备。

## 从一条命令看调用路径

以 `reconsole run -it --name work -- cmd.exe /d /q` 为例：

1. [cli.rs](src/cli.rs) 验证参数，[main.rs](src/main.rs) 构造请求。[client.rs](src/client.rs) 选择本机管道、Unix socket 或系统 SSH，并在接入后转发输入输出。
2. [server.rs](src/server.rs) 区分本机所有者和签名设备。[devices.rs](src/devices.rs) 核验角色与名称范围，[server/dispatch.rs](src/server/dispatch.rs) 调用 SDK 创建并接入会话。
3. 退出客户端只释放连接。持久版 `OpenConsole.exe` 或 `reconsole-pty` 继续持有 Shell。只读客户端可以用 [watch.rs](src/watch.rs) 提供的状态流，不占用交互席位。

[目录选择](src/server/fs.rs) 只对本机所有者和未限定会话的管理设备开放。`fs ls` 返回的服务端绝对路径可直接交给 `run -w`。管理器的启停在 [manage.rs](src/manage.rs)。Windows 专用的 [direct](src/direct.rs) 不建立服务注册。[启动器](../reconsole-launcher/)负责 Windows 登录和冷启动配置。Linux 的[用户服务](src/linux/mod.rs)通过 `systemd --user` 在 SSH 登录之外启动，每个 PTY 运行在单独的作用域内。

## 直接依赖

- [reconsole](../reconsole/)：会话注册、启动、重建、接入和终端操作。
- [reconsole-protocol](../reconsole-protocol/)：服务消息帧、设备协议和状态事件。
- [reconsole-platform-windows](../reconsole-platform-windows/)（`service`）：Windows 身份与命名管道、设备密钥和用户范围设置。
- [reconsole-tty](../reconsole-tty/)（Linux 的 `unix` 功能）：运行目录、对端凭据校验和本机读写期限。

## 构建

在仓库根目录使用 Windows MSVC 或 Linux GNU 工具链：

```cmd
cargo build --release --locked -p reconsole-service
cargo test --release --locked -p reconsole-service
```

运行本机会话前，将 [Windows](../../hosts/reconsole-tty-windows/README.md) 或 [Linux](../../hosts/reconsole-tty-unix/README.md) 宿主放到 `target/release/`。只作为 SSH 客户端时，本机不需要宿主。
