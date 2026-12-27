# TodeX Backend 运行与编译文档

这份文档说明如何在当前仓库里启动、编译和做基础校验。

## 项目概览

- 包名：`todex-agentd`
- 非交互运行入口：`cargo run -- serve`
- 后台 daemon 控制入口：`cargo run -- daemon start|stop|restart|status|autostart`
- 交互式 TUI 启动入口：`cargo run -- tui`
- 默认监听：`127.0.0.1:7345`
- 默认 WebSocket：`ws://127.0.0.1:7345/v2/ws`
- 默认数据目录：`~/.todex-agent`
- 默认 workspace 根目录：`~/projects`
- Provider：ACP、Codex CLI、Pi、Claude Code、Grok Build

客户端启动（Backend 先于客户端）：

```bash
# Backend
cd TodeX_backend && cargo run -- tui
# 或非交互：cargo run -- serve --host 127.0.0.1 --port 7345

# macOS 上 cargo run 会经 scripts/cargo-runner-macos.sh 用固定证书给
# target/debug/todex-agentd 签名（标识符与发布一致），Computer Use 的
# 屏幕录制/辅助功能授权才不会随每次重编译失效。证书用
# export TODEX_DEV_SIGN_IDENTITY="<证书名或 SHA-1>" 指定（钥匙串里只有
# 一个有效代码签名身份时可省略）；找不到或有多个时以 ad-hoc 签名运行，
# 并警告、列出可选的身份。以 ad-hoc 签名运行的后端在启动日志、Computer Use
# 的 `computer.reason`（权限缺失时）和因权限被拒的截图错误里说明授权不会
# 持久；固定证书后需重新授权，并重启后端让屏幕录制生效。
# 签名同时带上 macos/entitlements.plist（摄像头授权项），build.rs 把
# macos/Info.plist（含 NSCameraUsageDescription）嵌入可执行文件，
# Agent 摄像头才能在 macOS 上申请摄像头权限；重新编译后 macOS 可能会再问一次。

# Desktop（三栏）
cd TodeX_desktop && pnpm run dev

# Mobile（Swift 客户端）
# 在 Xcode 中打开 Todex_mobile 运行
```

## 环境要求

- Rust 工具链
- `cargo`
- 至少安装要使用的 Provider CLI，并放在 `PATH` 中或通过对应环境变量指定路径
- Codex、Pi、Claude Code、Grok Build、OpenCode 和 Antigravity（`agy`）使用 daemon 所属系统用户的原生配置与登录状态；Devin 的 `devin acp` 自身不读本地登录态，TodeX 默认回退读取 `devin auth login` 写入的凭据，见下文认证说明

建议先检查版本：

```bash
rustc --version
cargo --version
codex --version
pi --version
claude --version
grok --version
devin --version
opencode --version
agy --version
dsh --version
```

## 配置方式

配置优先级：

1. 命令行参数
2. 环境变量
3. `$TODEX_AGENTD_DATA_DIR/config.toml`
4. 默认值

常用环境变量：

| 变量 | 说明 |
| --- | --- |
| `TODEX_AGENTD_HOST` | 监听地址 |
| `TODEX_AGENTD_PORT` | 监听端口 |
| `TODEX_AGENTD_NETWORK_ENABLED` | 是否开启网络监听（`0/1/true/false`，默认开启）；关闭后客户端只能经本机 IPC 连接，见下文「本机 IPC」 |
| `TODEX_AGENTD_KEEP_AWAKE` | macOS 上是否在接电源时阻止系统闲置睡眠（`0/1/true/false`，默认开启），优先于 `config.toml` 的 `keep_awake`，见下文「保持唤醒」 |
| `TODEX_AGENTD_DATA_DIR` | 数据目录 |
| `TODEX_AGENTD_WORKSPACE_ROOT` | workspace 根目录 |
| `TODEX_AGENTD_WORKSPACE_ROOTS` | 多个 workspace 根目录，按平台路径分隔符分隔（macOS/Linux 为 `:`，Windows 为 `;`） |
| `TODEX_AGENTD_CODEX_BIN` | `codex` 命令路径 |
| `TODEX_AGENTD_CLAUDE_BIN` | `claude` 命令路径 |
| `TODEX_AGENTD_PI_BIN` | `pi` 命令路径 |
| `TODEX_AGENTD_GROK_BIN` | `grok` 命令路径 |
| `TODEX_AGENTD_GROK_AUTH_METHOD` | 可选的非交互认证方法 |
| `TODEX_AGENTD_GROK_ENV_ALLOWLIST` | 允许传给 Grok 的逗号分隔环境变量名 |
| `TODEX_AGENTD_DEVIN_BIN` | `devin` 命令路径 |
| `TODEX_AGENTD_DEVIN_AUTH_METHOD` | 可选的 Devin ACP 认证方法 ID |
| `TODEX_AGENTD_DEVIN_API_KEY_ENV` | 保存 Devin API key 的环境变量名（只存名称） |
| `TODEX_AGENTD_DEVIN_CLI_CREDENTIALS` | 设为 `false` 时禁止回退读取 `devin auth login` 凭据（默认允许） |
| `TODEX_AGENTD_DEVIN_ENV_ALLOWLIST` | 允许传给 Devin 的逗号分隔环境变量名 |
| `TODEX_AGENTD_OPENCODE_BIN` | `opencode` 命令路径 |
| `TODEX_AGENTD_OPENCODE_ENV_ALLOWLIST` | 允许传给 OpenCode 的逗号分隔环境变量名 |
| `TODEX_AGENTD_ANTIGRAVITY_BIN` | `agy` 命令路径 |
| `TODEX_AGENTD_ANTIGRAVITY_ENV_ALLOWLIST` | 允许传给 Antigravity 的逗号分隔环境变量名 |
| `TODEX_AGENTD_DSH_BIN` | `dsh`（DeepSeek Harness）命令路径 |
| `TODEX_AGENTD_DSH_ENV_ALLOWLIST` | 允许传给 DeepSeek Harness 的逗号分隔环境变量名 |
| `TODEX_AGENTD_OMP_BIN` | `omp`（oh-my-pi）命令路径 |
| `TODEX_AGENTD_OMP_ENV_ALLOWLIST` | 允许传给 omp 的逗号分隔环境变量名（默认空） |
| `TODEX_AGENTD_PROVIDER_IDLE_TIMEOUT_MINUTES` | Provider 空闲超时分钟数（默认 60，`0` 关闭） |
| `TODEX_AGENTD_PROVIDER_KEEPALIVE_SECONDS` | 常驻 Provider 进程无 turn 时的保活秒数（默认 300，最小 30） |
| `TODEX_AGENTD_PROVIDER_PREWARM` | 是否允许 `conversation.warm` 预先启动会话的 Provider 进程（默认 `true`） |
| `TODEX_AGENTD_CHECKPOINTS_ENABLED` | 是否在每个 turn 后为工作区拍检查点（默认 `true`，仅 Unix） |
| `TODEX_AGENTD_CHECKPOINT_MAX_FILE_BYTES` | 进入检查点的单个文件上限字节数（默认 10 MiB） |
| `TODEX_AGENTD_CHECKPOINT_KEEP_TURNS` | 每个会话保留的 turn 检查点数（默认 30，最小 1） |
| `TODEX_AGENTD_LEGACY_CODEX_GATEWAY` | 是否提供旧 `codex.local.*` 网关（默认 `false`）；它把会话以明文 JSONL 写在 `$DATA_DIR/codex_gateway/sessions`，不经端到端加密历史 |
| `TODEX_AGENTD_DEFAULT_AGENT` | 默认 agent 名称 |
| `TODEX_AGENTD_ENABLE_AUTH` | 是否开启认证 |
| `TODEX_AGENTD_TRUSTED_PROXIES` | 同机反向代理的 IP（逗号分隔），其 `X-Forwarded-For` 最右一项作为客户端地址；默认空 |
| `TODEX_AGENTD_CORS_ORIGINS` | 允许跨域读取响应的网页 origin（逗号分隔），在桌面端与回环页面之外；直连 daemon 的自建 web 客户端需要配置。默认空 |
| `TODEX_AGENTD_PAIRING_ORIGINS` | 允许发起设备配对的 `Origin`（逗号分隔，如 `todex-desktop://app`）；默认不限制，网页来源在审批时警告 |
| `TODEX_AGENTD_ENABLE_TLS` | 是否开启 TLS |
| `TODEX_AGENTD_ADVERTISE_URL` | 客户端应使用的地址（`http(s)://主机[:端口]`，不得带凭据、query 或 fragment），启动日志与 TUI 配对链接/二维码优先显示它；容器、端口映射或反向代理之后使用。默认不设置 |
| `TODEX_AGENTD_DEPLOYMENT` | `host`（默认）或 `container`；`container` 时 `/v2/version` 返回 `deployment: "container"`，自更新关闭，`update` 不做任何改动 |
| `TODEX_AGENTD_IMAGE_CLI_DIR` | 随镜像提供的 CLI 所在目录，按平台路径分隔符分隔；解析出的 binary（或其符号链接目标）位于其中的 CLI 标记为 `managedBy: "image"`，不能在 TodeX 中安装或升级。默认为空 |
| `TODEX_AGENTD_IPC_ENABLED` | 是否开启本机 IPC 监听（`0/1/true/false`，默认开启），见下文「本机 IPC」 |
| `TODEX_AGENTD_IPC_PATH` | IPC socket（Windows 为命名管道）路径，覆盖默认路径；为空时视为未设置 |
| `TODEX_AGENTD_PATH_MAPPINGS` | 客户端路径与后端路径的对应关系，JSON 数组 `[{"hostPath":"C:\\Users\\me\\code","backendPath":"/workspace/code"}]`，经 `/v2/version` 的 `pathMappings` 公布给已配对客户端。默认为空 |

以上四个部署变量为空（或只有空白）时视为未设置，compose 文件可以无条件传入。值无效时 daemon 与所有读取配置的命令都以配置错误退出：`ADVERTISE_URL` 不是合法的 http(s) URL；`DEPLOYMENT` 不是 `host`/`container`；`IMAGE_CLI_DIR` 含相对路径；`PATH_MAPPINGS` 不是该格式的 JSON、`hostPath` 为空、`backendPath` 不是绝对路径、含 `..` 或不在任何 workspace 根目录内（按字面判断，目录可以尚不存在），或同一 `hostPath`/`backendPath` 出现两次。

本机临时测试可设置 `TODEX_AGENTD_ENABLE_AUTH=false`；此时后端不要求设备签名。生产环境应保持认证开启。`security.auth_token` 与 `TODEX_AGENTD_AUTH_TOKEN` 已废弃：授权只走设备验证（见 [device-verification.md](device-verification.md)），配置后会被忽略并产生告警。

配置文件示例：

```toml
host = "127.0.0.1"
port = 7345
# network_enabled = false   # 只经本机 IPC 服务客户端，不绑定 host/port；需要 [ipc] 开启
data_dir = "/home/user/.todex-agent"
workspace_root = "/home/user/projects"
# 多个根目录时使用数组；与 workspace_root 并存时取并集，主根为 workspace_root
# workspace_roots = ["/home/user/projects", "/srv/repos"]

[agent]
default_agent = "codex"
codex_bin = "codex"
claude_bin = "claude"
pi_bin = "pi"
grok_bin = "grok"
grok_auth_method = "cached_token"
grok_env_allowlist = ["GROK_HOME", "GROK_CONFIG", "GROK_CONFIG_PATH", "XAI_API_KEY"]
devin_bin = "devin"
# devin_auth_method = "devin-browser"
# devin_api_key_env = "DEVIN_API_KEY"   # 无头认证：daemon 读取该环境变量并作为 ACP _meta.api_key 发送
devin_env_allowlist = ["DEVIN_API_KEY", "DEVIN_MODEL", "WINDSURF_API_KEY"]
opencode_bin = "opencode"
opencode_env_allowlist = ["OPENCODE_CONFIG", "OPENCODE_API_KEY", "OPENCODE_PERMISSION"]
antigravity_bin = "agy"
antigravity_env_allowlist = ["GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL"]
dsh_bin = "dsh"
dsh_env_allowlist = ["DSH_HOME", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL", "DEEPSEEK_SEARCH_BASE_URL"]
omp_bin = "omp"
omp_env_allowlist = []                # omp 的凭据在 ~/.omp/agent/agent.db；需要转发环境变量里的 provider key 时列在这里
provider_idle_timeout_minutes = 60   # Provider 连续无输出超过该分钟数时停止当前 turn（PROVIDER_IDLE_TIMEOUT）；0 关闭
provider_keepalive_seconds = 300     # 常驻 Provider 进程（Codex/Pi/OpenCode/Grok/Devin/dsh/omp/ACP profile）无 turn 多久后停止；最小 30
provider_prewarm = true              # 允许客户端经 conversation.warm 在提交 prompt 前预先启动会话的 Provider 进程
legacy_codex_gateway = false         # 旧 codex.local.* 网关（明文 JSONL 落盘）；默认关闭，关闭时启动迁移导入其会话后删除明文原件

[agent.acp_profiles.example]
command = "example-acp-agent"
args = []
# auth_method = "some-auth-id"         # 需要认证的 ACP profile：initialize 声明的方法 ID
# api_key_env = "EXAMPLE_API_KEY"      # 保存 API key 的环境变量名，经 ACP _meta.api_key 发送
# resident = false                     # 每个 turn 启动一个进程（默认 true：每个对话一个常驻进程）

[security]
enable_auth = true
enable_tls = false

[api]                 # 外部 API（API key 鉴权，REST + SSE），默认关闭；见 docs/API.md
enabled = false
host = "127.0.0.1"    # 非回环地址还需 allow_plaintext_remote = true，并在 TLS 反向代理之后使用
port = 7346

[server]              # 部署信息，均可省略；对应 TODEX_AGENTD_ADVERTISE_URL / TODEX_AGENTD_DEPLOYMENT
# advertise_url = "http://127.0.0.1:7345"
# deployment = "container"

# [agent] 中还可写 image_cli_dirs = ["/opt/todex/agents"]（对应 TODEX_AGENTD_IMAGE_CLI_DIR）

# [[workspace.path_mappings]]   # 对应 TODEX_AGENTD_PATH_MAPPINGS
# host_path = 'C:\Users\me\code'
# backend_path = "/workspace/code"

[ipc]                 # 本机 IPC 监听（同一用户专用），默认开启；对应 TODEX_AGENTD_IPC_ENABLED / TODEX_AGENTD_IPC_PATH
enabled = true
# path = "/run/todex-ipc/agentd.sock"

keep_awake = true     # 顶层键：macOS 上网络监听开启且接电源时阻止系统闲置睡眠，见下文「保持唤醒」

[update]
auto_update = true    # false 关闭启动时与运行中 daemon 的自动更新（TODEX_AUTO_UPDATE=0 同样关闭）；手动 update 不受影响

[checkpoints]         # 每个 turn 结束后为工作区拍快照，供「回滚到此处」使用（docs/API.md「工作区检查点」）；仅 Unix
enabled = true        # TODEX_AGENTD_CHECKPOINTS_ENABLED
max_file_bytes = 10485760  # 大于此值的文件不进快照，回滚也不改动它们；TODEX_AGENTD_CHECKPOINT_MAX_FILE_BYTES
keep_turns = 30       # 每个会话保留的 turn 检查点数；TODEX_AGENTD_CHECKPOINT_KEEP_TURNS

[tui]
language = "zh-CN" # 也可使用 "en"；可在 TUI 中按 l 切换并持久化
```

### 保持唤醒（macOS）

Mac 闲置进入系统睡眠时 daemon 会被暂停：Mesh 中继收不到心跳，断开它的上行连接（中继日志 `missed pongs`，本机醒来后记 `the relay went silent`），经中继访问这台后端的客户端得到 502，直到 Mac 醒来。

因此 `keep_awake`（默认 `true`）开启且网络监听开启时，daemon 持有一个 IOKit `PreventSystemSleep` 电源断言（`pmset -g assertions` 中名为 “TodeX backend is serving remote clients”）：

- 只在接电源时生效；用电池时 Mac 照常按节能设置睡眠。显示器照常关闭。
- 只阻止闲置睡眠；手动选择“睡眠”仍会睡眠。接电源合上盖子时 macOS 也可能因该断言保持唤醒（取决于机型与系统版本），需要合盖睡眠时请先关闭该选项。
- 仅限 macOS，且容器部署（`deployment = "container"`）与关闭网络监听时不生效。
- 进程退出或崩溃时内核自动撤销断言。
- 修改即时生效：本地管理 API（桌面端「本机 Backend」）立即应用；TUI 按 `z` 或直接改 `config.toml` 后，运行中的 daemon 约 15 秒内重读。`TODEX_AGENTD_KEEP_AWAKE` 优先于 `config.toml`。

### 本机 IPC

除 TCP 监听外，daemon 默认再开一个只有自己的用户能连的本机 IPC 监听，供同机的桌面端和容器宿主使用（协议与本地管理 API 见 [API 文档](API.md#本机-ipc-与本地管理-api)）：

- Unix：默认 `<data_dir>/agentd.sock`（`data_dir` 取规范化路径）；该路径超过 100 字节时改用 `$XDG_RUNTIME_DIR/todex-agentd-<hash8>.sock`（`XDG_RUNTIME_DIR` 已设置且为绝对路径时），否则 `/tmp/todex-<uid>/agentd-<hash8>.sock`（目录以 0700 创建，必须属于当前用户）。`<hash8>` 为规范化 `data_dir` 的 UTF-8 字节 SHA-256 小写十六进制前 8 位。socket 文件权限 0600，所在目录不得对组或其他用户可写；路径上残留的旧 socket（无人监听）会被删除后重建，仍有进程在监听或路径是普通文件时放弃 IPC。正常退出时删除 socket 文件。每个连接都校验对端 uid（`SO_PEERCRED` / `getpeereid`）必须等于 daemon 的有效 uid，否则直接断开（只告警一次）。
- Windows：默认命名管道 `\\.\pipe\todex-agentd-<hash16>`（同样的哈希取前 16 位，哈希前去掉规范化路径的 `\\?\` 前缀）。管道 DACL 只授予当前用户 SID 与 SYSTEM，并拒绝远程客户端（`PIPE_REJECT_REMOTE_CLIENTS`）。
- 实际绑定的路径写入 `daemon.json` 的 `ipc_path`，`daemon status` 显示 `IPC listening: <路径>`，客户端应以它为准。IPC 无法建立（目录不存在、不可写、权限过宽等）时只记录告警，daemon 继续只用 TCP，`daemon.json` 中不写 `ipc_path`。

关闭网络监听（`network_enabled = false`，或 `TODEX_AGENTD_NETWORK_ENABLED=false`；桌面端「本机 Backend → 监听 → 网络接口」、TUI 按 `b`）后，daemon 不再绑定 `host:port`，局域网、本机浏览器和 Web 客户端都无法连接，客户端只能经 IPC 连接；配对二维码/链接不再提供给其他设备。daemon 另在 `127.0.0.1` 的随机端口上开一个内部监听，只提供 Agent 工具回连所需的 `/internal/agent-mcp/*` 路由和供健康检查的 `/v2/version`，其他路径返回 404，因此 todex_agents、SSH 和桌面工具照常可用。该模式要求 `[ipc]` 开启；IPC 无法建立时 daemon 启动失败（而不是退回只用 TCP）。`daemon.json` 与 `daemon status --format json` 中 `network_enabled`/`networkEnabled` 为 `false`，`host:port` 为上述内部端口。改动在重启 daemon 后生效。要恢复网络，在 TUI 按 `b`、在 `config.toml` 写 `network_enabled = true`，或以 `TODEX_AGENTD_NETWORK_ENABLED=true` 临时启动。

信任模型：能通过上述检查的 IPC 对端与 daemon 是同一用户，本来就能直接读写数据目录（`devices.json`、配对控制文件、`config.toml`、传输密钥），因此 IPC 不新增权限：它的请求按回环对待（不强制 transport v2），本地管理 API 无需设备签名。网络上没有任何等价的批准入口：`/v2/local-admin/*` 只挂在 IPC 监听上，TCP 监听对这些路径返回 404。经 IPC 发起的配对申请记录来源为 `ipc`（TUI 显示为「本机（IPC）」），并单独计入配对频率限制。

`enable_tls = true` 会直接拒绝启动，因为当前 binary 没有证书/私钥配置入口。需要 TLS 时应由可信反向代理终止 TLS；不要把明文监听端口直接暴露到公网。

`workspace_root` 就是执行边界：其中的任何目录都可以直接运行 Agent、终端和 Git 写操作，没有单独的工作区信任步骤。只把允许 Agent 以 daemon 用户权限运行的目录配置为根目录。旧版本留下的 `workspace-trust.json` 会在启动时删除。

TUI 默认不捕获鼠标，终端中的文本可以直接拖选复制。按 `c` 打开“凭据与复制”，可完整查看并复制 Auth Token 与当前加密方式的公钥；私钥不会显示或复制。日志使用 `PageUp`、`PageDown`、`Home`、`End` 滚动。daemon 启动会先检查端口占用，并等待最多 30 秒完成核心初始化和监听；旧 Codex 会话随后在后台迁移，不阻塞 daemon 就绪。

Provider 子进程会清空 daemon 的其余环境，只继承基础系统路径、用户目录、locale、代理和 SSH agent 等运行环境。ACP profile 中的 `env` 会显式传入，但名称以 `TODEX_AGENTD_` 开头的变量会被拒绝。Codex、Pi、Claude Code 和 Grok Build 因此应优先使用各自保存在用户目录中的原生登录配置。Grok Build 通过 `grok --no-auto-update agent --no-leader stdio` 启动；仅 `grok_env_allowlist` 中名称合法的变量会额外传入。首次运行前使用 daemon 用户执行 `grok login`，或在白名单中保留 `XAI_API_KEY`。Pi 始终使用 RPC `--approve`：Pi 的工具和项目资源按 daemon 用户权限全自动运行。Pi 没有通用逐工具审批，也没有 OS sandbox；`permissions` capability 因此保持 `false`。

Devin 通过 `devin acp` 接入，每个对话对应一个常驻 ACP 进程。`devin acp` 自身有意不读取本地 `devin auth login` 登录态（官方理由是避免用量归属到错误账号），daemon 会在每个 ACP 进程启动时执行 `authenticate`，按以下顺序解析 API key 并以 `_meta.api_key` 无头发送（不写入日志）：先读 `devin_api_key_env`（例如 `"DEVIN_API_KEY"`）指向的 daemon 环境变量，再默认回退读取 `devin auth login` 写入的 `~/.local/share/devin/credentials.toml` 中的 `windsurf_api_key`——因此已登录的 CLI 开箱即用；将 `TODEX_AGENTD_DEVIN_CLI_CREDENTIALS` 设为 `false` 可禁用该回退。两者都不可用时按上游声明的 `devin-browser` 方法执行一次浏览器授权，daemon 最多等待 5 分钟供用户完成批准。会话分叉能力按已安装 CLI 动态探测：daemon 在 `devin acp` 的 `initialize` 响应中检查 `sessionCapabilities.fork`（结果缓存约 5 分钟），声明后自动开放；当前版本未声明时 fork 保持不可用。

OpenCode 通过 `opencode acp` 接入，每个对话对应一个常驻 ACP 进程（空闲超过 `[agent].provider_keepalive_seconds`（默认 300 秒，最小 30 秒）后回收，上限 32 个）。与 Devin 不同，`opencode acp` 直接读取 `opencode auth login` 保存的本地凭据，其 `opencode-login` authMethod 仅是指向该终端命令的说明，daemon 不发送 ACP `authenticate`；首次使用前用 daemon 用户执行一次 `opencode auth login` 即可。权限模式支持 `ask`/`auto`/`full-access`：`ask` 把每个 `session/request_permission` 转交用户逐条决定；`auto` 自动选 `allow_once`，`full-access` 优先 `allow_always`，自动批准写入 `permission.resolved`（`autoApproved: true`）事件留痕。OpenCode 原生 `permission` 配置（`opencode.json` 或白名单转发的 `OPENCODE_PERMISSION`）仍先生效。plan 工作模式经 `configOptions.mode` 映射为 `plan`/`build`。模型目录与 slash 命令来自真实 ACP 会话探测（探测会话随后 `session/close`）；模型以 `provider/model` 形式选择并支持会话内切换；reasoning effort 经 `configOptions.effort` 下发，仅当所选模型有 variant 时可用，模型探测会逐个读取各模型的 `supportedReasoningEfforts`。恢复对话优先用 `session/resume`（不回放历史），会话分叉走 `session/fork`。默认环境白名单转发 `OPENCODE_CONFIG*`、`OPENCODE_AUTH_CONTENT`、`OPENCODE_API_KEY` 等 `OPENCODE_*` 变量；进程固定注入 `OPENCODE_DISABLE_AUTOUPDATE=1`，自升级走 `POST /v2/providers/opencode/upgrade`（`opencode upgrade`）。

omp（oh-my-pi）通过 `omp acp --approval-mode always-ask` 接入（`curl -fsSL https://omp.sh/install | sh -s -- --binary`，或在 TodeX 的 CLI 管理中一键安装），每个对话对应一个常驻 ACP 进程。首次使用前用 daemon 用户运行一次 `omp`，用 `/login` 登录或在 `~/.omp/agent/models.yml` 配置模型；TodeX 不发送 ACP `authenticate`。omp 的每次写文件与执行命令都经 TodeX 权限模式决定（`ask` 逐条询问，`auto`/`full-access` 自动允许一次）。daemon 不把为 Pi 设置的 `PI_CODING_AGENT_DIR` 传给 omp。行为细节见 [API 文档](API.md)。

DeepSeek Harness 通过 `dsh --profile acp` 接入（`npm install -g @deepseek-ai/dsh`，daemon 的 PATH 中需要有 Node.js，或 Node.js 位于 dsh 链接目标所在目录——daemon 会把该目录追加到子进程 PATH），每个对话对应一个常驻 ACP 进程。Node.js 需为 22.19+ 或 24+；在 TodeX 中安装或移除 dsh 插件还需要 PATH 中有 `pnpm`。首次使用前在 TodeX 的“Agent 供应商 → DeepSeek Harness”中添加 DeepSeek 官方账户（API key 保存到 `$DSH_HOME/.credentials.yaml`，dsh 优先使用它），也可以设置 `DEEPSEEK_API_KEY`（已在默认白名单中）。daemon 启动 dsh 时叠加 `$TODEX_AGENTD_DATA_DIR/providers/deepseek-harness/todex.patch.yml`，禁用 dsh 默认开启的会话日志与插件清单上传（`session-log-deepseek`、`plugin-package-inventory-deepseek`）。其他 provider 路由（Anthropic、OpenAI 兼容网关等）、插件与 MCP 服务器可在 TodeX 中管理，写入 `$DSH_HOME/profiles/acp/cordis.patch.yml`；手写的路由若引用环境变量中的 key，需把变量名加入 `TODEX_AGENTD_DSH_ENV_ALLOWLIST`。行为细节见 [API 文档](API.md)。

Antigravity 通过 `agy acp`（ACP）接入，每个会话一个常驻进程，在会话工作区内启动，新进程以 `session/resume` 续接原生会话。先在 daemon 所属用户的终端运行一次 `agy` 完成登录；也可把 `GEMINI_API_KEY` 加入 `antigravity_env_allowlist` 并在 `~/.gemini/antigravity-cli/settings.json` 设置 `modelProvider: "gemini"`。ask 与 full-access 用 `agy` 的 default 模式：ask 下 `agy` 要审批的工具弹出 TodeX 的审批请求，full-access 下由 TodeX 直接允许；auto 用 `agy` 自己的 Auto 审核（账号需开通 Auto 预览，否则按 ask 运行并提示），它拿不准的操作同样弹出审批；Plan 用 `agy` 的 plan 模式。TodeX 的 MCP 服务器经 ACP 会话注入，对它们的调用在所有模式下直接放行，由 TodeX 自己按模式审批。早期版本写进 `~/.gemini/config` 的 `todex-approval` hook 与静态 MCP 条目会在 daemon 首次驱动 Antigravity 时自动移除，也可在 CLI 管理页或用 `DELETE /v2/providers/antigravity/integration` 手动移除。

## Conversation 数据目录

一个数据目录同一时间只能由一个 server（`serve`、`daemon-run`）使用：server 启动时对 `$TODEX_AGENTD_DATA_DIR/daemon.lock` 加排他锁并持有到退出，第二个 server 以 `another TodeX server is already using the data directory …` 启动失败。TUI 与无界面管理命令不占用这把锁。

每个 v2 对话使用服务端生成的 UUID v4 目录：

```text
$TODEX_AGENTD_DATA_DIR/conversations/<conversation-id>/
  manifest.json
  events.jsonl
  snapshot.json
  provider-state.json
```

旧 `$DATA_DIR/codex_gateway/sessions` 会在 daemon 就绪后于后台复制迁移到该结构，源文件保持不变；迁移映射保存在 `$DATA_DIR/migrations/codex-gateway-v1.json`。首次迁移运行结束后映射写入 `cutoverAt`（RFC 3339；全新数据目录在首次启动时、旧版本写下的映射在本版本首次读取时立即写入），此后只更新映射中已有的来源，新出现的会话目录（旧 `codex.local` 网关仍会写入）不再导入；没有任何 Codex thread/turn（`state.json` 的 `threads`、`turns` 为空且事件不带 `codex_thread_id`/`codex_turn_id`，例如只用于 Git diff 的会话）的会话从不导入；已导入后被用户删除的会话在映射中标记 `deleted: true`，不再重建。映射的新字段对旧版 daemon 无害（它们忽略未知字段），但旧版 daemon 重写映射时会丢弃 `cutoverAt`/`deleted`，降级后被删除的导入会话可能重新出现。迁移失败会写入 daemon 日志并在下次启动时重试，不会阻止服务监听。

以上是开启旧网关（`[agent] legacy_codex_gateway = true`）时的行为。旧网关默认关闭：此时没有任何东西再写入 `codex_gateway/sessions`，迁移不受 `cutoverAt` 限制，导入每个含对话的会话；一个会话目录在导入完成（或其导入会话已被用户删除、或它本不含对话）后即被删除，其中的明文正文不再留在数据目录里。读取或导入失败的目录保留，下次启动重试；映射照常保留，已删除的来源不会再次导入。

## 如何编译

### 开发编译

```bash
cargo build
```

### 发布编译

```bash
cargo build --release
```

### 只做语法和依赖检查

```bash
cargo check
```

### 格式检查

```bash
cargo fmt --check
```

### 基础静态检查

```bash
cargo clippy
```

### Provider 只读预检

以下命令检查 Codex/Pi 二进制、版本、现有登录、RPC 初始化、模型和命令发现，不发送 prompt，也不会消耗模型推理额度：

```bash
cargo run -- doctor providers --provider codex,pi,opencode,omp --format json
```

报告中的 `success` 只有在所请求 provider 的全部阶段通过时才为 `true`。命令不会自动登录，也不会输出 credential 或原始 provider payload。

### 真实 Codex/Pi E2E

真实 smoke 会启动 `todex-agentd` 子进程，经公开 workspace API 注册工作区，并通过 v2 HTTP/WebSocket 驱动真实 Codex/Pi。默认不会运行，必须同时显式确认测试和模型额度：

```bash
TODEX_REAL_E2E=1 TODEX_REAL_ALLOW_BILLABLE=1 TODEX_REAL_PROVIDERS=codex,pi \
  cargo test --test e2e_real_codex real_v2_provider_http_ws_roundtrip \
  -- --ignored --nocapture --test-threads=1
```

前置条件：

- `codex` 已安装并可执行，或设置 `TODEX_REAL_CODEX_BIN=/absolute/path/to/codex`。当前验证版本：`codex-cli 0.145.0`（更早版本的 granular `approvalPolicy` 参数已不再被 app-server 接受）
- `codex` 与 `pi` 已安装并由运行测试的用户完成登录；也可分别设置 `TODEX_REAL_CODEX_BIN`、`TODEX_REAL_PI_BIN`
- 默认使用临时 workspace；如需指定目录，设置 `TODEX_REAL_WORKSPACE=/absolute/path/to/workspace`，测试提示仍要求不修改文件
- Codex 始终从当前 `CODEX_HOME`/`~/.codex` 或 `TODEX_REAL_CODEX_HOME` 复制必要登录文件到临时 home，并移除 MCP/marketplace 配置
- Pi 始终从当前 `PI_CODING_AGENT_DIR`/`~/.pi/agent` 或 `TODEX_REAL_PI_HOME` 复制 `auth.json`、`models.json` 到临时 home；不会加载宿主 session
- 设置 `TODEX_REAL_ALLOW_BILLABLE=1`，确认允许测试消耗少量模型额度
- 测试环境必须允许监听 127.0.0.1 随机端口、启动 Provider 子进程并读取其状态（不支持无监听能力的沙箱环境）
- 默认模型预期取自安装 CLI 的 `config/read` 实际值；需要钉住版本时设置 `TODEX_REAL_CODEX_MODEL=<model>`

测试先验证模型和命令发现，再要求 assistant 返回随机 sentinel，并且必须观察到同一 conversation/turn 的 assistant 完成事件和 `turn.completed`。任何 `turn.failed`、`turn.cancelled`、缺失 turn ID 或缺失 Codex terminal status 都会失败。

测试覆盖 HTTP `/health`、`/v2/version`、WebSocket `/v2/ws`（含统一命令面上的终端与本地 Codex 控制、`session.resume` 断线恢复）、设备签名认证矩阵（匿名与未注册设备拒绝、header 与签名 query 成功）、租户不匹配、旧协议拒绝、本地 Codex start/status/stop、真实 turn、Plan 模式、approval 响应、replay/attach/snapshot、并行多 session 和同 session busy rejection，以及 `/v1/*` 的 404 回归。

更深的 Codex Plan、approval、review 和并发测试仍是独立 ignored 测试，不应使用不带测试名的 `--ignored` 一次性运行。GitHub Actions 中的 `Real provider E2E` workflow 只允许手动触发，使用受保护的 `provider-e2e` environment 和专用 secrets，并上传脱敏 JSON 结果。

## 如何运行

### 生产部署

生产环境建议让 `todex-agentd` 作为单独系统用户运行，数据目录和 workspace 根目录使用该用户可读写的绝对路径。服务只监听 loopback，反向代理负责 HTTPS/WSS 和访问控制。

systemd 示例（`/etc/systemd/system/todex-agentd.service`）：

```ini
[Unit]
Description=TodeX Agent daemon
After=network-online.target
StartLimitIntervalSec=60
StartLimitBurst=5

[Service]
User=todex
Group=todex
WorkingDirectory=/var/lib/todex
EnvironmentFile=/etc/todex-agentd.env
ExecStart=/usr/local/bin/todex-agentd serve --host 127.0.0.1 --port 7345 --data-dir /var/lib/todex/data --workspace-root /srv/todex/workspaces
Restart=on-failure
RestartSec=3
RestartPreventExitStatus=2
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ReadWritePaths=/var/lib/todex /srv/todex/workspaces

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now todex-agentd
sudo systemctl status todex-agentd
```

macOS 可使用 launchd 的 `ProgramArguments` 指向同一 `serve` 命令；Windows 则使用 NSSM 或 Windows Service wrapper，服务账户必须拥有数据目录、workspace 和各 Provider CLI 的原生登录配置。`devices.json` 注册表位于数据目录内，服务账户需对其有读写权限。

反向代理至少需要转发 `/health` 与 `/v2/*`，启用 WebSocket upgrade，设置合理的 request/body timeout，并只允许 HTTPS 来源。代理到 daemon 的 upstream 仍使用 `http://127.0.0.1:7345`；移动端使用代理公开的 HTTPS/WSS 地址重新生成配对二维码。注意设备签名的 `auth_sig` 等 query 参数可能进入代理访问日志：生产环境优先使用 header 认证。daemon 把带 `X-Forwarded-For`、`Forwarded` 或 `X-Real-IP` 的请求视为远端：客户端必须经 transport v2（配对后自动使用），关闭认证的部署不能放在代理之后；在 `[security] trusted_proxies = ["127.0.0.1"]` 中登记代理后，限流与配对审批按代理给出的真实客户端地址计算。客户端若以回环地址、未经配对固定传输公钥的 profile 经代理访问，需重新配对。

生产检查清单：

- `TODEX_AGENTD_ENABLE_AUTH=true`，设备经配对流程登记，丢失设备在 TUI `d` 面板按 `x` 吊销。
- `enable_tls=false` 仅表示由代理终止 TLS；禁止直接暴露 7345 明文端口。
- daemon 用户与登录 Provider 的用户一致，且 workspace 目录最小授权。
- 日志、`daemon.json`、`audit/` 和配置文件设置为仅 daemon 用户可读。
- 监控 `/health`、进程重启次数、数据目录剩余空间和 Provider CLI 退出率。
- 备份前停止写入或使用文件系统快照，备份后做一次临时目录恢复和事件 replay 校验。

升级前先停止 daemon，复制整个数据目录到带时间戳的备份目录，再升级 binary 并启动。后台迁移是幂等的：旧 `codex_gateway/sessions` 复制到 `conversations/`，不会覆盖源文件；旧网关关闭（默认）时，已导入的源目录随后删除，升级前备份的数据目录保留了原件。迁移只在首次运行时导入全部旧会话，之后只同步映射中已有的会话（见上文 `cutoverAt`）。升级失败时停止新 binary，恢复备份目录和旧 binary；不要手工编辑 `events.jsonl` 或 `provider-state.json`。

### 在容器中运行

容器镜像（[TodeX_container](https://github.com/youtonghy/TodeX_container)）用 `serve` 作为主进程，以非 root 用户运行，镜像本身就是更新单位。后端为此提供的设置与命令：

- `TODEX_AGENTD_DEPLOYMENT=container`：`/v2/version` 对未签名请求也返回 `deployment: "container"`，客户端据此在配对时提示用命令行批准；无论 `TODEX_AUTO_UPDATE` 如何都不做自动更新；`todex-agentd update` 不做任何改动并以 0 退出（`update --check` 照常可用）。
- `TODEX_AGENTD_HOST=0.0.0.0` 时日志里的网卡地址是容器内地址。用 `TODEX_AGENTD_ADVERTISE_URL`（例如 `http://127.0.0.1:7345`）给出宿主机上发布的地址，启动日志先打印它（`advertised client connect address`），再打印各网卡地址。非回环监听仍要求设备认证和非 `none` 的传输加密。
- `TODEX_AGENTD_IMAGE_CLI_DIR`：镜像预装 CLI 的目录。这些 CLI 在 `/v2/providers/versions` 中带 `managedBy: "image"`，安装与升级接口返回 `409 CLI_MANAGED_BY_IMAGE`；用户另装到 `~/.local/bin` 且在 `PATH` 中排在前面的同名 CLI 不受影响。
- 工作目录按原路径挂载时不需要映射；挂载到其他路径（例如 Windows 宿主机挂到 `/workspace/<名字>`）时，用 `TODEX_AGENTD_PATH_MAPPINGS` 告诉客户端宿主机路径与容器路径的对应关系。后端只公布映射，不改写路径。

没有 TUI 时，用以下命令完成本机管理。它们读写与 TUI 相同的控制文件，必须以 daemon 的用户运行（容器内 `docker exec -u todex <容器> todex-agentd …`），不开放任何网络入口；都接受 `--data-dir`，按与 daemon 相同的方式读取配置：

```bash
todex-agentd pair list [--format text|json]          # 待批准的配对申请
todex-agentd pair approve <验证码|requestId> [--yes]  # 批准；验证码不区分大小写，连字符可省略
todex-agentd pair reject <验证码|requestId> [--yes]   # 拒绝
todex-agentd devices list [--format text|json]       # 已配对设备
todex-agentd devices revoke <deviceId>               # 吊销设备，无需重启 daemon
todex-agentd providers install <id>... [--if-missing] # 用与 App 相同的安装器安装 Agent CLI
```

`pair approve|reject` 的退出码：`0` 成功；`2` 没有匹配的申请、已过期或验证码匹配到多个申请；`3` 当前用户不是数据目录属主。参数是 `requestId` 时需要交互确认或 `--yes`（细节见 [device-verification.md](device-verification.md)）。`devices revoke` 找不到设备时退出码为 `2`。`providers install` 接受 `codex`、`pi`、`claude-code`、`grok-build`、`devin`、`opencode`、`antigravity`、`deepseek-harness`、`omp`（空格或逗号分隔），依次同步执行与 `POST /v2/providers/{p}/install` 相同的安装器并打印结果；镜像管理的 CLI 直接跳过；`--if-missing` 跳过已安装的 CLI，不加时已安装算失败；任一安装失败则以非 0 退出。它在 daemon 之外运行，不占用 daemon 的 CLI 锁，也不写 daemon 的审计日志，适合在启动 daemon 之前执行（例如容器入口脚本）。

### 默认运行

后台 daemon 运行：

```bash
cargo run -- daemon start
cargo run -- daemon status
cargo run -- daemon stop
```

`daemon status --format json` 输出一个对象 `{running, pid, host, port, startedAt, executable, ipcPath, outdated, apiListen}`（daemon 未运行时 `running: false`，其余字段为 `null`/`false`），无论是否运行都以 0 退出；该格式下日志写到 stderr。

daemon 启动后会写入 `~/.todex-agent/daemon.json`，日志写入 `~/.todex-agent/logs/todex-agentd-daemon.log`（不含 ANSI 颜色码；超过 10 MiB 时在启动时及运行中（Unix）每分钟检查并轮转为 `.1`…`.3`，最多保留 3 份旧日志）。TUI 退出时把本次日志自动保存到 `~/.todex-agent/tui-logs/`（目录 0700、文件 0600；没有事件时不生成 `.jsonl`，只保留最近 20 次）。`daemon start`、`restart` 和 `status` 会在监听地址下方逐行列出客户端可用的连接地址（`connect: ws://<IP>:<端口>/v2/ws (<网卡>)`）。

登录时自动启动 daemon（开机自启）：

```bash
cargo run -- daemon autostart enable    # 注册登录自启（可选 --host/--port/--data-dir 等覆盖）
cargo run -- daemon autostart status    # 查看是否已注册
cargo run -- daemon autostart refresh   # 原地迁移或加固已启用的登录自启项（保留原有参数与 PATH）
cargo run -- daemon autostart disable   # 取消
```

macOS 注册 `~/Library/LaunchAgents/com.todex.agentd.plist`（launchd `RunAtLoad`），Linux 注册 `~/.config/systemd/user/todex-agentd.service` 并 `systemctl --user enable`（同时尝试 `loginctl enable-linger`，失败则只在登录时启动；unit 带 `StartLimitIntervalSec=60`、`StartLimitBurst=5` 与 `RestartPreventExitStatus=2` 防止参数或配置错误时无限重启），Windows 写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\TodeXAgentd`。注册项都以前台 `daemon-run` 启动，参数与当时解析出的配置一致；`daemon stop`/`status` 对这种启动方式照常生效。`install.sh`、`update` 及 daemon 启动时会自动刷新归属当前二进制的旧版/缺保护注册项（不会启用已关闭的自启，也不会覆盖其他安装路径的注册项）；修改配置后需要重新 `autostart enable` 让新参数生效。

前台运行：

```bash
cargo run -- serve
```

### 使用 TUI 管理启动

```bash
cargo run -- tui
```

TUI 是 daemon 控制器，不再承载核心服务进程。可以在界面里查看当前监听地址、可连接 IP、数据目录、workspace 根目录、daemon pid 和运行时长。常用快捷键：

| 按键 | 作用 |
| --- | --- |
| `s` | 启动或停止 daemon |
| `r` | 重启 daemon |
| `a` | 切换开机自启（登录时自动启动 daemon） |
| `h` | 修改监听 IP |
| `p` | 修改监听端口 |
| `w` | 打开 workspace 根目录选择器，并保存到 `$TODEX_AGENTD_DATA_DIR/config.toml` |
| `q` / `Esc` | 退出 TUI；如果 daemon 已启动，它会继续在后台运行 |

也可以用方向键选择操作项，然后按 Enter 执行。workspace 根目录选择器中，Enter/Right 进入选中的子目录，Left/Backspace 返回上级，Space 把当前目录保存为移动端最高层目录；如果 daemon 正在运行，TUI 会用新目录重启 daemon。

### 指定监听地址和端口

```bash
cargo run -- serve --host 127.0.0.1 --port 7345
cargo run -- tui --host 127.0.0.1 --port 7345
```

真机扫码配对需要手机能访问后端监听地址。推荐在可信局域网内用：

```bash
cargo run -- tui --host 0.0.0.0 --port 7345
```

此时服务监听所有网卡，TUI 配对二维码会尽量写入当前局域网 IP，而不是不可访问的 `0.0.0.0`。监听主机为 `0.0.0.0` 或 `::` 时，TUI 的“可连接 IP”、`serve` 启动日志和 `daemon` 命令输出都会展开为各个已启用网卡的实际地址：默认路由对应的 IPv4 排在最前，回环地址排在最后，链路本地地址会被跳过；Docker、libvirt、Podman、CNI 等虚拟网桥和容器网卡（`docker0`、`br-<12 位十六进制>`、`veth*`、`virbr*`、`podman*`、`cni*`、`flannel*`、`cali*`、`lxcbr*`、`lxdbr*`）也会被跳过，但默认路由所在的网卡始终保留，Tailscale、WireGuard 等 VPN 网卡不受影响；约每 5 秒刷新一次，切换网络后会自动更新。`::` 在 Linux/macOS 默认是双栈，会同时列出 IPv4；在 Windows 上只列出 IPv6。

### 指定数据目录和 workspace 根目录

```bash
cargo run -- serve \
  --data-dir ~/.todex-agent \
  --workspace-root ~/projects
# 多个根目录可重复指定：
#   --workspace-root ~/projects --workspace-root /srv/repos
```

### 使用环境变量运行

```bash
export TODEX_AGENTD_HOST=127.0.0.1
export TODEX_AGENTD_PORT=7345
export TODEX_AGENTD_DATA_DIR="$HOME/.todex-agent"
export TODEX_AGENTD_WORKSPACE_ROOT="$HOME/projects"
# 多个根目录：
# export TODEX_AGENTD_WORKSPACE_ROOTS="$HOME/projects:/srv/repos"
cargo run -- serve
```

## 启动后检查

服务启动后会打印监听日志，以及每个客户端可用的连接地址，类似：

```text
todex-agentd listening host=0.0.0.0 port=7345 ...
client connect address url=ws://192.168.1.20:7345/v2/ws interface="en0"
client connect address url=ws://127.0.0.1:7345/v2/ws interface="lo0"
```

可以用以下接口确认服务正常：

```bash
curl http://127.0.0.1:7345/health
curl http://127.0.0.1:7345/v2/version
```

## WebSocket 连接验证

每个握手请求必须携带设备签名（`x-todex-*` header 或等价 `device_id`/`auth_ts`/`auth_nonce`/`auth_sig` query 参数），签名格式见 [device-verification.md](device-verification.md)。

发送状态查询消息：

```json
{
  "id": "status-1",
  "type": "codex.local.status",
  "payload": {
    "codexSessionId": "cdxs_local_1",
    "tenantId": "local"
  }
}
```

## 从 /v1 迁移到 /v2（已完成）

本次迁移删除了全部 `/v1/*` 接口（HTTP 与 `/v1/ws`）。要点：

- 旧 `/v1/ws` 的终端、本地 Codex 控制、Cloud Code、MCP 命令与事件流已并入 `/v2/ws`，同一连接可同时使用 `conversation.*` 与 `terminal.*` / `codex.*` 命令。
- 断线恢复不再使用 transport hello/chunk/ack 封装：连接建立后发送 `session.resume`，携带客户端持久化的 Codex session cursor，由服务端重放。
- WebSocket 消息上限统一为 8 MiB（聊天附件 base64 传输需要）。
- `/v2/version` 与 `/health` 一样免认证，供 daemon 自检使用；数据目录与 workspace 根目录只返回给带有效设备签名的请求。

部署顺序：

1. 本版本 Backend 已删除 `/v1/*`，Backend 与 Desktop/TodeX_app 必须同步升级发布；旧客户端访问本版本 Backend 会在 `/v1/*` 上得到 404。
2. 无法同步发布时的过渡方案：先部署同时提供 `/v1` 与 `/v2` 的过渡版本，客户端切换完成并通过 E2E 后，再部署本版本。

回滚说明：本版本 Backend 与客户端需一起回滚（只回滚 Backend 会让新客户端缺少 `/v2` 资源接口与统一 `/v2/ws` 命令面；只回滚客户端会让旧客户端撞上已删除的 `/v1`）。认证方式在本版本更换为设备签名：回滚后已配对设备需要重新走旧版 token 流程；除此之外数据格式未变（conversation folder、workspace 缓存均沿用）。

## 常见错误

### 绑定端口失败

原因通常是端口被占用。换一个端口即可：

```bash
cargo run -- serve --port 7346
```

### `codex` 不存在

把 `TODEX_AGENTD_CODEX_BIN` 指向正确路径，或确认 `codex` 已在 `PATH` 中。

### WebSocket 消息返回 `UNAUTHENTICATED`

确认该设备已在后端完成设备验证（`devices.json` 中存在记录且未被吊销），并且 WebSocket 握手 URL 携带覆盖完整查询串的设备签名参数（`device_id`/`auth_ts`/`auth_nonce`/`auth_sig`）。签名校验与防重放规则见 [device-verification.md](device-verification.md)。

### `codex.local.start` 返回 `INVALID_CWD`

`payload.cwd` 必须是本机已存在目录。

## 推荐最小流程

```bash
cargo check
cargo run -- serve
```

然后用另一个终端验证：

```bash
curl http://127.0.0.1:7345/health
```

## GitHub Release updates

Official release packages automatically check `youtonghy/TodeX_backend` on GitHub
before `serve`, `tui`, or a new `daemon start`. `daemon restart` stops the old daemon
first, then updates before starting the replacement. An already-running daemon
returned by `daemon start` is left alone. Updates are installed only at these launch
boundaries.

A running daemon also checks every 6 hours. When a newer release exists, it waits
until no Agent has run for 5 continuous minutes: no conversation turn, no local
Codex adapter, and no Agent start or CLI install/upgrade in progress. It then stops
itself and launches `daemon start` with the same host, port, data directory, and
workspace roots, which installs the update before starting the replacement.
Clients reconnect during the gap, which includes the download. Only a turn started
in the instant between the final idle check and shutdown can be interrupted, and it
is recovered as interrupted like after any daemon stop. The handoff's output is appended to the daemon log. If the replacement
comes back on the old version (for example, the release lacks this platform's
asset), the daemon does not retry that version until a newer release appears or it
is restarted manually. Foreground `serve` and `tui` servers are not restarted.
`TODEX_AUTO_UPDATE=0` in the daemon's environment, or `auto_update = false` under
`[update]` in `config.toml`, disables these checks as well (`todex-agentd about` reports
the effective value; the local admin API's `PUT /v2/local-admin/config` applies a
changed `autoUpdate` to the running daemon at once).

Eligibility requires **both** the release workflow's `TODEX_RELEASE_BUILD=1`
compile-time marker and a strict stable `TODEX_BUILD_VERSION=X.Y.Z` other than
`0.0.0`. Ordinary
`cargo run`, debug builds, and unversioned builds perform no update network calls.
Only newer stable releases are considered; no downgrades or prereleases.
Supported update platforms match the release matrix: Linux x64 and arm64 (GNU),
macOS arm64, and Windows x64 and arm64. An update keeps the running binary's
architecture, so an x64 build running under emulation on Windows ARM keeps
receiving x64 updates; install the `windows-arm64` asset once to switch to the
native build. The macOS release binary is code signed with a stable identity
(see [RELEASING.md](RELEASING.md)), so the Screen Recording and Accessibility
permissions that Computer Use needs survive in-place updates as long as the
binary stays at the same path. The Linux builds are linked with `cargo zigbuild` against glibc 2.28,
so they run on Debian 10, Ubuntu 20.04, RHEL 8, and newer; the release workflow fails
if a binary requires a newer glibc symbol.

```sh
# Read-only JSON status (also reports enabled=false for development builds)
todex-agentd update --check
# Repository, current/latest version, and auto-update state as JSON
todex-agentd about
# Install now, without starting or stopping a service
todex-agentd update
# Disable automatic startup updates; manual update remains available
TODEX_AUTO_UPDATE=0 todex-agentd serve
# or persistently, in $TODEX_AGENTD_DATA_DIR/config.toml:
#   [update]
#   auto_update = false
```

The `update` command accepts the normal `--data-dir` and other server configuration
flags to find your daemon. Stop running backend instances before manual installation;
installation refuses when the configured managed daemon is running. Use `daemon
restart` to deliberately stop and update that daemon. Installations must reside in
a directory writable by the current user; the updater never elevates privileges.
In PowerShell, disable automatic startup updates with `$env:TODEX_AUTO_UPDATE="0"`.

With `TODEX_AGENTD_DEPLOYMENT=container` (or `server.deployment = "container"`), the
container image is the update unit: automatic updates stay off regardless of
`TODEX_AUTO_UPDATE`, and `todex-agentd update` prints that the binary is managed by the
image, changes nothing, and exits 0. `update --check` still reports the latest release.

The updater checks the exact release tag, platform asset name, HTTPS GitHub URL,
size limits, and `SHA256SUMS`, then runs the downloaded executable's `--version`
with a timeout before replacing the installed file. The workflow publishes both
human-downloadable archives and raw executables for this mechanism. A release
without the raw asset or checksum is skipped without changing the old binary.
Network, checksum, permission, or validation failures are reported to stderr and
automatic startup continues on the current version. GitHub metadata checks have
a 10-second deadline; each asset download has a 120-second timeout. Offline startup
may therefore wait up to the metadata timeout. Set the opt-out above when network
checks must not delay service startup.

The old executable is retained beside the installation as
`*.previous-<UTC timestamp>-<id>`; its path is printed when an update installs.
Backups older than 30 days, dated by that timestamp (or by file modification time
for earlier `*.previous-<uuid>` copies), are removed at each launch and each
daemon update check. Other files are never touched. Replacement failures restore the old
file, and immediate process-launch failures restore it as well. If a newer backend
starts but later fails, stop it, restore that printed backup to the original
executable filename, and launch with automatic updates disabled. This is a binary
rollback, not a data migration rollback. Old backups can be removed after verifying
the new version. A concurrent update is refused using a sibling `*.update-lock`
directory. If the updater is forcibly killed, inspect the installation and backup
first, then remove the abandoned lock directory before retrying.

### Install script (macOS / Linux / WSL)

`install.sh` at the repository root manages the prebuilt binary end to end:
`install` (default) downloads the latest release `.bin` asset for the detected
platform, checks that `SHA256SUMS.sig` is the release key's signature over
`SHA256SUMS` (with an installed `todex-agentd` when it can, otherwise with
OpenSSL 3) before trusting the checksums, verifies the checksum, validates the
executable's `--version`, installs
to `~/.local/bin` (override with `--prefix` or `TODEX_INSTALL_DIR`), and restarts
a running managed daemon. The running daemon is stopped only after the new release
is verified, the swap takes the same `*.update-lock` as the built-in updater, and
one rollback copy is kept. The restart skips the startup self-update, but later
launches and the running daemon still update to the latest release. A daemon the
script restarts after a `--version` install has automatic updates disabled; set
`TODEX_AUTO_UPDATE=0` to keep later launches on that version too. `update`, `status`, and `uninstall` cover
the rest of the lifecycle; `uninstall --purge` also removes the data directory and
needs `--yes` when no terminal is available to confirm (for example, when piped
from `curl`). A `data_dir` redirect in that directory's `config.toml` is reported
but not deleted. Releases up to v2.3.6 predate signing: the script warns and
checks only their checksum. When the signature cannot be checked at all (no
OpenSSL 3, e.g. stock macOS with LibreSSL, and no installed `todex-agentd` that
can verify) it refuses to install unless `--allow-unverified` is given. Typical
usage:

```bash
curl -fsSL https://raw.githubusercontent.com/youtonghy/TodeX_backend/main/install.sh | bash
```
