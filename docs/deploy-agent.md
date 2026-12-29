# ReConsole 用户级部署提示词

把下方内容交给能操作目标电脑的 Agent。先填目标和实例；若指定发布版本，把 `latest` 换成对应的 `vX.Y.Z`。

````text
请在以下目标部署并验证 ReConsole。不要修改其他主机或用户。

目标：本机，或已配置并核实过 SSH 指纹的主机别名
服务实例：default
发布版本：latest
官方仓库：https://github.com/rede97/ReConsole

一、先确认目标

1. 在目标端确认实际登录账户、OS、CPU 架构、用户主目录、登录 Shell、现有 reconsole 路径、版本及当前实例状态。不要混用本机与远端平台。Linux 用 id、uname -s、uname -m、getent passwd、command -v；Windows 用 whoami、系统架构和 where.exe。只使用普通用户权限。
2. 如果已有服务，用它原来的二进制执行 reconsole --service NAME --json service status 和 ps，记录管理器 PID 及存活宿主的名称、PID，不收集终端内容或完整命令行。确认是手动启动、用户服务还是登录启动。记录旧文件及用户 PATH 配置的备份位置。
3. 不在未经确认的 SSH 主机上部署。不关闭指纹校验，不传输密码或私钥，不改系统 SSH、系统目录、全局 PATH、sudoers 或防火墙。不要为验收安装 SSH 密钥。不能确定现有文件归属、需要停用他人正在使用的服务、替换会影响运行中的宿主或需要提权时，暂停并指出风险。

二、按实际平台安装

只从上述仓库的 Releases 获取与目标匹配的二进制和同一版本的 SHA256SUMS。下载到独立临时目录，核对指定文件名对应的唯一 SHA-256 后才执行。校验不通过立即停止。不要把 HTML 错误页当作程序。

Linux x86_64 / aarch64：
- 首选单文件 reconsole-linux-x64-single 或 reconsole-linux-arm64-single。检查 glibc 兼容性。先查看仓库的 packaging/linux/install-single.sh；如用下载版本，先下载并审阅，再运行。不要用 sudo 或直接把网络响应交给 Shell。
- 运行 bash install-single.sh，指定发行版时追加 --version vX.Y.Z。离线时可用 --from-dir DIR（含二进制和 SHA256SUMS）。安装目标是该账户的 $HOME/.local/bin/reconsole。已有版本先确认是普通文件且属于该用户；获准升级、确认备份后才可用 --replace。不要覆盖完整包安装器的符号链接。
- 确认新登录 Shell、交互终端和非交互 SSH 都能找到同一个程序。Bash 常在 .bashrc 开头提前 return，PATH 必须在其之前生效；Zsh 检查 .zshenv。不要在非交互启动脚本向 stdout 打印内容。若使用其他 Shell，遵循该 Shell 的用户级配置并防止 PATH 重复。
- 单文件不需要额外的 reconsole-pty。完整包由自己的 install.sh 管理，不要在其 current 链接上覆盖文件。若存在启动参数已经过时的用户单元，应通过相匹配的安装包更新；不擅自修改其他实例或启用 linger。

Windows x64 / ARM64：
- 使用 reconsole-setup-x64.exe 或 reconsole-setup-arm64.exe 当前用户安装包；若要求便携版，完整解压 reconsole-windows-x64.zip 或 reconsole-windows-arm64.zip 到独立用户目录。必须保留同版本的 OpenConsole.exe、luncher.exe 和许可文件，不替换 Windows 系统文件。
- 安装器配置当前用户 PATH。便携版应只为当前用户添加可信安装目录。打开新终端和新 SSH 连接，用 where.exe reconsole.exe 确认命中正确目录。如存在冲突，先报告具体路径，不删除其他安装。桌面登录自启是用户偏好，不是远程接入的前置条件。

macOS 或其他平台：
- 核对选定版本的官方资产。只有 reconsole-pty 的平台不支持完整 ReConsole 管理服务；不要将 PTY 宿主当成服务安装。没有匹配的完整服务版本时，停止并说明支持范围。

三、验证与交付

1. 新进程执行 reconsole --version、reconsole clients --help。软件版本相同也不代表协议兼容。用支持 v2.0 握手的新客户端验证远端，主协议版本不同或无握手时明确报告需要同步更新客户端、管理器和桥接程序，禁止跳过协商或用旧客户端代替验收。
2. 在客户端开一个全新、无 PTY 的 SSH 连接。Linux 执行 ssh -T HOST 'command -v reconsole; reconsole --version'；Windows 执行 ssh -T HOST where.exe reconsole.exe。确认安装路径在非交互环境可见，而不是只在当前 Shell 中 export 成功。
3. 选择全新、唯一的临时实例名。用新版 TerraTerm Remote 选择该 SSH 主机和实例，或用新版 CLI 执行 reconsole --ssh HOST --remote reconsole --service NAME --client deploy-check --json ps（Windows 目标可使用 --remote reconsole.exe）。无需预先启动服务，也无需 SSH 开关、配对或审批。单独执行 service status 不验证 SSH 桥接。保持订阅时，在主机运行 reconsole --service NAME --json clients，核对客户端名称、应用和平台。
   需要主机实时信息时，另开一条通道，在隔离实例执行 reconsole --ssh HOST --service NAME status-watch，验证约一秒一次的完整快照，关闭后确认订阅释放。缺少 status 能力时仅新版状态页不可用，普通 watch 和终端不能受影响。不要在部署检查中公开设备名称、客户端身份或终端内容。
4. 如果用户要求更新现有服务，按原来的管理方式重启目标实例。升级单文件时用旧程序停止管理器，再原子替换文件并用新程序启动，避免旧进程与新映像互相拒绝。不要终止任何用户终端。复测服务 PID、会话和远端访问；出错则按备份回滚。停止并清理仅本次验证创建的实例和临时文件。
5. 输出已验证的目标、版本、架构、路径、SHA-256、PATH 检查结果、管理器 PID、现有会话是否保留、远程自动启动结果和回滚位置。区分“已验证”和“无法验证”；遇到问题分清 SSH 登录、主机指纹、非交互 PATH、版本和服务进程，不泄露密钥、口令或终端内容。
````
