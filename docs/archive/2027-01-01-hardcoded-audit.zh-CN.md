# 硬编码与架构耦合审计（分批）

状态：第一批至第六批已写入，等待下一批指令；本文只收录已核对的非测试源码命中（`src/`）。
方法：`Grep` 统计 + 抽样读源码核对行号；测试模块（`#[cfg(test)]` 之后）不作为问题证据。

## 1. 模型 / Provider 由字符串子串判定

| 位置 | 现象 | 架构影响 |
| --- | --- | --- |
| `src/llm/client.rs:191-200` | 用 `base_url` / `model` 的 `contains("anthropic" / "deepseek" / "minimax" / "mimo")` 推断 `LlmProvider` | 新 provider 或自定义网关必须改分支，误判直接走错协议 |
| `src/llm/client.rs:396-401` | 401 错误文案按 `base_url.contains("deepseek")` 特判中文提示 | 错误处理与 provider 身份耦合在字符串里 |
| `src/llm/message_pipeline.rs:502-507` | 是否走 deepseek reasoning 处理由 `provider_env_id` 或 `model.contains("deepseek")` 决定 | 能力判定散落在请求管线，而非模型元数据 |
| `src/core/config/models.rs:261-266` | `is_deepseek_reasoner_model` / `is_thinking_model` 按模型名前缀硬编码 | 每加一个推理模型就要改函数 |
| `src/ui/utils/cost.rs:100-135` 起 | 计费表按 `lower.contains("o3" / "o1" / ...)` 硬编码单价 | 价格变更需发版，且子串匹配会误伤模型名 |

方向：把协议类型、推理能力、上下文窗口、价格作为 provider/model 注册表字段（配置或 `ModelInfo`），调用点只读字段。

## 2. 工具名字面量跨层重复

`ToolName`（`src/core/tools/constants.rs`）是注册名唯一真相源，但各层仍直接比较或列举字符串：

- `src/runtime/control_requests.rs:912`（`"Bash" | "shell"`）
- `src/runtime/confirmation_bridge.rs:59`、`src/runtime/confirmation_bridge/tool_confirmation.rs:220`
- `src/ui/components/confirmation_dialog.rs:352`（`"Bash" | "MultiEdit" | "Skill"`）
- `src/ui/services/stream/agent_task.rs:38`（`"Agent" | "Bash" | "BashTask" | "Skill"`）
- `src/core/tools/result_budget.rs:50`（`"Bash" | "Shell" | "PowerShell"`）
- `src/agent/loop_engineering.rs:85`、`src/core/policy/settings_rules.rs:172`、`src/core/permission_rules/mod.rs:243`
- `src/core/policy/policy_engine.rs:319`、`src/core/policy/policy_engine.rs:1047`
- `src/agent/sensitive_paths.rs:1297`、`src/agent/subagent/progress.rs:232`、`src/types/mod.rs:1764`
- `src/core/config/runtime_bootstrap/agent_runtime.rs:353/375/388/419`

影响：改注册名或增删工具时需要全局搜索，UI 与 runtime 直接耦合工具领域名，容易漏改导致权限/确认/展示不一致。
方向：统一使用 `ToolName::as_str()` 或 `ToolName` 枚举，UI/runtime 通过能力标记而非具体工具名判断。

## 3. shell / 解释器名单重复

- `src/commands/fewer_permissions.rs:238`（`"bash" | "shell" | "run_shell_command" | "terminal"`）
- `src/core/auto_mode/dangerous_patterns.rs:112`（`"sh" | "bash" | "zsh" | "dash" | "fish" | "ksh" | "python" | "python3"`）
- `src/core/tools/shell_env.rs:109`（`Some("bash" | "zsh")`）
- `src/core/tools/verify_edit.rs:50`（`"sh" | "bash" | "zsh"`）
- `src/ui/components/highlight/mod.rs:366`（`"sh" | "bash" | "zsh"`）
- `src/core/policy/policy_engine.rs:319/1047`（`"bash" | "shell" | "powershell" | "agent"`）

影响：安全策略与实际执行器的 shell 集合没有单一来源；新增 shell 或限制解释器时各点漂移。
方向：收敛到共享的 shell 家族常量/枚举（含高风险解释器标记），由策略与高亮共同引用。

## 4. 项目约定文件名多处硬编码且不一致

| 位置 | 列表 |
| --- | --- |
| `src/agent/prompt_builder.rs:971` | `STAR.md`、`STARCODE.md`、`AGENTS.md`、`CLAUDE.md` |
| `src/utils/project_context.rs:22-30` | `STAR.md`、`STARCODE.md`、`AGENTS.md` + `AGENTS.override.md`（不含 `CLAUDE.md`） |
| `src/commands/init.rs:43,238` | `CONTEXT_FILE = "AGENTS.md"`；候选 `CLAUDE.md`、`STAR.md`、`STARCODE.md`、`AGENTS.override.md` |
| `src/commands/parity/memory.rs:244` | `STAR.md`、`STARCODE.md`、`AGENTS.md` |
| `src/commands/parity/ultra.rs:266-267` | `AGENTS.md`、`STAR.md` |
| `src/commands/team_onboarding.rs:399-401` | `STAR.md`、`STARCODE.md`、`AGENTS.md` |
| `src/core/context/lens_scope.rs:132` | `Cargo.toml`、`CLAUDE.md`、`STAR.md`、`STARCODE.md` |

影响：新增/调整约定文件名需要改多处，且列表已出现口径差异（是否有 `CLAUDE.md` / `AGENTS.override.md`）。
方向：集中为一组常量与发现函数，调用点只引用常量。

## 5. 硬编码宿主 / URL

- `src/core/sandbox/config.rs:160-170`：网络白名单写死 `api.anthropic.com`、`api.openai.com`、`github.com`、`pypi.org`、`registry.npmjs.org` 等域名
- `src/llm/mod.rs:74`：`ANTHROPIC_API_URL_PATTERN = "api.anthropic.com"`
- `src/agent/messaging/remote.rs:76,447`：用 `"127.0.0.1"` / `"localhost"` 判断是否暴露局域网
- `src/agent/model_list.rs:756`：provider 识别用 `"localhost"`、`"127.0.0.1"`、`"lmstudio"`

影响：自建网关、自定义 provider 域名、内网部署需要改代码；沙箱白名单无法随 provider 配置联动。
方向：白名单/主机判断从配置或 provider 元数据派生。

## 6. 路径与配置文件名绕过 Storage

- `.star` 字面量共 79 处 / 36 文件（含测试）；生产代码例子：`src/core/evolution/gate.rs:496,660,712`（`workdir.join(".star").join("runtime" / "evolution")`，跳过目录列表 `".star"`）
- 配置文件名直接拼接：`src/commands/config.rs:717-718`、`src/commands/doctor.rs:190`、`src/commands/provider.rs:89`、`src/commands/parity/core.rs:175`、`src/core/config/provider_store.rs:99`（均 `join("user-settings.json")`）；`src/agent/agent_run.rs:662`（`star_path(&h, "user-settings.json")`）

影响：与 CLAUDE.md「配置路径统一经过 Storage」的约束相悖；路径规则分散，改目录布局或做多项目隔离时成本高。
方向：所有 `~/.star` / `<project>/.star` 下的文件名收进 `Storage` / `paths` 常量。

## 7. 魔法数字与超时常量重复

- 容量 100：`src/core/confirmation_bus/message_bus.rs:32`、`src/core/tasks/models.rs:47`（`broadcast::channel(100)`）
- 30 秒超时：`src/core/services/git_workspace.rs:15`（`DISCOVERY_TTL`）、`src/core/tools/web_fetch.rs:19`（`REQUEST_TIMEOUT`）、`src/core/sandbox/opensandbox.rs:29`
- `src/agent/compact/context_collapse.rs:11`：`collapse_threshold: 8000`

影响：同一语义的数值散落多处、各自变化；调整行为需要全局搜索。
方向：同名语义只保留一处命名常量或配置项，调用点引用。

## 8. 硬编码中文用户可见文案

非测试源码扫描到约 121 处、40 个文件包含直接写在代码里的中文字符串（未走 `i18n::t1`），例如：

- `src/commands/system.rs:3247`（`" Starcode CLI - 可用命令\n\n"`）、`src/commands/system.rs:1185`（`description: "诊断环境与配置问题"`）
- `src/commands/agents/custom_agents.rs:490-492`（`format!("未找到 user scope agent ...")`）

影响：违反 CLAUDE.md 的 i18n 单参约定，英文界面下漏翻，文案改动无法在词典集中维护。
方向：迁入 `i18n/en-US.json` 与 `i18n/zh-CN.json`，调用点改用 `i18n::t1(key)`；动态 key 登记到 `DYNAMIC_KEY_SOURCES`。

## 9. 工具名分发与工具清单在多层重复（第二批）

第一批只列了单点工具名字面量；这一批是**成片的分发逻辑**，每新增一个工具都要多处同步：

- `src/ui/components/tool_render.rs:576-755`：`build_tool_argument_display` 直接 `match name`，覆盖 Skill / EnterPlanMode / ExitPlanMode / Read / ReadManyFiles / Write | NotebookEdit / MultiEdit / Bash / Edit | SmartEdit / Grep / TodoWrite / Agent / LS / CodebaseSearch / WebFetch / WebSearch 等分支。
- `src/ui/components/tool_render.rs:1109-1400`：`render_rich_tool_content` 又有一套按工具名的分支（Read / Grep / Glob / LS / CodebaseSearch / ProjectMap / RepoMap / Bash | Skill / WebFetch | WebSearch / Agent）。两套 UI 分支必须人工同步，UI 直接依赖每个工具的参数与输出形状。
- `src/core/policy/policy_engine.rs:572-607`：Auto 模式按 `"Bash"`、`"Edit" | "Write" | "MultiEdit" | "SmartEdit" | "NotebookEdit"` 分支。
- `src/core/policy/project_edit.rs:15,47,131`：编辑工具名单（`MultiEdit`、`Edit | Write`、`Edit/Write/SmartEdit/NotebookEdit`）再次出现。
- `src/agent/subagent/runner.rs:213-236`：子代理禁用名单 `Agent / Skill / WorkflowTool / AskUserQuestion`，Explorer 额外禁 `Bash / Write / Edit / MultiEdit / SmartEdit / NotebookEdit / EnterWorktree / ExitWorktree`。
- `src/agent/tool_routing/helpers.rs:160-190`：`CORE_TOOL_NAMES` 常驻白名单；`helpers.rs:420` 关键词评分按 `"Read"`、`"Grep" | "Glob"` 加分。
- 其他 `match tool_name` 分发点：`src/agent/hooks.rs:1233`、`src/agent/loop_engineering.rs:1068,1113`、`src/agent/subagent/progress.rs:126`、`src/core/mcp/context_server.rs:226`、`src/core/tools/result_budget.rs:49`。
- `src/agent/reference_guards.rs:78,198,285,391`：硬编码代理名集合（`"explorer"`、`"workflow"`）与 `CORE_TOOL_NAMES` 的引用清单。

影响：工具增删或改名需要在 UI 渲染、权限策略、派单白名单、路由评分、结果预算、通知层同时改；漏一处就会出现「schema 有但策略不认识」或「UI 画不出来」。
方向：工具自带参数/结果描述或 `ToolName` 枚举能力标记；策略按能力（只读/写/执行）而不是名字分支；UI 用统一的工具元数据而不是两套 `match`。

## 10. Provider 展示名按域名子串硬编码

`src/agent/model_list.rs:744-775` 的 `PROVIDER_URL_PATTERNS` 把 13 组域名/子串映射到展示名：`openai.com` → OpenAI、`anthropic`/`claude` → Anthropic、`api.kimi.com/coding` → Kimi Code、`google`/`vertex`/`generativelanguage` → Google、`azure`/`microsoft` → Azure、`deepseek` → DeepSeek、`moonshot`/`kimi` → Moonshot、`dashscope`/`aliyun` → Alibaba、`siliconflow` → SiliconFlow、`zhipu`/`glm` → Zhipu、`doubao`/`volces` → Doubao、`localhost`/`127.0.0.1`/`lmstudio` → LM Studio、`ollama` → Ollama，未命中回退 `"Local/Other"`。

影响：新网关或聚合域名会被识别成错误/泛化名称，展示与分组逻辑跟着错；与第一批 §1 的协议判定是两套独立的硬编码表。
方向：展示名由 provider 配置项提供，识别规则可作为可覆盖的元数据表。

## 11. 语言扩展名映射多处重复

同一份「扩展名 → 语言」知识至少四份：

- `src/core/context/symbol.rs:118`：`language_for_file`（tree-sitter 语言映射）
- `src/core/context/structure_index.rs:81-84`：另按 `"rs"` / `"py"` / `"ts" | "tsx"` 分派
- `src/core/context/lens_extract.rs:21,148,160`：扩展名列表与 JS/TS 集合再抄一份
- `src/core/tools/verify_edit.rs:38-55`：语法校验的扩展名分支（`py` / `ts | tsx | jsx` / `rs` / `json` / `toml` / `yaml` / `sh | bash | zsh` / `go` / `rb` / `php` / `css | scss | sass | html | htm | sql`）
- `src/ui/components/highlight/mod.rs:353-357`：高亮扩展名分支
- `src/core/permission_rules/mod.rs:311`：硬编码 `.rs` / `.py` / `.js` 后缀判断

影响：新增语言要同时改 AST 索引、结构索引、lens 提取、语法校验、高亮、权限规则六处；各集合已经可能漂移。
方向：单一 `LanguageId` 枚举/表（扩展名、tree-sitter 语言、校验器、高亮名、是否可执行）由一处定义，各调用点查询。

## 12. Slash 命令清单在 UI 层手抄

- `src/ui/components/help_popup.rs:97-118`：帮助弹窗手写 13 个命令与各自 i18n key（`/help`、`/clear`、`/model`、`/effort`、`/settings`、`/permissions`、`/loop`、`/agents`、`/plugin`、`/remote`、`/hooks`、`/mcp`、`/restore`），没有从 `src/commands/system.rs` 的 `ALL_COMMANDS` 派生。同文件对按键清单明确注释过「不要手抄」，命令清单仍是手抄。
- `src/ui/components/palette/items.rs:130-131,270,1306`：手写 PaletteItem 指向 `/doctor`、`/init`、`/restore` 等；同一文件 `items.rs:1445` 又遍历 `ALL_COMMANDS` 生成命令列表，两套并存。
- `src/ui/events/input/mod.rs:1705`：`trimmed_raw == "/model" || trimmed_raw == "/models"` 的特判绕过 `ALL_COMMANDS` 的 `alt_names`。

影响：新增或改名命令后帮助弹窗/快捷面板漏项，别名逻辑与声明表不一致。
方向：帮助与面板的命令部分从 `ALL_COMMANDS`（含 alt_names）生成。

## 13. 上下文窗口默认值与压缩阈值分档硬编码

- `src/agent/workflows/context_compression.rs:145-156`：`dynamic_compression_params` 按 `1_000_000..` / `200_000..` / `128_000..` / `_` 四档硬编码 `(min_tokens, buffer_tokens, cooldown_secs)`，分别是 `(100_000, 50_000, 120)`、`(50_000, 20_000, 90)`、`(30_000, 15_000, 60)`、`(20_000, 10_000, 45)`。
- 默认上下文窗口回退值不一致：`src/commands/core.rs:643` 与 `src/core/config/config.rs:216-224` 用 `unwrap_or(200_000)`，而 `src/commands/parity/diag.rs:811` 与 `src/commands/parity/web.rs:137` 用 `unwrap_or(128_000)`；`src/core/config/models.rs:701` 又是 `Some(128_000)`。

影响：同一语义的默认窗口在不同命令里口径不同（200k vs 128k），压缩阈值又按区间写死，模型窗口变更时行为不可预期。
方向：默认窗口单一常量/配置项；压缩参数从窗口按公式派生（或按模型元数据字段）而非区间表。

## 14. Hook 事件名单两份并存，其中一份未接线（第三批）

- `src/core/hooks/types.rs:35-58` 定义 `HookEventName`（11 个 serde 值），`61-77` 又有 `HookEvent`（15 个事件），`79-101` 的 `as_str` 再手写一遍事件名；文件头 `1-18` 行明确写着「这个模块没有接线」。
- 实际生效的是 `src/core/hooks/store.rs:9-40` 的 `ManagedHookEvent`，`77` 起另有一套 `as_str`/serde rename，与上面这份没有共享定义。
- 触发侧还靠 matcher 字符串区分：`src/agent/hooks.rs:339` 用 `Some("manual")` / `Some("^auto$")` 作为事件上下文标识。

影响：加/改事件名要先判断改哪份枚举；外部工具事件名的「权威清单」落在死代码里，实际行为在 `store.rs`。
方向：只保留 live 的 `ManagedHookEvent`（或把 types.rs 的枚举改成它的别名/re-export），删掉未接线的副本。

## 15. 工具描述文件名映射是手写字符串表（第三批）

- `src/core/prompts/tool_descriptions.rs:26-113` 的 `tool_description_key_map` 用 61 条 `m.insert("Read", "readfile")` 手工维护「注册名 → `.md` 文件名键」。
- 表内已出现不一致：`57` 与 `105` 两处都写了 `"Wait" -> "wait"`；`101-103` 的 `CronCreate`/`CronList`/`CronDelete` 三个工具共用 `cron` 一个文件；键名风格混用（`mcpsearch`、`mcp_auth`、`notebook_read`、`schedule_wakeup`）。
- 与 `src/core/tools/constants.rs` 的 `ToolName` 是两份独立清单；该文件 `41-48` 的注释记录了曾因大小写错配导致 5 个工具的描述静默回退到 Rust 默认串。

影响：新增工具要同时改 `ToolName`、注册名和这张表，漏改会静默丢失 `description` 与系统提示词 bundle 中的正文，且是大小写敏感查找。
方向：文件名从 `ToolName` 派生（统一 snake_case 规则）或用声明式属性表，删掉重复 entry 与手工键。

## 16. 环境变量名散落，文档清单只覆盖单向（第三批）

- `src/` 中直接 `env::var("STAR_*")` 读到 **234 个**不同的 `STAR_` 变量名（本次 grep 统计）；`src/core/star_env_registry.rs:22-88` 的 `DOCUMENTED_STAR_ENVS` 只列了 59 条，文件头 `12-19` 行写明全量约 357 个变量刻意不建全量注册表。
- 默认值与主机/端口也写死在读取点：`src/core/bridge/config.rs:57/75/85`（3000 / 3600 / 3001）；`src/agent/messaging/remote.rs:61-65`（`127.0.0.1`、7901）。
- 对账测试只校验「文档清单 ⊆ 代码消费点」，不校验「代码读取的变量是否被文档覆盖」，所以反向漂移没有门禁。

影响：环境变量名、默认值、安全敏感主机判断都是散落的字符串字面量，改默认行为要全局 grep；新变量默认不会被发现。
方向：把有默认值/带安全语义的变量收进配置结构或枚举，扩 registry 做双向对账。

## 17. Provider 模板与模型→协议映射仍是代码内静态表（第三批）

- `src/core/config/providers.rs:8-251`：每个内建 provider 的 `default_base_url` 与 description 直接写死（`https://api.anthropic.com/v1`、`https://api.openai.com/v1`、`https://api.deepseek.com/v1` …，以及 `204` 行 `LM Studio — local server on http://localhost:1234`）。
- `src/core/config/providers.rs:319-340`：`zen_protocol_for_model` 按模型名前缀硬编码协议（`jev-`、`gemini-`、`claude-`、`qwen`（`qwen3.8-max` 例外）、`gpt-`/`grok-`/`muse-spark-`），新模型族要改分支。
- 同一 URL 常量重复定义：`providers.rs:8 DEFAULT_OPENAI_BASE_URL` 与 `src/llm/mod.rs:77 OPENAI_DEFAULT_BASE_URL`；minimax 在 `providers.rs:85` 与 `llm/mod.rs:78` 各一份。
- `src/llm/mod.rs:51 API_PATH_CHAT_COMPLETIONS` 定义了但全仓库没有调用点（grep 只有定义）。

影响：新增 provider / 模型族要改静态表与分支；重复常量与未使用常量有漂移风险。
方向：provider 元数据（URL、协议、模型族）集中为单一表或配置；删除重复/未用常量。

## 18. 端点与路径拼接分散在各 provider（第三批）

| 位置 | 字面量 |
| --- | --- |
| `src/llm/client.rs:1423` | `format!("{}/models", self.base_url.trim_end_matches('/'))` |
| `src/core/config/settings_manager.rs:632` | 同样再拼一次 `{}/models` |
| `src/llm/providers/grok.rs:90` | `format!("{}/v1/chat/completions", ...)`（绕过 `API_PATH_CHAT_COMPLETIONS`） |
| `src/llm/providers/gemini.rs:85-88` | `"{}/v1beta/models/{}:{}?key={}"`（API key 直接进 query） |
| `src/llm/providers/vertex.rs:56-62` | 整条 `https://{region}-aiplatform.googleapis.com/v1/...` 模板 |

影响：路径、版本前缀、鉴权方式各自写死，改协议路径或鉴权要逐个 provider 找。
方向：端点构造与鉴权注入收敛到 provider 接口，路径常量共用。

## 19. 验收脚本与 CI 写死环境细节（第三批）

- `.github/workflows/ci.yml:128` 硬编码 `BIN="./target/release/starcode-cli"`，`137-146` 又手工区分 `.exe` 与无扩展名路径。
- `scripts/test-command-completion-tui.py:15-16,59,88,95`：硬编码 `/tmp`、`tmux`、`PATH=/usr/bin:/bin`、`TERM=screen-256color`、`LANG=C.UTF-8`、终端尺寸 `120x40`；`98-99` 写死日志文件名 `agent.log` / `starcode_debug.log`。
- `scripts/test-history-search-tui.py:55,77,84,87` 同类字面量，且终端尺寸是 `300x45`（与另一脚本不同）。

影响：脚本的 Linux/tmux/PATH/终端尺寸假设写死，跨平台或不同终端布局下要改脚本；CI 与脚本的产物路径要人工同步。
方向：二进制路径、终端尺寸、日志文件名参数化（环境变量/ argv），CI 用统一变量。

## 20. 状态 / 日志 / 会话文件名与目录名分散硬编码（第四批）

| 位置 | 现象 | 架构影响 |
| --- | --- | --- |
| `src/ui/utils/transcript.rs:25` | 已定义 `DEFAULT_TRANSCRIPT_FILE = "transcript.jsonl"`，但仅同文件 `:54` 使用 | 常量形同虚设 |
| `src/commands/activity.rs:164`、`src/commands/parity/diag.rs:250`、`src/commands/parity/web.rs:337` | 仍写字面量 `"transcript.jsonl"` | 改名需要跨模块搜索 |
| `src/commands/activity.rs:158`、`src/core/config/storage.rs:331,416`、`src/core/session_persistence.rs:146,164`、`src/entry.rs:262`、`src/ui/services/session_list.rs:35`、`src/ui/services/session_restore.rs:51`、`src/utils/session_manager.rs:36` | `"sessions"` 目录名重复 8+ 处，`sessions_dir()` 私有在 `session_manager.rs:35` 无法复用 | 没有单一入口 |
| `src/core/session_persistence.rs:161-165` | `list_sessions()` 用 `star_path(home_dir, "sessions")`，而 `session_manager.rs:36` / `session_list.rs:35` 用 `current_project_star_dir().join("sessions")` | **口径已分叉**：同一份会话在 home 与项目 `.star` 两处查找，可能出现列表为空或列表与恢复不一致 |
| `src/utils/logging.rs:39,50,191` | `"starcode_debug.log"`、`"agent.log"` 字面量写死（含前缀判断） | 日志文件名无法统一引用 |
| `src/commands/parity/trigger.rs:276` | 帮助文案里直接写 `.star/logs/starcode_debug.log` | 文案与真实路径各改一次 |
| `src/core/remote/mod.rs:173,178` | `inbox.jsonl` / `outbox.jsonl` 各自 `join` 字面量 | 协议文件名散落 |
| `src/core/config/storage.rs:178` | `runtime/journal.jsonl` 直接 `join` | 未走常量 |

方向：把文件名与子目录（`sessions`、`logs`、`transcript.jsonl`、`inbox/outbox.jsonl`、`journal.jsonl`）收拢到 `paths` / `Storage` 的常量或方法；先修 `list_sessions()` 的 home/project 分叉。

## 21. MCP 协议版本与 JSON-RPC 字面量重复（第四批）

| 位置 | 现象 | 架构影响 |
| --- | --- | --- |
| `src/core/mcp/client.rs:45,48` | initialize 请求手写 `"jsonrpc": "2.0"` 与 `"protocolVersion": "2024-11-05"`；该文件生产代码里 `"jsonrpc"` 字面量共 7 处（45/59/75/129/165/190/201/269 区间） | 版本号与协议字段在客户端硬编码 |
| `src/core/mcp/context_server.rs:25` | 已有 `const PROTOCOL_VERSION: &str = "2024-11-05"`，但 `:306,:318` 仍手写 `"jsonrpc": "2.0"` | 同一个常量只覆盖了一半 |
| `src/core/mcp/request.rs:468,527` | 生产代码手写 `"jsonrpc": "2.0"` | 请求构造没有统一 helper |
| `src/core/mcp/server.rs:772`、`request.rs:742` | 测试模块内也手写 `"2024-11-05"` | 升级协议要连测试夹具一起改 |

影响：协议版本升级或 jsonrpc 字段调整需要多点同步，客户端与内嵌 server 可能各自漂移。
方向：`mcp` 模块导出 `PROTOCOL_VERSION` / `JSONRPC_VERSION` 常量与统一请求构造 helper，所有生产与测试代码只引用常量。

## 22. 内置模式 ID 与子代理角色名跨模块重复（第四批）

| 位置 | 现象 | 架构影响 |
| --- | --- | --- |
| `src/core/modes.rs:59,96,133,172,211,251,288` | 7 个内置 `AgentMode` 的 id 字符串：`coding_assistant`、`code_reviewer`、`architect`、`debug_expert`、`documentation_writer`、`security_analyst`、`performance_optimizer` | 没有 `AgentModeId` 枚举，id 只是 `String` |
| `src/core/agents/types.rs:254-307` | `SubagentType` 映射出 `general_purpose` / `explorer` / `code_reviewer`，`from_str` 同样手写 | 与 `AgentMode` 的 id 是两套独立字符串 |
| `src/core/modes.rs:96` vs `src/core/agents/types.rs:258` | `code_reviewer` 同时是模式 id 和子代理类型名，两处各自写死 | 命名漂移会导致模式/子代理路由查不到 |
| `src/core/agents/model_selection.rs:6` | `LEGACY_MODEL_ROLES = ["haiku", "sonnet", "opus"]` 通过 `zip` 与 `MODEL_ROLES` 按位置对应 | 新增/调整角色顺序会静默错配 |

方向：模式与角色 ID 用枚举/常量导出；legacy 映射改为显式 `(旧名, 新名)` 表，不用位置 `zip`。

## 23. 内嵌 prompt 文件名在调用点手写（第四批）

- `src/core/prompts/mod.rs:21-27`：`#[derive(RustEmbed)] #[folder = "src/core/prompts/system-prompts"]`，没有文件名清单或枚举。
- 18 处非测试代码直接以字符串调用 `load_prompt` / `try_load_prompt`：
  - `src/core/prompts/agent_mode.rs:5`、`core_identity.rs:11`、`key_scenarios.rs:5`、`main_system.rs:5`、`reminders.rs:11`、`security_policy.rs:5`、`summary.rs:9`、`task_agent_usage.rs:5`、`tool_list.rs:14,51`
  - `src/agent/agent_llm.rs:1013`、`src/agent/agent_run.rs:281,761`、`src/agent/planner.rs:15`、`src/agent/prompt_builder.rs:21,859`
  - `src/commands/agents/team_execution.rs:224`、`src/core/tools/runtime_supervisor.rs:207`
- `src/core/prompts/loader.rs:123` 的 `load_prompt` 找不到文件时 `unwrap_or_default()` **静默返回空串**；`try_load_prompt` 返回 `None`。文件改名或拼错不会编译报错，只会让对应提示词为空。

影响：重命名 prompt 文件要全局搜字符串；拼写错误静默降级，只能靠 `tests.rs` 里的零散断言发现。
方向：prompt 文件名用常量或枚举；加载失败至少在 debug 日志/测试里显式报错；增加一个「所有引用的文件名都必须存在于内嵌集合」的集中校验。

## 24. 超时 / 重试 / 阈值常量散落，多为行内魔法数字（第四批）

- `src/agent`、`src/core/tools`、`src/core/mcp`、`src/llm` 下 `Duration::from_secs(<字面量>)` 约 150 处（`grep -v tests.rs` 粗统计，未剔除测试模块内部行，实际生产代码略少），例如：
  - `src/agent/prompt_builder.rs:76`（2s）、`src/agent/agent_run.rs:1221,1421,1481,1533`（多处 5s）、`agent_run.rs:1674`（30s）、`agent_run.rs:1835`（1s）
  - `src/agent/compact/auto_compact.rs:30`（cooldown 300s）
  - `src/agent/tool_routing/query_rewrite.rs:16`（`REWRITE_TIMEOUT` 8s）
  - `src/agent/agent_tool_process.rs:1937,2025,2297`（10s / 20s / 30s）
- 同一超时变量被多处重复读取并各自写默认值：`STAR_LLM_TIMEOUT` 9 处、`STAR_AUTO_MODE_CLASSIFIER_TIMEOUT` 7 处、`STAR_TOOL_TIMEOUT_SECS` 6 处、`STAR_CONNECT_TIMEOUT` 5 处、`STAR_BG_WAIT_TIMEOUT_SECS` 4 处、`STAR_SHELL_TIMEOUT` 3 处。默认值还分散在文档文案里（`src/commands/parity/web.rs:391` 写「default 180s」）。
- `STAR_TOOL_TIMEOUT_SECS` 同时在 `src/core/self_tuning/knobs.rs:305` 以 self-tuning knob 形式出现，默认值口径与读取点需人工对齐。

影响：同一语义的超时在不同模块可能默认值不同；调参要改多处；部分有 env 开关但没有统一解析函数。
方向：集中 `Timeouts` / `RetryPolicy` 配置结构，环境变量解析与默认值只定义一次，读取点只拿字段。

## 25. 本批核实的「非问题」（避免后续重复排查，第四批）

- **OS / 平台字符串判断**：未发现 `== "windows"` / `== "macos"` 之类的字符串比较；生产代码使用 `std::env::consts::OS` 或 `cfg!(target_os = ...)`（如 `src/agent/agent_run.rs:732`、`src/commands/compat.rs:601`、`src/commands/parity/core.rs:138`、`src/core/hooks/chain.rs:71`）。`src/agent/prompt_builder.rs:979` 的 `"linux"` 是测试夹具，不是生产逻辑。
- **默认模型名**：`default_model` 是 `Option<String>`（`src/core/config/models.rs:64`），来自用户配置；`src/core/config/external_configs.rs` 中的 `claude-sonnet-4-5` 等均出现在 `#[cfg(test)]` 夹具里。
- **i18n 动态 key 前缀拼接**：`i18n::t1(&format!(...))` 在 `src/` 下 grep 无命中；动态 key 走 `DYNAMIC_KEY_SOURCES` 注册。
- **子代理角色字符串**：生产代码基本收敛到 `SubagentType` 枚举比较（`src/agent/agent_loop.rs:270`、`src/agent/agent_run.rs:723`、`src/agent/subagent/runner.rs:165,220,530,689,728,1467`）；`src/agent/reference_guards.rs` 的角色名列表位于 `#[cfg(test)]` 测试白名单中，不作为生产证据。

## 26. MCP 方法名 / JSON-RPC 字面量 / 错误码在客户端与服务端各自手写（第五批）

- 客户端 `src/core/mcp/client.rs`：`"jsonrpc": "2.0"` 7 处（45,59,75,129,165,190,201）；方法名 `"initialize"`（46）、`"notifications/initialized"`（60）、`"ping"`（76）、`"tools/call"`（130,166）、`"prompts/get"`（191）、`"resources/read"`（202）
- 内置 context server `src/core/mcp/context_server.rs`：`"initialize"`（95）、`"tools/list"`（117）、`"ping"`（116）、`"tools/call"`（170）、`"notifications/initialized"`（187）；错误码 `-32000`（111,255,256,286,287）、`-32601`（193,290）、`-32602`（233,265）；`"jsonrpc"`（306,318）
- 服务端拉取 `src/core/mcp/server.rs`：`"tools/list"`（205-206）、`"resources/list"`（319-320）、`"prompts/list"`（412-413）；`:420` 用 `e.to_string().contains("Method not found")` 匹配错误文本，而该文本由 `context_server.rs:194` 拼出（跨进程英文文案耦合，文案一改 `prompts/list` 的降级就静默失效）
- 请求层 `src/core/mcp/request.rs`：已有 `CANCELLATION_METHOD` 常量（19），但 468、527 仍手写 `"jsonrpc": "2.0"`；`:176` 单独比较 `"notifications/message"`

影响：协议版本（§21）、方法名、错误码、JSON-RPC 版本各写各的；加方法或改协议要全仓搜索，且错误判定依赖字符串而非错误码。
方向：收拢到 `core/mcp` 协议常量/枚举（方法名、错误码、`jsonrpc` 版本），错误判定走类型化错误码。

## 27. Trace 事件名是跨生产者/消费者的字符串契约（第五批）

- 生产端字面量：`src/agent/agent_llm.rs:225`（`model_request_started`）、`:478`（`model_first_chunk`）、`:906`（`model_request_preparing`）、`:1163`（`auto_compact`）、`:1388`（`model_fallback`）、`:1449`（`agent_status`）；`src/agent/agent_loop.rs:986,1108`（`auto_compact`）；`src/agent/agent_run.rs:493`（`agent_status`）、`:505`（`model_request_preparing`）、`:527`（`routing_context_resolved`）、`:622`（`dynamic_context_resolved`）、`:641`（`auto_plan_decision`）；`src/agent/agent_tool_process.rs:214,246`（`agent_status`）；`src/runtime/confirmation_bridge.rs:151`（`tool_confirmation_cancelled`）；`src/runtime/control_requests.rs:567`（`auto_compact`）
- 消费端匹配：`src/ui/services/stream/mod.rs:714-720`（`model_request_preparing`、`model_request_started`、`model_first_chunk`、`agent_status` 等）、`:736`（`tool_confirmation_cancelled`）、`:748,752,798,823,845`；`src/commands/doctor.rs:409-411,558-560`（`routing_context_resolved`、`dynamic_context_resolved`、`auto_plan_decision`）
- 同名复用：`"auto_compact"` 同时是 Trace 事件名、压缩策略名（`src/agent/compact/auto_compact.rs:214`、`src/agent/agent_loop.rs:1006,1013,1062`）和 feature flag 名（`src/core/feature_flags.rs:35`），三种语义共用同一字符串

影响：新增/改名 Trace 事件要同步生产者、UI 消费、doctor 检查三处；无编译期约束，拼错即静默丢事件。
方向：事件名收敛为常量或枚举，生产/消费/诊断共用。

## 28. 快捷键与模式说明仍有手抄副本（第五批）

- 唯一真相源 `src/ui/events/keymap.rs`（`GLOBAL_BINDINGS`；`display_label` 90-105，`FoldInput => "Alt+P"` 105、`Exit => "Ctrl+D"` 99）；help 的控制区已改为由注册表生成（`src/ui/components/help_popup.rs:71-81`，注释明确“不要在这里手抄”）
- 但输入区/确认区仍手写：`help_popup.rs:64`（`Alt+P`）、`:66`（`Ctrl+Z`）、`:67`（`Ctrl+Y`）、`:91`（`Ctrl+Shift+D`）
- `/keybindings` 输出手抄“标准编辑/导航键”说明：`src/commands/parity/core.rs:723-725`（`Enter`、`Shift+Enter`/`Alt+Enter`、`Esc`、`Ctrl+W/U/K`、`Ctrl+Y`、`Tab`、`/`、`@`、`?`）
- 欢迎页提示 `src/ui/components/welcome_header.rs:36` 写死 `Ctrl+P commands`

影响：用户改键位后帮助/欢迎页/`/keybindings` 文案可能仍显示旧键；`Alt+P` 在注册表与 help 已是两份。
方向：help 输入区引用注册表或标准键常量；标准编辑键与提示文案集中定义。

## 29. sensitive_paths 门控自带规则表，与权限分类器名单再次重叠（第五批）

- `src/agent/sensitive_paths.rs:137`：`SHELL_INTERPRETERS = ["bash","sh","zsh","dash","ksh","fish","ash","mksh"]` —— §3 已列 6 处 shell 名单，这是第 7 份
- 同文件 `:140-143` `WRAPPER_COMMANDS`（11 个：sudo/doas/command/builtin/time/nohup/nice/exec/env/timeout/npx）、`:134` `PURE_OUTPUT_COMMANDS`（6 个）、`:42` `ENV_TEMPLATE_SUFFIXES`、`:46` `KEY_STEMS`
- 与其它名单重叠但口径不同：`src/commands/fewer_permissions.rs:280-296` 的包装命令/解释器名单（含 watch/xargs/pwsh/cmd，不含 doas/nice/timeout/npx）、`src/core/auto_mode/dangerous_patterns.rs:104`（sudo/env）、`src/core/permission_rules/classifier.rs:147`（sudo/su/doas）、`:118-120`（rm/rmdir/...）
- 唯一走共享常量的是 `.git-credentials`：`sensitive_paths.rs` 使用 `paths::GIT_CREDENTIALS_FILE`，其余条目仍是本地字面量

影响：安全相关名单漂移风险高（同一命令在不同门控判定不一致），新增解释器要改多处。
方向：抽共享的 shell 家族/包装命令常量，策略与敏感路径门控共同引用。

## 30. settings JSON 键名在解析、写回、帮助文案三处各自手写（第五批）

- 读取：`src/core/policy/settings_rules.rs:564-569`（`permissions`、`allow`/`ask`/`deny`）、`:570`（`defaultMode`/`default_mode` 双名兼容）、`:586`（`disableBypassPermissionsMode`）、`:594`（`additionalDirectories`/`additional_directories`）；`src/core/hooks/settings_hooks.rs:82`（`hooks`）、`:111`（`matcher`）、`:115`（`hooks` 数组）
- 写回：`settings_rules.rs:723-752` `add_local_rule` 用字面量 `"permissions"` + `bucket_key`；`:786-792` `bucket_key` 返回 `"allow"/"ask"/"deny"`；`:794-801` `bucket_from_str` 再解析同一组字面量
- 落盘文件名：`settings_rules.rs:696` 直接 `join("settings.local.json")`（与 §6 同源）
- 帮助文案：`src/commands/permissions.rs:104` 列 `allow | ask | deny | remove | list` 与模式清单，`:159-164` 复述优先级与 `additionalDirectories`
- 类型化配置只覆盖 `UserSettings`（`src/core/config/settings_manager.rs:17`，serde 字段/别名）；`permissions`/`hooks` 段走裸 `serde_json::Value` 键查找，schema 无单一来源

影响：新增设置键或改别名要同时改读取、写回、帮助与文档；拼写漂移只会静默忽略。
方向：定义 settings schema 常量/类型（至少键名常量），读取与写回共用。

## 31. 本批核实的「非问题」（第五批）

- `tool-description-*.md` 与 `tool_descriptions.rs` 映射表有测试兜底：`src/core/prompts/tests.rs:366-383`（`every_mapped_description_key_has_a_file`）、`:318-345` 校验幽灵名/漏描述；映射表本身仍手写（§15），但新增/改名工具漏文件会被测试拦住。
- `scripts/*.py` 只写死离线 fixture 地址 `http://127.0.0.1:1/v1` 与 `--model offline-fixture`（`scripts/test-command-completion-tui.py:93`、`scripts/test-history-search-tui.py:82`、`scripts/test-session-browser-tui.py:93`），无真实端口/路径；TUI 尺寸问题已在 §19。
- remote 协议 action 名有常量：`src/core/remote/mod.rs:33-39`（`ACTION_SEND_MESSAGE` 等）、协议版本 `:28,30`；手写字符串只在测试 fixture（`:355,411-414`）与 `src/commands/remote.rs:238-243,277` 的测试中。
- `ApprovalMode` 的 serde 名集中定义：`src/core/policy/types.rs:45-61`（`default`、`acceptEdits`、`plan`、`dontAsk`、`auto`）。

## 32. Hook 配置与输出 JSON 字段名在多处手写（第六批）

- 配置解析 `src/core/hooks/settings_hooks.rs` 全用裸字符串 `.get(...)`：`"type"`（151）、`"command"`（162）、`"args"`（171）、`"timeout"`（187）、`"once"`（195）、`"statusMessage"`（200）、`"if"`（208）、`"async"`（238）、`"asyncRewake"`（242）；`"hooks"` 段键在 82、115，`"matcher"` 在 111。
- 同一批字段在 `src/core/hooks/store.rs:215,218` 的 serde 里再声明一次：`rename = "async"`、`rename = "asyncRewake"`。
- 输出解析 `src/core/hooks/runner.rs`：`"hookSpecificOutput"`（117）、`"hookEventName"`（120）、`"decision"`（124）、`"permissionDecision"`（131）、`"behavior"`（133）、`"permissionDecisionReason"`（155）、`"updatedInput"`（158）、`"additionalContext"`（179）、`"systemMessage"`（180）、`"suppressOutput"`（182）。
- 同字段二次解析：`src/core/hooks/types.rs:332-336` 的 `get_additional_context()` 又从 `hook_specific_output` 原始 map 取 `"additionalContext"`，而 `runner.rs:179` 已经写入 `HookOutput.additional_context`；`decision` 值词表在 `types.rs:302-310`（ask/block/deny/approve/allow）与 `src/core/hooks/chain.rs:150-165`（deny/block/ask）各自 match。

影响：外部工具兼容层字段名散在 4 个文件，拼错或改名只表现为静默忽略（`additionalContext` 两处取值可能不一致）。
方向：集中到 `hooks/protocol` 常量或带 serde rename 的 DTO，解析与访问器共用。

## 33. 审批模式名单在帮助 / usage / 调色板中另抄一份（第六批）

- 真源：`src/core/policy/types.rs:44-90`（`ApprovalMode::as_str`、`label`/`label_zh` 与 serde 名）；会话侧 `src/types/mod.rs:1285-1300` 的 `ApprovalMode::as_str` 已委托给 policy 侧。
- 仍手抄的名单：
  - `src/commands/parity/core.rs:456-463` 的 `/mode` 帮助列 6 个模式；`:477` 的 `Usage: /mode [auto|default|acceptEdits|plan|bypassPermissions|dontAsk]`
  - `src/commands/permissions.rs:104` 的 `Modes: auto | default | acceptEdits | plan | bypassPermissions | dontAsk`
  - `src/ui/components/palette/items.rs:400,407,414,421` 直接写 `SetAgentMode("default" / "plan" / "bypassPermissions" / "dontAsk")` 字面量；调色板只有 4 项，缺 `acceptEdits` 与 `auto` 两个档位
- 标签错位：`items.rs:397-398` 的 `mode_default` 项复用了 `palette.label.mode_auto` / `palette.desc.mode_auto` 文案（`i18n/en-US.json:520` 为 "Auto"、`:571` 描述 "Ask for confirmation on risky actions"），标签写 Auto、动作却是 `SetAgentMode("default")`。
- 解析侧已统一：`permissions.rs:458-468` 的 `mode_from_verb`、`src/ui/events/input/palette_action.rs:169-176` 都走 `approval_mode_from_str`。

影响：新增档位要改帮助/usage/调色板；调色板已漏两档，且 default 项显示为 Auto。
方向：帮助/usage 由 `ApprovalMode` 名单生成，调色板从枚举派生动作与文案键。

## 34. shell.rs 自带敏感资源 / 交互命令名单，与 sensitive_paths 口径不一致（第六批）

- `src/core/tools/shell.rs:874-883` 的 `sensitive_patterns = [".ssh", ".env", ".aws", ".kube", "id_rsa", ".pem", "/etc/shadow", "/etc/passwd"]`（命中弹 Warning 确认）
- 同文件 `:821` sudo 特判；`:830` 交互命令名单 `["vim","vi","nano","emacs","top","htop","less","more"]`
- 与 `src/agent/sensitive_paths.rs:42-46,74-108` 对比：后者覆盖 `.env`/`.env.*`（豁免 example/template/sample/dist）、`*.pem`、`.git-credentials`、`id_rsa/id_ed25519/id_ecdsa`；shell.rs 名单缺 `.git-credentials`、`id_ed25519`、`id_ecdsa`，多出 `.ssh`、`.aws`、`.kube`、`/etc/shadow`、`/etc/passwd`
- 其它同类名单：`src/core/auto_mode/dangerous_patterns.rs:104`（sudo/env）、`src/core/permission_rules/classifier.rs:147`（sudo/su/doas）

影响：同一敏感文件/命令在工具层（Warning）与门控层（ask）判定不一致，用户提示也不同。
方向：敏感名单抽共享常量；shell 工具只做展示层包装。

## 35. 命令声明表与分发表之外还有第三份名单，4 个命令可执行但不可发现（第六批）

- `src/commands/system.rs:2966-3007` 的 `LEGACY_DISPATCH_NAMES` 手写约 40 个命令名（agent-create…workflow-run），注释说明"分发表仍接受但静态发现表未声明的兼容入口"，只用于插件候选过滤（`:3015`）。
- `src/commands/mod.rs` 的顶层 dispatch 接受但 `ALL_COMMANDS`/`alt_names` 未声明的命令：`"mdm"`（120）、`"deep-link"`（228）、`"wiki"`（233）、`"feature-flags"`（237）——可执行，但 `/help` 与补全看不到。
- 双向校验只做了一半：`system.rs:3560-3585` 的 `every_top_level_command_has_a_dispatch_literal` 检查"声明→有 dispatch"；`system.rs:3589-3604` 的 `commands_dispatched_at_top_level_are_declared_at_top_level` 只硬编码检查 13 个名字（export/rename/rewind/diff/files/ext/voice/teleport/buddy/network/schedule/detach/commit），覆盖不到上面 4 个。
- 子命令默认参数靠手写命令名：`mod.rs:192,197` 调 `default_subcommand_args("agents"/"hooks", args)`；`system.rs:2499` 的实现按命令名分支。参数提示表 `ARGUMENT_HINTS`（`system.rs:2869`）与 `ALL_COMMANDS.sub_commands` 也是两份清单。

影响：新增/改名命令时声明、dispatch、LEGACY 名单、ARGUMENT_HINTS 四处漂移；漏声明能工作但不可发现。
方向：dispatch 由声明表驱动或加反向校验；隐藏兼容入口显式标注并加测试。

## 36. 本批核实的「非问题」（第六批）

- 日志前缀：`[TOKEN-API]` 只在 `src/agent/agent_tool_process.rs:70` 一处生产代码；`scripts/*.py` 只按文件名读 `starcode_debug.log`/`agent.log`（`scripts/test-command-completion-tui.py:99`、`scripts/test-history-search-tui.py:87`、`scripts/test-session-browser-tui.py:98`），不解析 `[TOKEN-API]`/`[COMPACT]` 前缀。
- `src/agent/compact/post_compact_cleanup.rs:222-231` 的脱敏清单与 `sensitive_paths.rs` 口径不同，是 `src/agent/sensitive_paths.rs:33-36` 模块注释明确声明的有意设计（内容脱敏 vs 访问门控）。
- `ApprovalMode` 的解析侧已统一：`src/commands/permissions.rs:458-468`、`src/ui/events/input/palette_action.rs:169-176` 走 `approval_mode_from_str`；`src/types/mod.rs:1295-1300` 委托 policy 侧 `as_str`（帮助文案问题见 §33）。
- `ARGUMENT_HINTS` 已改为声明式表（`src/commands/system.rs:2869-...`），浮层、`command_usage`、插件提示共用一份。

## 37. 未覆盖 / 下一批候选

- Hook 输出字段在 `tool_executor.rs` 的消费（`hookSpecificOutput`/`decision.behavior`/`updatedInput`）是否与 `runner.rs` 的解析重复（§32 只覆盖 runner/types/chain）。
- `ARGUMENT_HINTS` 的路径键与 `ALL_COMMANDS.sub_commands` 的同步校验。
- `parity` 其他命令的用法文案（`src/commands/parity/core.rs`）与 `ALL_COMMANDS` 是否重复（§33 只覆盖 `/mode`）。
- `PolicyDecision` 的 serde 名（`src/core/policy/types.rs:5-13`）与 hook `decision` 词表（`src/core/hooks/types.rs:302-310`）是否两套词表。
- 调色板其余列表（模型/主题/thinking）是否也有与真源名单不一致的项（§33 只覆盖模式面板）。
- `i18n` 文案 key 与代码语义错位（如 `palette.label.mode_auto` 被 default 项复用，§33）是否还有其它。

> 第六批到此，后续批次待指令再补。
