# reconsole-service

[项目导览](../README.md) · [会话命令](../../docs/guide.zh-CN.md#会话管理) · [远程接入](../../docs/guide.zh-CN.md#远程接入)

Windows 和 Linux 应用包，产物是 **`reconsole.exe`** 或 **`reconsole`**。同一程序提供命令行客户端、用户级会话管理器和 SSH 桥接入口。每个会话由独立进程持有控制台或 PTY。Linux 的 `single-binary` 构建由同一可执行文件启动这些宿主进程。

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

可用 `--service` 选择实例，或用 `reconsole --ssh user@host --client laptop recent --json` 查询远端列表。非交互命令支持 `--json`。

## SSH

SSH 登录后，每个通道先完成 [ReConsole v2 协议握手](../reconsole-protocol/README.md#ssh-requests)，再发送实际操作。主版本不同或无握手会拒绝接入。桥接会自动启动尚未运行的管理器。主机上的 `reconsole clients` 显示活动 SSH 通道及客户端自报信息。

首次登录后，可用 `reconsole --ssh user@host ssh-key install id_ed25519.pub` 安装自己的 SSH 公钥。只传公钥，不传私钥。该密钥用于登录当前 SSH 账户，不局限于当前服务。

## 按需查看主机状态

`reconsole status-watch` 或 `reconsole --ssh user@host status-watch` 输出 JSON Lines，Ctrl+C 关闭订阅。远程模式需要协商 `status` 能力，不影响旧客户端的会话 `watch`。每个实例仅在有订阅请求时采样，同一秒内的多个客户端共享完整快照。硬件或权限不支持的字段为 `null`，不会伪造零值。见 [status.watch](../reconsole-protocol/README.md#on-demand-host-status)。

## 共享启动配置

```cmd
reconsole profile add "My Shell" -- cmd.exe /d /q
reconsole profile list --json
reconsole profile run -it "My Shell" -w D:/projects
reconsole profile update "My Shell" -- cmd.exe /d
reconsole profile rename "My Shell" Work
reconsole profile rm Work
reconsole profile add Modem --serial --mode at --baud 9600 --bits 8 --parity none --stops 1 --flow software
reconsole profile run -d Modem --port COM5 --history 1MiB
reconsole profile add Sensor --serial --mode log --input echo --enter lf --newline crlf --vt off
```

`profile` 等同于 `profile list`。配置按主机账户与服务实例共享，别名为 1–64 个字符，不区分大小写，不能含首尾空白或控制字符。新增不会替换同名配置；`update` 替换完整模板，`rename` 只改别名。编辑、重命名和删除时若其他客户端已经修改配置，刷新列表后再试。不要在程序参数中保存密钥。

Shell 的 `--` 后是完整程序和参数，目录由 `profile run -w` 指定。Windows 串口模板使用 `--serial`，默认 `115200`、8 数据位、无校验、1 停止位、`--mode term`、`--flow none`。可选 `--mode term|log|at`、`--flow none|software|hardware`、`--parity none|odd|even`。设备在启动时用 `--port COM5` 指定；端口暂时不可用时宿主会自动重试。

`--mode term` 或 `--vt on` 由原生终端处理双向 VT。按键与控制序列按原样传输，区分 Enter、Ctrl+J 和 CRLF，不做本地回显、整行编辑或换行转换。`--vt on` 不能与 `--input`、`--enter`、`--newline` 一起使用。

`log` 使用纯文本，为单独的 LF 补 CR。`at` 在 `log` 基础上启用本地整行编辑和回显，回车发送 CRLF。未显式指定 `--vt` 时，下列任意选项会选择纯文本，效果与 `--vt off` 一致；它们不影响波特率或流控：

- `--input direct|echo|line`：直接发送、直接发送并本地回显、编辑整行后提交。
- `--enter cr|lf|crlf`：发给设备的回车及粘贴换行符。
- `--newline keep|cr-in-lf|lf-in-cr|crlf|lf|cr|strip`：保留输出、为单独的 LF 补 CR、在每个 CR 后补 LF、统一为 CRLF/LF/CR 或删除所有换行。

每次启动产生独立会话。最近启动按实际目录和命令，或实际 COM 端口与串口设置去重，重放不再查询模板。清除历史不会删除模板。`--ssh` 下配置存储在远端，目录须为远端绝对路径。

## 从一条命令看调用路径

以 `reconsole run -it --name work -- cmd.exe /d /q` 为例：

1. [cli.rs](src/cli.rs) 验证参数，[main.rs](src/main.rs) 构造请求。[client.rs](src/client.rs) 选择本机管道、Unix socket 或系统 SSH，并在接入后转发输入输出。
2. [server.rs](src/server.rs) 区分本机所有者和同一用户的 SSH 桥接请求，核对实例 SSH 策略。[server/dispatch.rs](src/server/dispatch.rs) 调用 SDK 创建并接入会话。
3. 退出客户端只释放连接。持久版 `OpenConsole.exe` 或 `reconsole-pty` 继续持有 Shell。只读客户端可以用 [watch.rs](src/watch.rs) 提供的状态流，不占用交互席位。

[目录选择](src/server/fs.rs) 可通过本机或 SSH 使用。`fs ls` 返回的服务端绝对路径可直接交给 `run -w`。管理器的启停在 [manage.rs](src/manage.rs)。Windows 专用的 [direct](src/direct.rs) 不建立服务注册。[启动器](../reconsole-launcher/)负责 Windows 登录和冷启动配置。Linux 的[用户服务](src/linux/mod.rs)通过 `systemd --user` 在 SSH 登录之外启动，每个 PTY 运行在单独的作用域内。

## 直接依赖

- [reconsole](../reconsole/)：会话注册、启动、重建、接入和终端操作。
- [reconsole-protocol](../reconsole-protocol/)：服务消息帧、客户端标识和状态事件。
- [reconsole-platform-windows](../reconsole-platform-windows/)：Windows 身份与命名管道和用户范围设置。
- [reconsole-tty](../reconsole-tty/)（Linux 的 `unix` 功能）：运行目录、对端凭据校验和本机读写期限。

## 构建

在仓库根目录使用 Windows MSVC 或 Linux GNU 工具链：

```cmd
cargo build --release --locked -p reconsole-service
cargo test --release --locked -p reconsole-service
```

默认构建需将 [Windows](../../hosts/reconsole-tty-windows/README.md) 或 [Linux](../../hosts/reconsole-tty-unix/README.md) 宿主放到 `target/release/`。只作为 SSH 客户端时，本机不需要宿主。Linux 还可选择[单文件构建](../../docs/building.md#linux)，不需要另放 `reconsole-pty`。
