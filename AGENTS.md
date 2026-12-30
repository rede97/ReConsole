# ReConsole 开发约定

## 项目边界

- ReConsole 是跨平台会话管理服务。当前可用后端为 Windows x64 / MSVC。服务维护其启动的多个独立会话，服务退出不能结束宿主。一个宿主进程只服务一个会话；会话可以包含 Shell 和子进程。服务不维护第二套终端模拟器或客户端布局。
- Windows 宿主及本机 SDK 属于独立项目 openconsole-rs。保持 `OpenConsole.exe` 文件名，不替换 Windows 系统文件，也不把系统 ConPTY 回退当成成功。不在服务仓库引入微软 Terminal 子模块或原生构建。
- 不引入网络监听、WebSocket 或端口转发。当前远程入口只由系统 OpenSSH 执行固定 `reconsole.exe bridge SERVICE`。管道拒绝远程客户端，不提供跨用户授权。终端输入等同于以会话用户身份执行命令。
- 压缩策略属于客户端。桥接程序和管理器不探测或配置 SSH zlib；`zstd` 与 `zstd_frames` 是独立的可选能力，只有协商成功且客户端在操作中明确选择后才能使用。保持不实现 Zstd 的客户端可用，勿将 TerraTerm 的默认策略变成协议要求。

## 源码和构建

- `crates/reconsole-core/` 管理注册记录和 SessionBackend；`crates/reconsole-protocol/` 定义平台无关的服务协议。这两个包不能依赖 Windows API、宿主实现或桌面 UI。
- `crates/reconsole-windows/` 是 Windows 后端，负责服务端点、身份与密钥校验、直启宿主和接入。仅依赖同目录 `OpenConsole.exe` 和本机协议 v1；不得引入 openconsole-rs 的 Cargo、路径或 Git 源码依赖。变更协议时使用发布版宿主验证新旧会话兼容性，同步更新部署说明。
- `crates/reconsole-service/` 提供普通用户权限的 `reconsole.exe` 服务、交互和 SSH 客户端。图形客户端属于独立项目 ConView，不在此工作区构建或链接。
- 使用 Cargo、Git 和 MSVC，构建与验证不调用 PowerShell。不要提交 `target/`、`artifacts/`、`obj/`、本地快捷方式、凭据或从其他项目复制的二进制文件。

## 验证

- 在仓库根目录运行 `cargo fmt --check` 和 `cargo build --release`。修改协议或服务时运行 `cargo check --release -p reconsole-service`、`cargo test --release -p reconsole-service` 和 `cargo test --release -p reconsole-protocol`。
- 涉及启动、交接和重连时，按 README 部署同目录的 OpenConsole.exe，使用隔离的服务实例检查启动、接管、分离、服务重启、会话 PID、终止和清理。不得用模拟宿主代替。
- 测内存时使用相同版本、尺寸与负载，交替执行多轮并单列宿主工作集与私有提交；不要把客户端、共享页或历史快照误算成每个会话的固定私有开销。
- 不把 VT 输出管道的内容当作宿主读回证据。用真实控制台 API 验证状态；历史、未支持的 VT 模式和前端特有状态必须分别说明局限。
