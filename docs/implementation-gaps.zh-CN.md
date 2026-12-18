# StarCode 未实现项分板

> 盘点日期：2026-12-18
>
> 本文是当前未实现、未接线或仅有替代方案的活清单。完成项必须同时给出源码接线与验证证据，再从对应分板移除。

## 口径

- **未实现**：代码中没有能力，或只有返回 `NotImplemented` / 显式报错的骨架。
- **未接线**：类型和函数存在，但没有进入运行时调用链。
- **受限**：已有替代方案，但语义、平台覆盖或安全边界弱于 Claude Code。
- **文档声明**：设计文档明确列为目标或待做，不能当作现有能力。

## P0：影响正确性或安全边界

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P0-1 | 已修复 | 项目指令预算按 UTF-8 字节累计、按字符截断，多字节内容会过早耗尽预算 | `src/utils/project_context.rs` | 预算、来源标签、分隔符和截断统一按 Unicode 字符计量；多字节回归测试通过 |
| P0-2 | 已修复 | CodebaseSearch 无法稳定用中文查询召回英文标识符 | 跨语言召回由改写层负责：`agent::tool_routing::query_rewrite` 用一次极小 LLM 调用把中文需求译成英文标识符，并以仓库真实标识符作词表锚点；`tool_executor::normalize_codebase_search_query` 已接线，失败时回退引擎分词 | 引擎保持纯词法：纯英文索引上的中文查询零召回（`chinese_query_cannot_reach_english_identifiers_without_cjk_in_the_index`）；改写层 + 引擎组合能完成跨语言召回（`rewritten_terms_reach_the_english_identifier`）；改写不拖住首轮（8s 超时即回退） |
| P0-3 | 已修复 | Auto Mode 危险 allow 权限剥离与恢复未进入模式切换链路；旧 `.star/permissions.json`（legacy）的整族 allow 同样能绕过分类器 | `PolicyEngine::set_approval_mode` 已接线；`legacy_verdict` 在 Auto 下收紧 `*` / `Bash` / `shell` / `PowerShell` / `Agent` 整族 allow | 进入 Auto 时危险 allow 规则不生效，退出后原规则恢复；重载设置同样处理；legacy 整族 allow 在 Auto 下落回分类器/确认框，非 Auto 模式行为不变；模式切换测试通过 |
| P0-4 | 已修复 | Subagent 消息投递依赖 hub 装配，hub 缺失时直接失败 | `build_runtime_services` 总会接 hub（无既有 runtime 时 `new_shared_router()` 兜底），交互与 headless 都经过它；`deliver_message` 在 hub 缺失时显式报错、无死信 | 装配保证与可诊断降级均已存在；已接线路径由 `spawned_identity_is_the_same_as_the_consumers_mailbox` 等覆盖，未接线路径由 `deliver_message_without_hub_fails_explicitly_without_sending` 覆盖 |

## P1：已有骨架但能力不完整

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P1-1 | 待做 | `/chrome` 只有 CDP 连接与标签页列表 | `src/commands/parity/web.rs` | navigate、click、type、screenshot、network log、console log、wait-for-element 可用并有测试 |
| P1-2 | 待做 | OpenAI Responses、Gemini 原生、Zen `/systemone` 协议未接入 | `src/llm/mod.rs`、`src/llm/client.rs` | 各协议至少完成流式文本、工具调用、usage 和错误映射 |
| P1-3 | 待做 | `.claude/rules/` / `.star/rules/` 不支持 `paths:` 条件加载，也不支持 `claudeMdExcludes` | `docs/claude-code-alignment.md` §2.2/§2.3 | 规则按路径条件进入上下文，排除配置生效并有边界测试 |
| P1-4 | 待做 | 9 个 hook 事件未注册 | `src/core/hooks/store.rs` | `PostToolBatch`、`ConfigChange`、`InstructionsLoaded`、`CwdChanged`、`FileChanged`、`Elicitation`、`WorktreeCreate`、`PreModelSwitch`、`PostModelSwitch` 可触发 |
| P1-5 | 待做 | hook handler 的 `if`、`once`、`statusMessage` 与 exec-form `args` 未实现 | `src/core/hooks/settings_hooks.rs` | 配置解析、匹配、一次性语义和状态消息均有测试 |
| P1-6 | 待核实 | 命令隔离模块存在，但未确认 Bash 默认走 OS 隔离 | `src/core/sandbox/mod.rs` | 各平台执行路径、失败行为和降级策略明确，运行时接入有测试 |
| P1-7 | 待做 | `.star/rules/`、`output-styles/`、`themes/`、`keybindings.json` 文件加载缺口 | `docs/claude-code-alignment.md` §2.3 | 文件发现、优先级、错误处理和覆盖行为有测试 |
| P1-8 | 待做 | `/autofix-pr` 只创建 PR，没有 check→fix→push 循环 | `src/commands/parity/trigger.rs` | 轮询 CI、提取失败日志、修复、提交和终止条件均可验证 |

## P2：兼容性与体验

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P2-1 | 待做 | settings 文件监听缺失，权限规则只能命令式重载 | `change_listeners` 无注册和通知 | settings 变更自动触发重载，并发出 `ConfigChange` |
| P2-2 | 待做 | `disableAllHooks` / `allowManagedHooksOnly` 没有策略门控 | `hooks_maybe_enabled_for_event` 为 fail-open 优化 | 两项配置能真正禁用或限制 hook 来源 |
| P2-3 | 待做 | keybindings.json 不支持上下文感知重绑定 | `/keybindings` 仅打印静态表 | 文件加载、上下文匹配和冲突诊断可用 |
| P2-4 | 待做 | statusline 自定义脚本、output style 文件、`cleanupPeriodDays` 未实现 | `docs/claude-code-alignment.md` §7.2 | 对应 settings 生效并有失败边界 |
| P2-5 | 待做 | idle compaction、Read `allow_large`、plugin `engines` 版本门控未实现 | `docs/claude-code-alignment.md` §3/§7 | 达到各自触发或边界语义并有测试 |
| P2-6 | 待做 | 子代理 frontmatter 到执行参数的映射与动态工作流重放/并发/取消仍需完整验证 | `docs/claude-code-alignment.md` §3 | 参数映射、重放、并发上限和取消行为均有契约测试 |
| P2-7 | 待做 | Team agents 相互通信仍是设计目标 | `docs/agent-messaging-design.zh-CN.md` | 不依赖死信文件，worker 可按策略投递并可诊断失败 |

## P3：低频能力与对标项

| ID | 状态 | 缺口 |
|---|---|---|
| P3-1 | 待做 | Code Mode 通用工具调用 |
| P3-2 | 待做 | fork subagent 机制（现有 `/fork` 不等价） |
| P3-3 | 待做 | hooks 30 秒心跳 |
| P3-4 | 待做 | `CLAUDE_CODE_AUTO_MODE_MODEL`、`/auto-mode-setup` |
| P3-5 | 待做 | `CLAUDE_CODE_DISABLE_FILE_MENTIONS`、`--shutdown-drain-sec`、plugin eval 工具禁用、进度摘要禁用、resume hint |
| P3-6 | 待做 | MCP allow 匹配收紧、description 上限、超过两分钟自动后台化 |
| P3-7 | 待做 | SKILL.md frontmatter `license` |
| P3-8 | 待做 | `~/.claude.json` 等价配置层 |
| P3-9 | 待做 | 音频捕获、STT、TTS 与 `/voice` |

## 明确边界而非 TODO

- Git worktree 不是 OS 沙箱，不保证绝对路径、symlink 或主动脱离 Git 的子进程隔离。
- Dynamic Workflow 的 Node VM 不是安全沙箱。
- Windows 只保证直接子进程的进程组取消行为。
- CodebaseSearch 当前是 lexical BM25-style，不应描述为 embedding 语义检索。
- `skill_sandbox` 只是内容标记，不代表操作系统级隔离。

## 处理顺序

1. 先处理 P0：预算正确性、跨语言召回、Auto Mode 权限边界、Subagent 消息装配。
2. 再处理 P1：安全与核心协议、hooks、规则加载和 Chrome 完整能力。
3. 最后处理 P2/P3：兼容性、体验和低频 Claude Code 对标项。

每完成一项，应在本文件更新状态，并在 `docs/claude-code-alignment.md` 或对应设计文档同步实际接线范围。
