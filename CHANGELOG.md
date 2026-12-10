# Changelog / 更新说明

## 0.6.0 (2026-12-10)

- 默认开启文本脱敏，覆盖 MCP 响应、委派上下文、任务验收、工作区账本和委派报告。JSON 响应通过 `redacted_secrets` 返回计数。`batch_read` 支持在脱敏后按原行号续读。
- `--read-root` 现支持 `workspace_snapshot`、`code_search`、`code_outline` 和 `batch_read`。`safe_patch` 支持静态与任务级写围栏和 `expected_sha256`，并拦截脱敏占位符写回。
- `delegate --isolate` 使用仓库外的 Git worktree。成功时返回独立分支和提交，`--export-patch-only` 可导出补丁。失败或 worker 异常退出时，网关保留失败补丁并回收 checkout。
- `delegate --detach` 派单后返回任务 ID 和 worker PID。`gemlatch wait` 通过回环接口等待并读取持久化报告。模型冷却随网关保留，限流返回退出码 `15` 和 `retry_after_sec`。
- 派单脚本透传隔离、后台执行和任务级写围栏参数，并以仓库相对路径指定子目录的验收工作目录。中英文示例与安装生成的委派规则都列出 `15`（`rate_limited`）。
- Rust 与 TypeScript 大纲新增声明起止行，`git_diff` 新增带预算的符号和公共 API 变更摘要。`workspace_snapshot(include_preflight=true)` 新增 Git、项目清单和 CI 预检。
- `read_image` 继续通过 `--enable-read-image` 选配。Gemini Web 的本机图片输入使用 `delegate --attach`。锁文件没有新增 crate。

## 0.5.2 (2026-12-09)

### ✨ 本机图片与文档多模态支持、三态只读白名单与 Gemini Web 线上稳定性关键修复

- **模式二原生附件通道（`gemlatch delegate --attach <FILE>` / `--attach-any`）**：
  - 支持在委派任务时通过 Chrome CDP 原生上传本机图片（PNG/JPEG/WebP/GIF 等）、PDF、文本与多文件附件直达 Gemini Web 视觉管线，兼容 `@alias/rel/path`、工作区相对路径与绝对路径，同步接入 `delegate-batch` 清单（`attach` / `attach_any`）及 `examples/dispatch-delegate.{ps1,sh}`（`-Attach` / `-AttachAny`、`--attach` / `--attach-any`）。
  - **Fail-Closed 安全白名单**：默认仅允许 `workspace_root ∪ extra_read_roots` 内、`<= 20 MiB` 的普通文件，禁止 `..` 穿越与符号链接逃逸，默认拦截敏感文件名（`.env*`、`id_rsa*`、`id_ed25519*`、`id_ecdsa*`、`id_dsa*`、`*.pem`、`*.p12`、`*.key`），且始终禁止受保护网关控制文件（`allowlist.toml`、`secret.key`、`current-mcp-url.txt`、`.runtime` — 即使传入 `--attach-any`）；自动剥离 Windows `\\?\` 前缀以兼容 Chrome `DOM.setFileInputFiles`。
  - **高可靠上传与就绪校验**：优先采用 `Page.setInterceptFileChooserDialog` + 两步菜单受信任点击触发 `Page.fileChooserOpened`（任何退出路径均保证关闭拦截），并内置 `DOM.getDocument` → `DOM.querySelector` 回退与 `selectors.toml` 覆写（`upload_button` / `upload_menu_item` / `file_input` / `attachment_preview`）；发送 Prompt 前强制等待预览芯片就绪（无加载动画、图片 `complete && naturalWidth > 0`、无配额/错误弹窗，可通过 `GEMLATCH_ATTACH_TIMEOUT_SEC` 配置），失败直接返回确定性错误码（`1` / `12`），绝不静默丢附件继续发消息。
- **三态 `SandboxPath` + `extra_read_roots` 只读目录白名单 + Opt-in `read_image` MCP 工具**：
  - 彻底解耦读写与执行路径边界：`resolve_existing_in_root` 严锁 `--root`（供 `shell_exec`、`git_diff`、`safe_patch`、`acceptance_cwd` 使用），`resolve_existing_readable` 支持 `--read-root <DIR|alias=DIR>` 与 `allowlist.toml` 中 `extra_read_roots`（数组或 `[extra_read_roots]` 别名表），`resolve_for_write` 严禁写入外部只读目录；启动阶段 fail-closed 拒绝不存在目录、`/`、`C:\`、`$HOME`（除非显式 `--allow-broad-read-root`）及覆盖网关控制目录的配置；`/local/workspace` 热切完整保留 CLI 标志，并仅向本机回环暴露 `read_roots` 与 `protected_paths`。
  - 新增标准 MCP 2025-11-25 多 `ContentBlock` 支持与 opt-in 只读工具 `read_image`（`--enable-read-image` / `allow_read_image = true`，`readOnlyHint: true`，默认 `2 MiB` / 硬顶 `8 MiB` TOCTOU 安全流式限读，纯 Rust 魔数校验与 PNG/JPEG/WebP/GIF 宽高解析，拒收 SVG/HTML/HEIC/BMP/文本，绕过 96 KiB `max_response_bytes`，`/health` 新增 `read_image` 与 `extra_read_roots_count`）。
  - **重要实测说明**：经真机实测确认，Gemini Web Developer Mode 云端 MCP 桥当前会剥离工具返回的 `ImageContent` 图像块仅透传文本元数据，因此 `read_image` 保持 opt-in（适用于支持 MCP `ImageContent` 的客户端如 Claude Desktop / Cursor / Antigravity 及后续 Gemini 升级），**在 Gemini 网页端读图请使用 `gemlatch delegate --attach`**。
- **Gemini Web 线上稳定性关键修复（Nano Banana 3 冷启动 & 内联 v2 审批卡 & 断线恢复）**：
  - **内联审批卡片兼容**：适配 Gemini Web 将工具确认卡迁入 `message-content` 内联 `<remy-confirmation-card-v2>` 的前端变更，并过滤已禁用（`disabled` / `aria-disabled="true"`）的历史卡片，修复审批等待期间被误判完成并提前发送催促导致卡片取消的线上故障。
  - **冷启动与重页加载优化**：新对话优先复用空闲 `/app` 标签页并切前台防浏览器节流，允许 `readyState == "interactive"` 在输入框与门禁控件就绪后提前放行，新增 `GEMLATCH_READY_TIMEOUT_SEC`（默认 `60s`）并在发前失败时自动关闭泄漏标签页。
  - **审批/只读 Nonce 闭环与 CDP 重连加固**：引入 `src/delegate/monitor.rs` 与 `src/gemini_probe.js`，强化只读 `recon` / `review` nonce 定界提取、单次追问恢复、部分报告落盘以及 CDP 观测断线重连。
- **开源协议迁移与测试隔离**：
  - 自 `v0.5.1` 之后整体切换为 `GPL-3.0-only` 并新增 `NOTICE` 保留历史 MIT 归属声明；修复 `tests/core_tools.rs` 共享 `CARGO_TARGET_DIR` 竞争与 `tests/delegate_e2e.rs` 宿主 `GEMLATCH_*` 环境变量泄漏，全量测试增至 201 项。

## 0.5.1 (2026-12-05)

### ✨ 首跑闭环、一键接入主 Agent、Allow 实时提醒与社区 Linux `sh` 修复

- **一键接入主 Agent 自动外包（`gemlatch install-rule`）**：
  - 新增 `gemlatch install-rule --agent antigravity|claude|cursor --mention <AppName>`（支持 `--lang zh|en`、`--scope global|project`、`--ui-mode`、`--web-model`、`--output`、`--dry-run`、`--force`），自动探测本机 `examples/dispatch-delegate.{ps1,sh}` 真实绝对路径、填入应用名并默认附带 `-AutoSwitchWorkspace` / `--auto-switch-workspace`，彻底解决全局规则跨项目找不到脚本与越界报错问题。
  - Antigravity 自动写入 `~/.gemini/config/rules/gemlatch-delegation.md`（保留 `trigger: always_on` frontmatter）；Claude Code 使用幂等标记块安全更新 `~/.claude/CLAUDE.md` / 项目 `CLAUDE.md`（不破坏已有内容）；Cursor 写入 `.cursor/rules/gemlatch-delegation.mdc`。
  - 同步升级 `examples/delegation-rule.md` 与 `examples/delegation-rule.en.md`（移除过时 `v0.4` 标注、改用显式 `<GEMLATCH_DIR>` 绝对路径占位符、补齐单轮写任务书+派单范式与退出码 `10` 停手防烧额度红线）。
- **Allow / Deny 授权卡片实时提醒（100% 合规，绝不自动点击）**：
  - `delegate` Watchdog 首次检测到 Gemini Web 弹出 Allow / Deny 卡片时，立即在 `stderr` 输出响铃提示（`\x07`）并异步触发轻量系统桌面通知（Windows 托盘气泡 / macOS `osascript` / Linux `notify-send`），避免 Chrome 被 IDE 遮挡导致白等超时；设置 `GEMLATCH_NO_NOTIFY=1` 可关闭桌面通知，不影响 `stdout` JSON 格式。
- **`gemlatch doctor` 诊断增强与模块化拆分**：
  - 新增 **`tunnel`** 检查（回环探测 `127.0.0.1:4040/api/tunnels` 与 `.runtime/processes.json` 非敏感元数据，绝不读取密钥；未检测到时给出 `[WARN]` 不破坏退出码，`--skip-cdp` 下同样生效）与 **`gemini_language`** 检查（读取 `document.documentElement.lang`，非 `en*` 页面标 `[WARN]` 提示切换 English (US) 以显示 Developer Mode 入口）。
  - 将 `src/delegate/doctor.rs` 拆分为 `src/delegate/doctor/{mod.rs, checks.rs}` 提升可维护性，并更新 Windows CDP Hint 优先引导 `.\scripts\start-chrome.ps1`。
- **Windows 一键启动体验全面打磨**：
  - `scripts/start.ps1` 与 `scripts/rotate-key.ps1` 默认隧道由 `cloudflared` 切换为 `auto`（优先 `ngrok`，未安装自动回退 `cloudflared`），支持将显式 `-NgrokDomain` 自动保存至 `.runtime/ngrok-domain.txt` 供后续双击自动复用，并完善双路线隧道指引（30 秒免注册体验 `cloudflared` vs 长期稳用 `ngrok` 免费静态域名）。
  - 新增 `scripts/start-chrome.ps1`（自动定位 `chrome.exe` 并带独立 `--user-data-dir` 拉起 CDP 9222）与 `scripts/start-delegate.bat`（双击一键启动模式二网关，成功后自动检测并拉起调试版 Chrome 9222，并提醒首次 8→10 工具切换需在 Developer Mode 刷新）；`scripts/start.bat` 支持 `%*` 参数透传；同步加入 Windows Release ZIP 打包清单。
- **Linux / Unix `shell_exec` 默认 `sh` 兼容（感谢首位社区贡献者 [@Hilo114](https://github.com/Hilo114)，PR [#4](https://github.com/DicSeek/gemlatch/pull/4)）**：
  - 修复非 Windows 平台上 `Shell::default()` 与 `shell_exec` 默认尝试调用 `powershell` 的问题，统一对齐 `Shell::platform_default()`（Windows 默认 `powershell`，Linux/macOS 默认 `sh`），并按平台区分 `SERVER_INSTRUCTIONS` 与 `shell_exec` 工具 schema 描述。
- **文档与首跑排障完善**：
  - 中英文 `README` Quick Start 补齐第 6 步（`gemlatch install-rule` 自动接入）、`gemlatch doctor` 排障入口及醒目 `[!IMPORTANT]` 提示框（明确提醒新对话必须 `@<你的应用名>` 激活 MCP 工具、装规则后需新开主 Agent 对话）。
  - `docs/delegate-guide.md` 与 `docs/setup.md` 补齐真实 `gemlatch doctor` 输出样例、`install-rule` 参数表、模式一升模式二刷新提醒以及 Allow / Deny 授权窗口 3 招合规降弹窗 FAQ。

## 0.5.0 (2026-12-04)

### ✨ 开发者体验升级：`gemlatch doctor`、`-Tunnel ngrok` 与首跑防坑修复

- **新增一键诊断子命令 `gemlatch doctor`**：串联检查本地网关可达性（`GET /health` 新增 `version` 字段）、`enable_delegate` 开关、Chrome 136+ 独立 profile CDP 9222 连接、Gemini 标签页、登录态与输入框就绪状态（附当前 `ui_mode` / `web_model`）；支持 `--format text|json` 与 `--skip-cdp`（仅检查模式一网关），并对每一项失败给出具体可执行的修复 `Hint`。
- **Windows 一键脚本原生支持 `ngrok` 隧道**：`scripts/start.ps1` 新增 `-Tunnel cloudflared|ngrok|auto`（默认保持 `cloudflared` 向后兼容，`-Tunnel auto` 优先使用 `ngrok`）与可选 `-NgrokDomain`（及 `$env:GEMLATCH_NGROK_DOMAIN` 静态域名与注入校验），绕过系统代理轮询 `127.0.0.1:4040/api/tunnels` 获取公网 HTTPS 地址并检测 4040 端口冲突；`scripts/stop.ps1`、`scripts/rotate-key.ps1`（轮换密钥自动沿用上次隧道类型与域名）及 `scripts/verify-public.ps1` 同步支持双隧道并持久化 `Provider`/`Domain`。
- **修复新用户首跑必踩坑与文档对齐**：
  - `examples/dispatch-delegate.ps1` 与 `examples/dispatch-delegate.sh` 新增便携 Release 解压根目录 `../gemlatch(.exe)` 查找（位于 `PATH` 之后、`../target/release/gemlatch(.exe)` 之前），下载预编译包即可直接运行派单脚本。
  - 修正 `docs/delegate-guide.md` 中 Windows PowerShell 启动 Chrome 136 远程调试命令（自动定位 `chrome.exe` 常见安装路径、空值保护并正确展开 `$env:LOCALAPPDATA`）。
  - 对齐 `README.md`、`README.zh-CN.md` 与 `docs/setup.md` 中的密钥路径说明：明确手动 CLI `--key-file ./secret.key` 首次启动自动生成（Unix `0600` 权限），Windows `start.bat` / `scripts/start.ps1` 存放于 `.runtime/secret.key`。
- **测试补全**：新增 `gemlatch doctor` 单元测试与 `tests/delegate_e2e.rs` 全状态/双格式端到端测试。

## 0.4.2 (2026-12-04)

### ✨ 新建文件支持、安全加固、构建溯源与工程整理

- **默认安全模式支持新建文件（`safe_patch` `create: true`）**：`safe_patch` 新增显式 `create: true` 语义，支持在默认沙箱模式下安全创建新文件（自动补建父目录、严格校验沙箱与受保护路径），并完整纳入原子快照与 `rollback_last` 回滚链路。
- **安全边界与权限加固**：快照回滚保留原始文件权限；收紧 Python allowlist 与命令/shell 校验；补齐 MCP HTTP 请求体上限、鉴权恒定时间校验及 Windows junction/symlink 越界防护测试。
- **文本哨兵收紧与核心模块拆分**：`GEMLATCH_DONE:` 文本哨兵默认不采信，仅在显式开启 `--allow-text-sentinel`、`task_id` 匹配且未配置服务端 `--acceptance` 门时作为兜底；将 `src/delegate`、`src/tools`、`src/typescript`、`src/main` 机械拆分为模块化子目录，消除 clippy `too_many_arguments` 与 Linux 平台测试编译告警。
- **CI 矩阵、SLSA 构建溯源与文档重构**：CI 新增 `macos-latest` 与独立 `fmt & clippy` 任务；GitHub Release 新增 `actions/attest-build-provenance@v2` 构建溯源证明；精简中英文 `README` 并拆分 `docs/setup.md`、`docs/reference.md`、`docs/internal/cdp-findings.md` 与 `examples/README.md`，同步补齐 Chrome 136+ 独立 `--user-data-dir` 说明。

## 0.4.1 (2026-12-03)

### 🐛 关键缺陷修复与跨平台加固

- **Antigravity / Cursor 规则模板修复**：为 `examples/delegation-rule.md` 与 `examples/delegation-rule.en.md` 补齐 Antigravity 必需的 `trigger: always_on` YAML frontmatter（修复复制到 `~/.gemini/config/rules/` 被静默丢弃的问题），补充 Cursor `.mdc` 说明，将不存在的 `acceptance_results` 字段更正为 `acceptance_summary` / `acceptance_history`，并移除示例中硬编码的内部模型名 `Hydrogen`。
- **PowerShell 5.1 崩溃与派单脚本修复**：`examples/dispatch-delegate.ps1` 改用 UTF-8 `System.Diagnostics.Process` 捕获子进程输出（修复 PS 5.1 下 `$ErrorActionPreference = 'Stop'` + `2>` 遇任意 stderr 即抛 `NativeCommandError` 崩溃的问题），为 `Invoke-WebRequest` fallback 补加 `-Proxy $null`；`dispatch-delegate.ps1` 与 `dispatch-delegate.sh` 移除默认强锁 `Hydrogen`（改为按 CLI 默认不强制），并在 `--batch-file` / `-BatchFile` 模式下补齐工作区自动热切（`workspace set`）。
- **Rust 运行时、验收门与交叉审查修复**：
  - `src/exec.rs`：`AllowlistExecutor` 剥离 Windows `\\?\` verbatim 工作目录前缀，并改为复用 `process::run_with_capture` 进程树监管（Windows Job Object / Unix 进程组），避免超时或 `/abort` 残留孙进程。
  - `src/tools.rs`：`report_task_done` 的 `ExecutionGuard` 总超时上限随验收命令数放大至最高 `3600s`；修复 `--unrestricted-fs` 下 `code_search` 对工作区外路径/单文件传相对 `glob` 失效的问题。
  - `src/gemini_dom.rs`：`--web-model` 菜单匹配改用 Unicode 分词（`/[^\p{L}\p{N}]+/u`）与两轮精确优先匹配；`parse_sentinel` 跳过围栏代码块并补充 `risk_points` 透传。
  - `src/delegate.rs`：`parse_review_findings` 支持剥离 Markdown 修饰（如 `**VERDICT: APPROVE**`）、屏蔽否定语境误判，且仅统计行首 `[BLOCKER]`/`[WARNING]` 标签（修复 `"No [BLOCKER] or [WARNING] issues found."` 被误判为退出码 `14` 的缺陷）。
  - `src/main.rs`：本地控制面 `local_headers` 补拦 `via`、`x-forwarded-host`、`true-client-ip`。
- **运维脚本、行尾与文档同步**：`scripts/stop.ps1` 补齐便携版根目录 `gemlatch.exe` 匹配；`scripts/start.bat` 安全剥离尾随反斜杠；`examples/allowlist.node.toml` 补充 Windows `node` 入口示例；`.gitattributes` 补齐 `*.sh text eol=lf`；同步修正 `README.md`、`README.zh-CN.md`、`docs/delegate-guide.md` 与 `docs/cdp-findings.md` 的退出码、字节上限、参数名与临时 allowlist 路径；精简三平台 Release 归档体积并新增 README 演示 GIF。

## 0.4.0 (2026-12-02)

### ✨ 核心新增：服务端验收门、交叉审查、批量队列与精细退出码

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **服务端验收门（`--acceptance` / `--acceptance-note` / `--acceptance-cwd` / `--acceptance-timeout-sec` / `--max-acceptance-retries`）**：`report_task_done` 触发服务端真实执行验收命令（支持 `preset:<name>`），未通过则自动打回 Web 端修错直至通过或耗尽重试上限。
- **两层紧凑汇报（`--max-stdout-bytes` 默认 `3072` + `--report-path`）**：stdout 严格控制在 `<= 3 KiB` 内进一步节省主代理上下文，完整报告自动落盘 `.mcp-trash/reports/<task_id>.json` 按需读取。
- **第二会话独立交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` 时返回退出码 `14`。
- **批量顺序队列（`gemlatch delegate-batch --batch-file`）**：顺序执行 JSON 清单中的多个独立子任务，支持 `--stop-on-error` 与优先级退出码聚合。
- **候选模型回退与精细退出码**：`--web-model` 支持逗号分隔或重复传参的候选列表（如 `"Hydrogen,Pro"`）；细化标准退出码体系（`0–7`、`10–14`），并同步更新 Windows/Linux/macOS 派单脚本与规则模板。
- **文档、多语言预设与合规说明**：`README.md` 升级为英文主文档并配套 `README.zh-CN.md`（同步更新三平台 Release 打包清单），新增主代理额度对比配图、`examples/allowlist.{python,node,go}.toml` 多语言白名单预设，以及 100% 官方原生 MCP 合规与账号安全专章。

## 0.3.0 (2026-12-02)

### ✨ 核心新增：`delegate` 闭环 + 本地任务总线 + 纯 Rust CDP

- **本地任务总线与控制面（`src/task_bus.rs`）**：支持 10 状态任务生命周期、`.mcp-trash/tasks.json` 原子持久化与 symlink/损坏 fail-closed、`tokio::sync::watch` 秒级唤醒及 `McpHeartbeat` 实时工具追踪；受 `local_only` 中间件与 `--enable-delegate` 双重门禁保护的 `/local/tasks*`（含 `/wait`、`/cancel`、`/finalize`）及扩展 `/health`。
- **2 个显式开启的委派 MCP 工具**：仅在 `--enable-delegate` 或 `allowlist.toml` 中 `enable_delegate = true` 时暴露 `get_pending_task`（纯只读）与 `report_task_done`（`readOnlyHint=false, destructiveHint=false, idempotentHint=true`），默认模式严格保持 8/9 工具零回归。
- **纯 Rust 无 TLS 回环 CDP 客户端与 DOM 适配层（`src/local_http.rs`、`src/cdp.rs`、`src/gemini_dom.rs`）**：严格 URI authority 校验拒绝非回环与 userinfo 绕过；中英文双语选择器与 Allow/Deny 识别、防对话正文误报 Captcha/限流、支持外部 `--selectors <toml>` 覆盖与 `GEMLATCH_DONE:` 哨兵兜底。
- **`gemlatch delegate` 与 `gemlatch task` 子命令（`src/delegate.rs`）**：单命令阻塞式委派、独立新标签页（`--new-chat`）与会话精准续接（`--continue`）、防空转双信号 Watchdog、所有退出路径终态闭环回写（零幽灵任务）、合法 `<= 16 KiB` JSON/Markdown 报告与 `0/1/2/3/4/5` 标准退出码。
- **`--ui-mode` / `--web-model` 硬性门禁与模型/模式观测**：支持 CLI 参数与 `GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL` 环境变量；按 `ensure_ui_mode` → `ensure_web_model` → 发前 `probe_page` 复核执行 fail-closed 校验（未达标即取消任务并退出码 `1`）；`selectors.toml` 新增 `mode_button`、`model_picker`、`model_option` 覆写字段；`probe-cdp` 与委派报告同步输出 `ui_mode` / `web_model`。
- **`--version` / `-V` 与最终会话 URL 自动回写**：`gemlatch --version` / `-V` 输出当前版本号；Watchdog 检测到新对话由 `/app` 跳转到 `/app/<id>`（或 `/u/<n>/app/<id>`）时自动去重回写 `delegate-session.json` 并同步到最终报告（绝不退化覆盖）。
- **本机回环零重启热切工作区（`GET/POST /local/workspace`、`gemlatch workspace`、`delegate --workspace`）**：新增受 `local_only` 中间件保护（经公网隧道一律 `403`）的工作区热切控制面，支持在无活跃任务与飞行中工具调用时（忙碌返回 `409 Conflict`）毫秒级切换工作区而无需重启网关或重连隧道；支持 `gemlatch workspace get/set` 与 `gemlatch delegate --workspace <dir>` 自动切换。
- **可选自由文件系统模式（`--unrestricted-fs` / `allow_unrestricted_fs = true`）**：默认保持严格 `--root` 安全沙箱不变；显式开启后 8 个原生工具与 `shell_exec` 支持任意绝对路径与跨目录访问（含跨目录 `safe_patch` 原子快照与 `rollback_last` 回滚、跨目录 `git_diff`），同时通过 `SandboxPath` 受保护路径黑名单始终禁止模型读取、搜索或修改 `allowlist.toml` 与 `secret.key`；`/health` 新增 `fs_mode` 与 `unrestricted_fs` 字段。
- **开箱即用 `examples/` 模板与 Release 发行包补全**：`examples/` 新增省额 5 法则中英文 Delegation Rule 模板与支持 `-AutoSwitchWorkspace` / `--auto-switch-workspace` 及自由模式感知的 Windows/macOS/Linux 单回合派单脚本；三平台 Release 压缩包统一打包完整 `docs/` 与全部 `examples/` 文件。

## 0.2.0 (2026-12-01)

### ✨ 核心新增与增强

- **96 KiB 只读输出与精确续读**：批量文件读取和代码搜索的默认响应上限由 32 KiB 提升至 **96 KiB**（可通过 `max_response_bytes` 配置）；触发截断时保留完整行，并在末尾输出结构化续读清单（文件、已读行号及剩余起止行号）。
- **按文件查看完整 `git_diff`**：新增只读 Git Diff 能力，支持按工作区相对路径过滤、暂存区（`staged`）、指定 `base_ref` 对比及自定义上下文行数；内置路径防穿越校验与外部 Git 环境变量隔离，超长时标明截断位置。
- **TypeScript / TSX 符号大纲**：代码大纲在 Rust（`.rs`）之外新增 `.ts` / `.tsx` 支持，可提取带 1-based 行号的顶层类型、函数、类方法及导出组件签名，自动跳过 `.d.ts`、`dist` 和 `node_modules`。
- **可选自由 Shell（`shell_exec`）**：支持在工作区或子目录执行 PowerShell / CMD 命令，内置 Windows UTF-8 编码处理、超时/取消时整棵进程树清理（Windows Job Object / Unix 进程组），以及超长输出的头尾保留截断（保留首部与末尾报错摘要）。

### 🔐 安全与工程改进

- **Safe-by-Default 单仓双模式**：`shell_exec` **默认关闭**——默认启动仅暴露 8 个受控工具，直接调用 `shell_exec` 会返回 `-32601 (METHOD_NOT_FOUND)` 并在执行层拦截；仅当配置 `allow_shell_exec = true` 或传入 `--enable-shell-exec` 时开启完整 9 工具模式。`/health` 同步返回 `tools` 数量与 `shell_exec` 状态。
- **去硬编码与依赖清理**：`--key-file` 改为可选参数（缺省解析为可执行文件同目录下的 `secret.key`）；清理未使用依赖并完善 `.gitignore`（新增 `*.key`、`.claude/`、`HANDOFF.md` 等）。
- **测试补齐**：新增双模式隔离、进程树超时/取消回收、96 KiB 续读、单文件/暂存区 `git_diff` 及 TS/TSX 大纲回归测试，`fmt / clippy / test` 全部通过。
