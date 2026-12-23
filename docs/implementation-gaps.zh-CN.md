# StarCode 未实现项分板

> 最近定向复核：2026-12-23（质量门禁、工具文本、权限、memory 与会话恢复；其余条目未在本轮全面重验）。
>
> 本文是当前未实现、未接线或仅有替代方案的活清单。完成项必须同时给出源码接线与验证证据，再从对应分板移到文末的已收尾区；不得因条目删除或其他分支已有提交就认定当前实现完成。

## 口径

- **未实现**：代码中没有能力，或只有返回 `NotImplemented` / 显式报错的骨架。
- **未接线**：类型和函数存在，但没有进入运行时调用链。
- **受限**：已有替代方案，但语义、平台覆盖或安全边界弱于 Claude Code。
- **文档声明**：设计文档明确列为目标或待做，不能当作现有能力。

## P0：影响正确性或安全边界

既有 P0 修复与证据已移至文末「已收尾」区，不再混在未实现项中。本分板为空不代表完成了全仓安全审计。

## P1：已有骨架但能力不完整

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| P1-1 | 待做 | `/chrome` 只有 CDP 连接与标签页列表 | `src/commands/parity/web.rs` | navigate、click、type、screenshot、network log、console log、wait-for-element 可用并有测试 |
| P1-2 | 待做 | OpenAI Responses、Gemini 原生、Zen `/systemone` 协议未接入 | `src/llm/mod.rs`、`src/llm/client.rs` | 各协议至少完成流式文本、工具调用、usage 和错误映射 |
| P1-3 | 待做 | `.claude/rules/` / `.star/rules/` 不支持 `paths:` 条件加载，也不支持 `claudeMdExcludes` | `docs/claude-code-alignment.md` §2.2/§2.3 | 规则按路径条件进入上下文，排除配置生效并有边界测试 |
| P1-4 | 待做 | 9 个 hook 事件未注册 | `src/core/hooks/store.rs` | `PostToolBatch`、`ConfigChange`、`InstructionsLoaded`、`CwdChanged`、`FileChanged`、`Elicitation`、`WorktreeCreate`、`PreModelSwitch`、`PostModelSwitch` 可触发 |
| P1-5 | 部分支持 | hook handler 的 `if` 条件门控仍未实现；`once`、`statusMessage` 与 exec-form `args` 已有接线 | `settings_hooks::convert_handler` 解析后三者，`runner` 的 once ledger、display label 与命令构造消费；`if` 未进入 ManagedHook | 继续补 `if` 的条件匹配，不重复实现已支持字段；保留 settings 解析、一次性语义、状态显示与 exec argv 测试 |
| P1-6 | 待核实 | 命令隔离模块存在，但未确认 Bash 默认走 OS 隔离 | `src/core/sandbox/mod.rs` | 各平台执行路径、失败行为和降级策略明确，运行时接入有测试 |
| P1-7 | 待做 | `.star/rules/`、`output-styles/`、`themes/`、`keybindings.json` 文件加载缺口 | `docs/claude-code-alignment.md` §2.3 | 文件发现、优先级、错误处理和覆盖行为有测试 |
| P1-8 | 待做 | `/autofix-pr` 只创建 PR，没有 check→fix→push 循环 | `src/commands/parity/trigger.rs` | 轮询 CI、提取失败日志、修复、提交和终止条件均可验证 |

## D：运行时缺口的定向复核

保留历史 ID 便于追踪，但以下状态只描述当前源码，不能从其他分支的提交推断完成。`3361d87` 存在于本地 Git 对象库，但不属于本次复核 HEAD 的祖先；其中 memory 追加检查与 CLI lease 不能当作当前分支已接线的证据，CLI lease 也不能直接代表 TUI 恢复和保存均有排他保护。

| ID | 状态 | 缺口 | 当前证据 | 验收标准 |
|---|---|---|---|---|
| D-2 | 受限（管理层与资源治理） | 远端工具返回闭环已收尾；MCP 管理命令、磁盘 retention/配额与接收阶段内存上限仍待处理 | 注册 wrapper 与动态执行器共用 `core::mcp::result_output`，JSON/TXT 落盘、模型完整地址与极小预算失败已验证；剩余范围见 `docs/mcp-output-budget.zh-CN.md` | 后续统一管理命令输出预算与项目资源治理；不要把远端工具闭环等价为全部 MCP 输出、传输内存或多模态能力结案 |
| D-3 | 待做 | headless `-p` 未接入 SIGTERM 的有序收尾 | `src/entry.rs::run` 仅选择 `tokio::signal::ctrl_c`；现有 interrupt 生命周期不等于 SIGTERM 入口 | Unix SIGTERM 进入同一取消/排空路径，保留 usage 与终态，子进程测试验证退出与收尾 |
| D-5 | 待做 | MEMORY.md 的 200 行 / 25 KiB 双上限及超限拒写未完整实现 | `src/commands/memory.rs::append_memory_to_path` 和 `src/core/memory/classification.rs::{load_index,save_index}` 无容量校验；`src/agent/skills/custom.rs::configure_custom_agent` 只注入前 200 行；`src/commands/parity/memory.rs` 忽略索引加载/保存错误 | 明确各 memory store 的边界，双阈值先到者为准，超限拒写且旧索引不变，错误在真实命令路径可见；覆盖 UTF-8 和阈值边界 |
| D-6 | 待做 | 同一会话可被多个终端同时恢复并覆盖写回 | `src/entry.rs::resolve_resume_session`、`src/ui/services/session_restore.rs`、`src/utils/session_manager.rs::{load_session,save_session}` 未持有跨进程租约；`.latest` 只是指针 | 同项目/同 ID 排他占用，不同 ID 可并存；退出、切换与异常终止后释放，双进程回归测试验证 |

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

## Q：质量工程的剩余债务

| ID | 状态 | 当前事实 | 下一步验收 |
|---|---|---|---|
| Q-1 | 收敛中 | CI 已包含 all-targets 测试与独立 doctest、job 独立临时/用户配置目录；Clippy 仅对清理过的类别逐项阻塞，仍有 `field_reassign_with_default`、`new_without_default`、循环/排序和参数数量等存量警告 | 按类别清零后升级 lint，保持所有目标可编译和测试断言不变；全量零警告前不启用 `-D warnings` |
| Q-2 | 受限 | `tests/cli_smoke.rs`、`tests/mcp_stdio.rs`、`tests/codebase_search.rs`、`tests/skill_permissions.rs`、`tests/plugin_config.rs` 已覆盖真实离线入口、权限执行链与配置隔离；不再把只打印的临时 probe 当测试 | 后续补 headless 本地 mock provider、取消/会话恢复和完整工具轮次的进程级契约，不把局部集成覆盖称为完整端到端覆盖 |
| Q-3 | 待做 | lib 测试仍共享进程级 env/CWD 等状态；checkpoint 环境 guard 只能恢复原值，不保证并行隔离 | 存量测试逐模块改为显式目录、Config 与依赖注入；隔离完成前继续 `--test-threads=1`，不以删除串行参数作为收尾 |

## 明确边界而非 TODO

- Git worktree 不是 OS 沙箱，不保证绝对路径、symlink 或主动脱离 Git 的子进程隔离。
- `agent::worktree::WorktreeManager` 未进入生产构造链；`EnterWorktree` / `ExitWorktree` 已在 `runtime_bootstrap/agent_runtime.rs` 注册。独立类型未使用不等于 worktree 功能全无，后续应决定复用或移除该类型，而不是重复实现已注册工具。
- Dynamic Workflow 的 Node VM 不是安全沙箱。
- Windows 只保证直接子进程的进程组取消行为。
- CodebaseSearch 当前是 lexical BM25-style，不应描述为 embedding 语义检索。
- `skill_sandbox` 只是内容标记，不代表操作系统级隔离。

## 处理顺序

1. 先处理 P0：预算正确性、跨语言召回、Auto Mode 权限边界、Subagent 消息装配。
2. 再处理 P1：安全与核心协议、hooks、规则加载和 Chrome 完整能力。
3. 最后处理 P2/P3：兼容性、体验和低频 Claude Code 对标项。

每完成一项，应在本文件更新状态，并在 `docs/claude-code-alignment.md` 或对应设计文档同步实际接线范围。

## 已收尾：接线与回归证据

以下保留既有修复的可追踪证据，不计入上面的未实现分板。

| ID | 状态 | 原缺口 | 当前接线 | 验证证据 |
|---|---|---|---|---|
| P0-1 | 已修复 | 项目指令预算混用 UTF-8 字节与字符 | `src/utils/project_context.rs` 统一按 Unicode 字符累计与截断 | 预算、来源标签、分隔符和多字节回归测试 |
| P0-2 | 已修复 | 中文查询无法直接召回英文标识符 | `agent::tool_routing::query_rewrite` 与 `tool_executor::normalize_codebase_search_query`；失败回退分词 | `chinese_query_cannot_reach_english_identifiers_without_cjk_in_the_index`、`rewritten_terms_reach_the_english_identifier`；改写 8s 超时回退 |
| P0-3 | 已修复 | Auto Mode 危险整族 allow 剥离与恢复缺接线 | `PolicyEngine::set_approval_mode`、`legacy_verdict` | 进入/退出 Auto、重载与 legacy 整族 allow 模式切换测试；非 Auto 行为保留 |
| P0-4 | 已修复 | Subagent 消息投递缺少 hub 的装配与诊断 | `build_runtime_services`、`new_shared_router()`、`deliver_message` | `spawned_identity_is_the_same_as_the_consumers_mailbox`、`deliver_message_without_hub_fails_explicitly_without_sending` |
| P0-5 | 已修复 | 首条命中的 PolicyRule deny 可被 bypass 或其他来源 allow 越过 | `PolicyEngine::evaluate_for` 在模式与 grant 之前检查选中 deny；保留原 first-match priority | `configured_denies_outrank_bypass_allow_sources_and_permission_hits`；真实 Skill/Write 集成回归见 `tests/skill_permissions.rs` |
| D-2-tools | 已修复 | 远端 MCP 工具的原始结果/错误在事件和模型消息中无界，缺少完整结果回读 | 两入口共用 `result_output`；当前调用方目录、UUID 原子发布、JSON 权威副本与 TXT 可读视图；超限 data 只带凭据，小结果不变 | 两平台全量测试通过；真实 Agent/HTTP/Read 回归覆盖两入口、RPC data、权限、取消、回滚和 32 字符预算；极小预算不会虚报成功，事件无原始大结果 |
| D-1 | 已修复（模型工具文本） | provider 工具消息中的 NUL 未清洗 | `ToolResultBudget::enforce` 对所有工具文本清洗，含 Read 截断豁免；`Agent::apply_tool_result_budget` 依据内容变化发布 | `nul_is_removed_even_when_the_read_tool_is_exempt_from_truncation`、`tool_budget_publishes_line_truncation_and_nul_cleanup_before_provider`；不修改原文件、用户正文或工具参数 |
| Q-4 | 已修复 | MCP stdio 在 EOF 前漏回请求，CLI 退出多打空行 | `context_server::run_stdio_server` 排空请求通道；`entry::run_early_subcommand` 不输出空响应 | `tests/mcp_stdio.rs` 的握手、检索、错误与 EOF 排空五项进程回归 |
| Q-5 | 已修复 | 用户插件/扩展绕过 STAR_CONFIG_DIR，隔离配置仍读取旧 home 的插件清单 | `Storage::global_extensions_dir/global_extensions_config_path/global_marketplace_dir`；用户 scope 插件与扩展 registry 共用这些路径，默认路径不变 | `tests/plugin_config.rs` 用独立子进程和含空格的重定向根，断言用户/项目 scope 分离与只读路径解析无写入；不回读旧 home，也不忽略损坏清单 |
| Q-6 | 已修复 | 默认 prompt bundle 预算装不下全部核心工具指南，尾部 Write 说明被丢弃 | `cached_system_prompts_max_chars` 默认从 36,000 调到已验证够用的 40,000；显式配置仍可缩减预算 | `default_max_chars_covers_all_core_guides` 保留原断言，无需放宽检查或扩大为无上限 |
| Q-7 | 已修复 | 合法短答在后续回合被长度启发式要求额外总结 | `Agent::process_llm_response` 对非空无工具正文返回终态，空正文/仅推理仍走原恢复分支 | `short_nonempty_answers_finish_later_turns_without_an_extra_request`、`empty_and_thinking_only_answers_still_request_recovery`；保留真实验证提醒回归 |
| Q-8 | 已修复 | worktree 删除后重新上溯项目根，注销索引误指向父仓库 | `watcher::normalized_root` 对缺失路径保留已捕获的绝对身份，`unregister_root` 只清理对应根 | `deleting_a_worktree_unregisters_its_cache_without_touching_the_parent_repo`；真实 Git worktree 清理/保留回归 |
| Q-10 | 已修复 | Windows canonical 路径与普通全局路径比较不一致，全局 `.star` 可被误认成项目根 | `find_nearest_project_star_dir` 按同一规范化目录身份排除当前与旧全局状态根，不改变项目 Git/最近 `.star` 优先级 | `tests/plugin_config.rs` 在独立子进程的全局 `.star` 旁用 canonical 项目路径验证隔离；CallGraph 数据库回归不再扫描用户目录 |
| Q-11 | 已修复 | 缺失 UI 快照基线被 `*.snap` 忽略，本机二次通过掩盖干净 CI 失败 | `.gitignore` 为 `tests/snapshots/ui/*.snap` 添加例外；29 份首次生成基线逐份核对后保留，不更新原有 8 份基线 | 按 fixture/断言核对字符、颜色与 modifier；二次全量运行不得创建或改写基线，新文件须随测试提交 |
| Q-9 | 已修复 | 子代理运行说明和长路径被当作任务长度，短任务额外触发 AutoPlan，干扰恢复回合的请求顺序 | `StarAgentRunner` 首流交接原始任务 → `StarAgent::process_user_input_stream_with_routing` → `Agent::run_input_stream_with_routing`；完整模型输入、附件和事件不变 | 长路径与原生输入来源单测；四项真实 resume HTTP 回归验证取消、失败、当前模型/权限和原生历史；不关闭真正复杂任务的 AutoPlan |
