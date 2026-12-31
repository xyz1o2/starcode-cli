# 第 10 章 未实现项分板

2026-12-23 对 sc-dev-m@479d23e31720c106fcb125594203d64c6371e130 的独立入口审查新增六项 P1、六项 P2；2026-12-24 六项 P1 已修并通过 Windows 定向入口验收，六项 P2 保持待办，完整证据以[第 14 章](14-functional-remediation.md)为准。本页历史条目不能替代当前接线与验收，尤其会话 lease 已统一，memory/调用边 UI 已有实现。

> 状态：盘点日期 2026-12-18；2026-12-22 更新命令隔离与事件覆盖的实际边界，并补充线上细节对标复核（§10.1 末）。
> 本板只列当前未实现、未接线或受限能力；完成项必须同时给出源码接线与验证证据。

## 10.1 未实现、未接线与受限能力清单

本文是当前未实现、未接线或仅有替代方案的活清单。完成项必须同时给出源码接线与验证证据，再从对应分板移除。

### 口径

- **未实现**：代码中没有能力，或只有返回 `NotImplemented` / 显式报错的骨架。
- **未接线**：类型和函数存在，但没有进入运行时调用链。
- **受限**：已有替代方案，但语义、平台覆盖或安全边界弱于 Claude Code。
- **文档声明**：设计文档明确列为目标或待做，不能当作现有能力。

### P0：影响正确性或安全边界（已修复，留档）

当前没有未完成的 P0。以下条目在最近一次盘点中已修复，保留源码接线与验证证据，待下一轮复核后可从分板移除。

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P0-1 | 已修复 | 项目指令预算按 UTF-8 字节累计、按字符截断，多字节内容会过早耗尽预算 | `src/utils/project_context.rs` | 预算、来源标签、分隔符和截断统一按 Unicode 字符计量；多字节回归测试通过 |
| P0-2 | 已修复 | CodebaseSearch 无法稳定用中文查询召回英文标识符 | 跨语言召回由改写层负责：`agent::tool_routing::query_rewrite` 用一次极小 LLM 调用把中文需求译成英文标识符，并以仓库真实标识符作词表锚点；`tool_executor::normalize_codebase_search_query` 已接线，失败时回退引擎分词 | 引擎保持纯词法：纯英文索引上的中文查询零召回（`chinese_query_cannot_reach_english_identifiers_without_cjk_in_the_index`）；改写层 + 引擎组合能完成跨语言召回（`rewritten_terms_reach_the_english_identifier`）；改写不拖住首轮（8s 超时即回退） |
| P0-3 | 已修复 | Auto Mode 危险 allow 权限剥离与恢复未进入模式切换链路；旧 `.star/permissions.json`（legacy）的整族 allow 同样能绕过分类器 | `PolicyEngine::set_approval_mode` 已接线；`legacy_verdict` 在 Auto 下收紧 `*` / `Bash` / `shell` / `PowerShell` / `Agent` 整族 allow | 进入 Auto 时危险 allow 规则不生效，退出后原规则恢复；重载设置同样处理；legacy 整族 allow 在 Auto 下落回分类器/确认框，非 Auto 模式行为不变；模式切换测试通过 |
| P0-4 | 已修复 | Subagent 消息投递依赖 hub 装配，hub 缺失时直接失败 | `build_runtime_services` 总会接 hub（无既有 runtime 时 `new_shared_router()` 兜底），交互与 headless 都经过它；`deliver_message` 在 hub 缺失时显式报错、无死信 | 装配保证与可诊断降级均已存在；已接线路径由 `spawned_identity_is_the_same_as_the_consumers_mailbox` 等覆盖，未接线路径由 `deliver_message_without_hub_fails_explicitly_without_sending` 覆盖 |

### P1：已有骨架但能力不完整

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P1-1 | 待做 | `/chrome` 只有 CDP 连接与标签页列表 | `src/commands/parity/web.rs` | navigate、click、type、screenshot、network log、console log、wait-for-element 可用并有测试 |
| P1-2 | 待做 | OpenAI Responses、Gemini 原生、Zen `/systemone` 协议未接入 | `src/llm/mod.rs`、`src/llm/client.rs` | 各协议至少完成流式文本、工具调用、usage 和错误映射 |
| P1-3 | 待做 | `.claude/rules/` / `.star/rules/` 目录未加载（`paths:` 条件加载与 `claudeMdExcludes` 都未实现） | `src/utils/project_context.rs`（未引用任何 rules 目录）、`docs/09-compatibility-baseline.md` §2.2/§2.3 | 规则按路径条件进入上下文，排除配置生效并有边界测试 |
| P1-4 | 待做 | 原清单的 9 个 hook 事件未注册；未编译的 `core/hooks/events` 参考目录已移除，不视为事件实现 | `src/core/hooks/store.rs`、`src/core/hooks/mod.rs` | `PostToolBatch`、`ConfigChange`、`InstructionsLoaded`、`CwdChanged`、`FileChanged`、`Elicitation`、`WorktreeCreate`、`PreModelSwitch`、`PostModelSwitch` 可触发 |
| P1-5 | 待做 | hook handler 只差 `if` 条件匹配未实现；`once`、`statusMessage` 与 exec-form `args` 已解析并接线 | `src/core/hooks/settings_hooks.rs`、`src/core/hooks/runner.rs`（`once` 会话账本、`status_message` 展示、`args` 直接 exec） | `if` 条件解析、匹配和跳过语义有测试 |
| P1-6 | 受限接线 | Linux/macOS Bash opt-in 原生包装已接入；Windows 原生 PowerShell、完整自定义安全规则与其他子进程隔离仍缺失 | `SandboxManager::project_command` → 原生 `build_command` → `shell.rs` 原有生命周期；失败不自动降级，关闭参数被拒；[边界与回归](07-permissions-and-auto-mode.md#72-bash-隔离与敏感文件防护) | 各平台真实隔离验证；Windows 原生隔离与自定义规则独立实现，不静默回退 |
| P1-7 | 待做 | `.star/rules/`、`output-styles/`、`themes/`、`keybindings.json` 文件加载缺口 | `docs/09-compatibility-baseline.md` §2.3 | 文件发现、优先级、错误处理和覆盖行为有测试 |
| P1-8 | 待做 | `/autofix-pr` 只创建 PR，没有 check→fix→push 循环 | `src/commands/parity/trigger.rs` | 轮询 CI、提取失败日志、修复、提交和终止条件均可验证 |

### P2：兼容性与体验

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P2-1 | 待做 | settings 文件监听缺失，权限规则只能命令式重载 | `src/core/context/watcher.rs` 只监听索引文件；settings 为 300s TTL 缓存；`ConfigChange` 不在真实注册表 | settings 变更自动触发重载，并发出 `ConfigChange` |
| P2-2 | 已修复（2026-12-27） | `disableAllHooks` / `allowManagedHooksOnly` 曾无读取点，限制被静默忽略 | `core/hooks/policy.rs` 解析门禁（global → project → local → `STAR_HOOKS_MANAGED_SETTINGS_FILE`），`list_hooks` 与 `runner.rs::run_with_owner` 过滤 hook 来源，真实 PreToolUse 对坏配置 fail-closed；`hooks_maybe_enabled_for_event` 仍是独立的 fail-open 短路优化；证据见第 14 章 §14.7 | 两项配置能真正禁用或限制 hook 来源，含坏配置诊断与显式 deny 优先 |
| P2-3 | 待做 | keybindings.json 不支持上下文感知重绑定 | `/keybindings` 仅打印静态速查表（`src/commands/parity/core.rs`） | 文件加载、上下文匹配和冲突诊断可用 |
| P2-4 | 待做 | statusline 自定义脚本、output style 文件未实现；`cleanupPeriodDays` 未读取（日志回收只看 `STAR_LOG_RETENTION_DAYS`，`src/utils/logging.rs:162-175`；`/output-style` 仅 default/concise/verbose） | `docs/09-compatibility-baseline.md` §7.2 | 对应 settings 生效并有失败边界 |
| P2-5 | 待做 | idle compaction、Read `allow_large`、plugin `engines` 版本门控未实现（均无读取点） | `docs/09-compatibility-baseline.md` §3/§7 | 达到各自触发或边界语义并有测试 |
| P2-6 | 已修复（2026-12-31，部分） | 子代理 frontmatter 到执行参数的映射已接入（`agent_tool.rs` 的 `apply_definition_defaults`），`search_breadth` 参数与后台并发上限已实现并有契约测试；动态工作流重放/取消仍需完整验证 | `docs/09-compatibility-baseline.md` §3、`docs/04-tool-orchestration-and-delegation.md` §6 | 参数映射、并发上限与取消行为均有契约测试；重放仍需补 |

### P3：低频能力与对标项

| ID | 状态 | 缺口 |
|---|---|---|
| P3-1 | 待做 | Code Mode 通用工具调用 |
| P3-2 | 待做 | fork subagent 机制（现有 `/fork` 不等价） |
| P3-3 | 待做 | hooks 30 秒心跳 |
| P3-4 | 待做 | `CLAUDE_CODE_AUTO_MODE_MODEL`、`/auto-mode-setup` |
| P3-5 | 待做 | `CLAUDE_CODE_DISABLE_FILE_MENTIONS`、`--shutdown-drain-sec`、plugin eval 工具禁用、进度摘要禁用、resume hint |
| P3-6 | 待做 | MCP allow 匹配收紧、description 上限、超过两分钟自动后台化 |
| P3-8 | 待做 | `~/.claude.json` 仅读取顶层 `mcpServers`（`src/core/mcp/config.rs`），其余配置字段未消费 |
| P3-9 | 待做 | 音频捕获、STT、TTS 与 `/voice` |

#### 2026-12-19 复核移除

| 原 ID | 原缺口 | 移除证据 |
|---|---|---|
| P2-7 | Team agents 相互通信仍是设计目标 | `src/agent/messaging/hub.rs` 的 `AgentRouter`（registry/mailbox/deliver/drain/broadcast）已接入 `runtime_bootstrap`，`runner.rs` 在 spawn/终态注册注销并 `attach_agent_inbox`；`src/core/tools/cross_agent.rs` 的 `SendMessageTool` 全走 hub，worker 不再被排除；`/agent-mail` 已声明并分派（`src/commands/system.rs`、`src/commands/parity/remote.rs`）。详见 [Agent 间消息互通架构设计](03-agent-messaging.md) §6。§8 仍列出的边界（如死后 mailbox 持久化）属于后续增强，不是 Team 互通未实现 |
| P3-7 | SKILL.md frontmatter `license` | `src/agent/skills/loader.rs` 已解析 `license` 元数据（`SkillMetadata.license`），并有 frontmatter 回归测试 |

### 2026-12-22 线上细节对标复核（Claude Code v2.1.353–354 与社区反馈）

对照 Claude Code 官方 changelog 与社区常见抱怨逐条回源码核验；下列条目是原分板未覆盖的细节，按「确认缺口 / 已具备（留档）」分开记录。证据均为静态代码核查（未编译、未运行测试）。

#### 确认缺口

| ID | 状态 | 缺口 | 源码证据 | 验收标准 |
|---|---|---|---|---|
| D-1 | 待做 | Bash 输出未清洗 NUL 字节（`find -print0` 等），含 `\0` 的文本会直接进入对话/消息总线 | `src/core/tools/shell.rs:78-81` 仅 `String::from_utf8_lossy`；对照 `src/core/tools/web_fetch.rs:157` 已过滤控制字符，但 shell/Bash 链路无对应处理 | Bash/Shell/PowerShell 输出在进入工具结果前剔除或替换 NUL，并有回归测试 |
| D-2 | 待做 | 工具结果预算无 MCP 专用上限与 `MAX_MCP_OUTPUT_TOKENS`（上游 25k 字符/token 截断语义） | `src/core/tools/result_budget.rs:13-25,44-56` 默认 30_000、搜索 50_000、Skill 100_000；全仓检索 `MAX_MCP_OUTPUT_TOKENS` 为 0 匹配 | MCP 工具输出按可配置上限截断并保留持久化预览路径，有边界测试 |
| D-3 | 受限接线 | 沙箱细粒度配置键未消费：`sandbox.filesystem.ask`、`allowWrite`/`denyWrite`、`credentials.preset`、`autoAllowBashIfSandboxed`、`network.allowedDomains` | `src/core/config/settings_manager.rs:127,159-162` 只有 `SandboxFilesystemSettings::allow_read` 等部分字段；上述键全仓 0 匹配 | 各键有读取点并影响实际隔离/权限判定，有测试 |
| D-4 | 待做 | headless `-p` 无 SIGTERM 专用收尾；`ctrl_c` 经 `session` Notify 通知会话收尾，但外部 `kill -TERM` 路径未覆盖 | `src/entry.rs:235-259,736-803`（`HeadlessReport`、`tokio::signal::ctrl_c()`、`session: OnceLock<Notify>`）；`src/entry.rs` 无 `SIGTERM` 处理 | SIGTERM 与 Ctrl+C 共用同一终态收尾，`result` 行 always-last 且 usage 不丢失 |
| D-5 | 待做 | 自动记忆 `.star/memory.md` 无上限告警（上游 `MEMORY.md` 200 行 / 25KB 超限提示） | `src/commands/memory.rs:31,54,73,121` 每次请求重读并按内容哈希注入，无体积/行数检查 | 超限时提示用户精简，且不截断已有记忆内容 |
| D-7 | 未接线 | `WorktreeManager` 的创建/列举/移除未进入运行时调用链；后台 agent 并发结束或取消时的 worktree/分支清理与防误删无保证 | `src/agent/worktree.rs:13,31,35,49,112,151` 定义 `WorktreeInfo`/`WorktreeManager`，全仓无外部调用方 | 后台任务生命周期接入 worktree 清理，并发/取消竞态与未提交改动保护有测试 |

#### 已具备（留档，避免后续误判为缺口）

| 上游细节 | 当前证据 | 结论 |
|---|---|---|
| rewind 覆盖用户外部新改动 / symlink、hardlink 恢复风险 | `src/utils/checkpoint_manager.rs:212-236`（`rewind_target_is_safe` 检查父目录 symlink、目标 symlink 与 `nlink() > 1`）、`:246-266`（`matches_recorded_version` 仅允许当前内容等于已记录版本）、`:332-366`（`restore_backup` 写前二次校验）、`:376-420`（`check_origin_file_changed`），并在 `:591,668,684-685,778` 实际调用 | 已防外部改动覆盖与符号链接/硬链接逃逸；不属于缺口 |
| 提示词缓存跨重启稳定性（静态前缀含易变内容） | `src/agent/prompt_builder.rs:291-330,445-540` 静态块与准静态块分离；日期位于第二条 system，git 快照移到当轮 user 消息（`build_turn_context`） | 静态前缀在配置/cwd 不变时逐字节稳定；不属于缺口 |
| 凭据默认隐藏 / 脱敏 | `src/commands/config.rs:493-521`（`redacted_settings_json`）、`src/commands/parity/core.rs:117`（`redact`）、`src/core/observability/journal.rs:589-669`（`sanitize_value`）、`src/agent/compact/post_compact_cleanup.rs:223-231` | 配置导出、日志、Journal 与压缩清理均脱敏；不属于缺口 |

### 明确边界而非 TODO

- Git worktree 不是 OS 沙箱，不保证绝对路径、symlink 或主动脱离 Git 的子进程隔离。
- Dynamic Workflow 的 Node VM 不是安全沙箱。
- Windows 只保证直接子进程的进程组取消行为。
- CodebaseSearch 当前是 lexical BM25-style，不应描述为 embedding 语义检索。
- `skill_sandbox` 只是内容标记，不代表操作系统级隔离。

### 处理顺序

1. P0 已修复；后续先处理 P1：安全与核心协议、hooks、规则加载和 Chrome 完整能力。
2. 最后处理 P2/P3：兼容性、体验和低频 Claude Code 对标项；D-1～D-7 为 2026-12-22 线上细节对标补录，按同类优先级并入上述顺序。

每完成一项，应在本文件更新状态，并在 `docs/09-compatibility-baseline.md` 或对应设计文档同步实际接线范围。
