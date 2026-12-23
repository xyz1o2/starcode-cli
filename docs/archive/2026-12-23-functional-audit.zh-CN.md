# StarCode sc-dev-m 功能缺口审查

审查日期：2026-12-23，Asia/Shanghai。关联事项：7。工作区：H:/test/starcode。独立只读审查，未修复、提交、推送、合并或开 PR。

## 先补什么

| 顺序 | 建议 | 用户影响 | 详项 |
|---|---|---|---|
| 1 | 统一 CLI/TUI 会话租约 | 两个窗口可以覆盖同一会话 | F1，P1 |
| 2 | 常规 MCP 工具接入取消和请求状态 | 已有取消实现位于另一分支；普通调用忽略信号并长占全局锁 | F2，P1 |
| 3 | MCP 刷新真正撤销旧能力 | 禁用/删除服务和旧 schema 仍可能被发现、执行 | F3，P1 |
| 4 | 配置根隔离与 CLI 目标目录一致 | STAR_CONFIG_DIR 混入默认插件，-d 被早期子命令忽略 | F4/F5，P1 |
| 5 | headless 保存状态与唯一会话身份 | 保存失败被吞、同秒并发会话可能覆盖 | F6，P1 |

第二阶段补结果预算、MCP 大结果生命周期、多模态保真和 CLI 列表/退出码；第三阶段补 hook 配置契约。浏览器、协议与沙箱边界另列，不将竞品全部功能作为必须补齐项。

## 冻结基线和证据口径

- 分支始终为 sc-dev-m；完整 HEAD：479d23e31720c106fcb125594203d64c6371e130。
- 开始 2026-12-23 21:17:27 +08:00，代码证据复查 21:30:14 +08:00，报告完成后的最终复查 21:40:19 +08:00；期间及结束 HEAD 相同，git status --porcelain=v1 均为空（baseline-before/after/final.txt）。没有未提交实现差异或观察到的并行源码变更，不包含其他工作区修复。
- 未在 H:/、H:/test/、仓库根及仓库文件枚举中找到适用 AGENTS.md。已读取 CLAUDE.md、项目 rust-standards 技能、docs/08-development-standards.md。
- Cargo.toml 与成功的 cargo metadata 确认：单 crate；lib 为 starcode_cli，binary 为 starcode-cli；入口 src/lib.rs / src/main.rs。README 只作产品意图线索。
- 原有 target/debug/starcode-cli 是 ELF。本轮在仓库外 TEMP 独立 target 中从当前源码离线构建 Windows binary，实际运行 help 和 TEMP 配置复现。未安装依赖、改用户/项目配置、调用真实模型或 MCP 服务、产生外部业务写入。fixture/导出/日志/报告都在 TEMP。
- “已确认缺失”也包含静态分支能直接证明的缺失，不代表全部已集成复现；各项注明证据等级。P1 表示优先处理的正确性、任务状态丢失或主要功能中断；P2 表示条件触发的可靠性/体验问题；无新增 P0 证据。

以下源码位置均相对 H:/test/starcode/，行号基于冻结 HEAD。

## 主要缺口

### F1 · P1 · TUI 恢复没有持有会话租约

**状态：部分实现或未接通；静态链确认，锁 helper 测试通过。**

场景：两个终端通过 TUI /resume 或选择器恢复同一会话，或 CLI 已占用而另一个 TUI 再打开。SessionLease 的 OS 锁已实现，CLI --resume 会获取；TUI 的加载、worker 恢复确认、active ID 切换却没有租约。保存只保证 JSON 原子替换，不要求写者持锁，不同窗口的完整快照仍能覆盖。

证据：src/commands/chat.rs:100 → src/ui/services/session_restore.rs:85（load）、:96（RestoreSession）、:153（投递）、:197（active ID），状态结构无 lease；唯一生产获取点 src/entry.rs:193、:205；锁实现 src/utils/session_manager.rs:206、:231，保存 :175。session_lease_blocks_a_second_open_until_owner_drops_it，1 passed；未做可见双 TUI 复现。

应统一所有打开/切换入口的 lease，并交给实际会话所有者持有，成功切换再释放旧锁。验收 CLI↔CLI、CLI↔TUI、TUI↔TUI、恢复失败、关闭重开和异常退出；第二个打开者必须收到占用提示且不能写回。

### F2 · P1 · 常规注册 MCP 工具未进入已有可取消调用链

**状态：部分实现或未接通；静态真实入口确认，底层取消单测通过。**

场景：模型调用普通已发现的耗时 MCP 工具，用户取消/stop。初始化注册 McpToolWrapper，执行器优先 registry 分支，包装器忽略 _signal，走普通 manager.call_tool；只有 registry 查不到才走带请求 ID、任务登记的可取消实现。常规工具没有该登记，也不响应传入信号；普通调用等待最多 60 秒，并在整个调用中持全局 servers 写锁，其他服务控制也受阻。

证据：src/agent/workflows/star_agent.rs:1327 → src/agent/agent_core.rs:656、:671；src/agent/tool_executor.rs:1948 → src/tools/mcp_tool.rs:105、:120；src/core/mcp/manager.rs:124、:141；src/core/mcp/client.rs:83。另一条登记链在 src/agent/tool_executor.rs:2093、:3751、:3768，stop 入口 src/agent/workflows/star_agent.rs:194。core::mcp::request::tests 5 passed，仅覆盖底层，未验真实远端取消。

相关总预算边界：registryless MCP 管理在 src/agent/tool_executor.rs:2117 直接 await，无 registry invocation watchdog；discover_all 在 src/core/mcp/manager.rs:101 逐服务 await，单请求 60 秒不等于管理命令总耗时有界。

应统一 request controller、状态、取消和整体预算，消除跨执行持全局服务锁。以本地 mock 验收常规注册工具取消通知、任务终态、另一个服务仍可控制；不支持取消须提示远端结果未知，不自动重放有副作用调用。

### F3 · P1 · MCP refresh 只能追加，不能可靠撤销旧能力

**状态：部分实现或未接通；静态链确认，未执行热更新集成场景。**

场景：禁用/移除已连接 server，或服务端删工具/改 schema 后 refresh。initialize_mcp_servers 只遍历新配置，disabled 直接 continue，不移除旧 servers；refresh_mcp_tools 也只 register，不撤旧工具。ToolSearch 枚举 registry，可能继续展示旧能力。模型工具 McpRefresh 只刷新 manager，未同步 registry。

证据：src/core/mcp/manager.rs:331、:340、:341、:370；src/agent/agent_core.rs:664、:668、:671；src/core/tools/tool_registry.rs:46、:112；src/core/tools/tool_search.rs:308；模型刷新 src/agent/tool_executor.rs:3538，TUI 刷新 src/runtime/session.rs:1262。

应按有效配置和远端列表完整 sync，撤销来源项、更新 schema、失效缓存并明确 in-flight 请求策略。验收删/禁用服务、删工具、schema 更新、卸载插件及刷新失败；manager、ToolSearch、模型 schema、执行能力必须一致。

### F4 · P1 · STAR_CONFIG_DIR 未形成完整用户配置隔离

**状态：部分实现或未接通；静态路径与本地运行相互印证。**

场景：通过 STAR_CONFIG_DIR 隔离账户/实验环境。global_star_dir 支持变量，但插件 user scope 仍从 dirs::home_dir 构造普通 Storage，再拼 .star/extensions；SettingsManager 的 user-settings 也直接从 home 拼路径。部分配置已迁移，插件/用户设置仍来自默认目录，会串入另一套配置或错误。

证据：src/core/config/storage.rs:41、:43 对比 :143、:250；src/core/plugins/mod.rs:31、:54、:70、:89；src/core/config/settings_manager.rs:328、:330；src/core/utils/paths.rs:508、:513 只是拼接。Bash 会话授权测试 exit 101，断言前因默认用户扩展清单 JSON 错误失败；仅给子进程设 STAR_CONFIG_DIR=<TEMP>/isolated-global 复核仍访问同一默认清单。见 isolated-bash_session_approval_skips_repeat_prompts_and_preserves_explicit_ask_reason.log。未修改该用户清单；不属于 Bash 权限断言失败。

应统一 user-settings/provider/插件/技能/缓存/hooks 的全局根解析；兼容导入须明示来源。验收默认目录放无效 fixture、新根有效时不串读、不串写；不能以忽略损坏安全配置换取测试通过。

### F5 · P1 · CLI -d 被早期 MCP/Git 子命令忽略

**状态：已确认缺失；当前 Windows binary 已复现。**

场景：从 A 项目运行 starcode-cli -d B mcp list/export/add。早期分发发生在 run_cli 切目录之前，directory 只被 Init 使用；MCP、Git、Doctor 仍用原 cwd，可能操作错误项目配置或 Git 仓库。

证据：src/entry.rs:132、:138、:144、:245 对比 :284。TEMP A/B 分别配置 disabled 的 audit_fixture_A/B，从 A 执行 -d B mcp export <TEMP>/export-directory-repro.json，exit 0，导出的却是 audit_fixture_A。只写 TEMP 导出，未启动服务；见 cli-export-directory-repro.log、export-directory-repro.json。

应在所有子命令前解析/固定目标目录或传 project context。用双 TEMP 项目验收 MCP 读取/导出和 Git 只读命令均指向 B；不存在目录须非零退出。

### F6 · P1 · headless stream-json 保存可静默失败或同秒覆盖

**状态：部分实现或未接通；静态确认，未执行故障注入/模型端到端。**

场景：stream-json --resume 保存时磁盘不可写，或 STAR_HEADLESS_SESSION=1 下两个任务同秒完成。stream-json 用 let _ 丢弃保存错误，report 仍带 session_id，result.is_error 仅看整体 outcome；新 ID 是秒级 headless-<timestamp>，无 UUID/独占创建，可互相原子覆盖。非流式 resumed 保存错误则会传播。

证据：src/entry.rs:926、:934、:942、:949；最终报告 :796；非流式对照 :1385、:1389、:1397；覆盖保存 src/utils/session_manager.rs:175。附带模式差异：新会话保存开关仅在 stream-json 消费，text/jsonl 无相同接线。

应统一唯一身份/租约，分别反馈模型执行与持久化状态。用 mock 验收同秒并发、不可写/写失败、流式/非流式 resume；不得对未保存会话暗示可恢复。

### F7 · P2 · 可调工具结果预算没有接到实际结果处理

**状态：未接通；全仓调用点静态确认。**

场景：设置 STAR_MAX_TOOL_RESULT_SIZE 或 SelfConfig 的 tools.max_result_chars，期待立即限制结果并落盘。knob 声明 Immediate，但唯一读取者是 core/tools/result_budget.rs helper，生产路径没有调用；真实 agent loop 使用另一套固定 50,000 字符/1,000 行预算，MCP 又固定 25 KiB。因此 set/inspect 成功不等于结果预算变化。

证据：SelfConfig 注册 src/core/config/runtime_bootstrap/agent_runtime.rs:199；knob src/core/self_tuning/knobs.rs:289、:297；唯一消费 src/core/tools/result_budget.rs:40、:81；实际 src/agent/agent_loop.rs:643、:646；固定值 src/agent/compact/tool_output_compact.rs:41；MCP src/tools/mcp_tool.rs:135。helper 名全仓只有定义和自身单测调用。tool_budget_preserves_recent_batch_until_model_reads_it 通过，只证明最近批次保护。

应统一真实结果预算入口，明确字节/字符/token 与完整 artifact。验收真实执行器→模型消息链改值后下一次结果变化、完整路径可读、UTF-8 正确、恢复不循环，并保留最近结果首次可读语义。

### F8 · P2 · MCP 大结果缺接收边界、保留清理和磁盘配额

**状态：部分实现；静态确认，峰值内存/磁盘规模未实测。**

场景：服务返回大文本/JSON，或长会话持续落盘。stdio 先无界 read_line 再 parse Value，HTTP 先完整 text/bytes 接收；包装器 collect/join 后才判断 25 KiB 落盘，后续还有 clone。预览上限不代表接收内存上限。mcp-output/<uuid>.txt 无 TTL、总字节配额和会话引用生命周期；建目录/写盘错误直接 ?，已取得内容不能从本次结果找回。

证据：src/core/mcp/transport.rs:137、:143、:528、:536；src/tools/mcp_tool.rs:122、:126、:137、:140、:142、:173。全仓 mcp-output 只有写入点。src/core/tools/result_budget.rs:172 的通用 cleanup 没有生产调用，也不清理此目录。

应接收层明示大小上限或受控流式落盘，再有界预览；统一 artifact 总字节/单文件/时间/引用策略。验收本地 mock 超限、连续落盘、配额满、过期清理、写失败，测峰值内存；不自动重试有副作用工具。

### F9 · P2 · MCP 多模态和结构化结果在包装器丢失

**状态：已确认缺失；静态确认，未运行真实多模态服务。**

场景：MCP 返回截图、音频、内嵌资源、资源链接或 structuredContent。只要 content 是数组，包装器只取 item.text 并 join，其余 block 忽略，data=None 且不保留原始结果。纯图片可成空字符串成功，混合结果只剩文本，structuredContent 也无后备，下游 UI/模型无法恢复。

证据：真实 registry 入口见 F2；src/tools/mcp_tool.rs:122、:126、:128、:162、:178；src/agent/tool_executor.rs:2079 虽复制 data，上游已为空，不能算界面支持。

应保留类型，支持内容接入模型/界面或 artifact，不支持类型明确反馈。用本地 fixture 验收纯图、图文、音频、资源/链接、structuredContent-only，禁止静默空成功，并限制 Base64 内存放大。

### F10 · P2 · CLI MCP 输出未初始化国际化，显示 key 且丢数据

**状态：已确认缺失；当前 binary 直接复现。**

场景：普通 shell 执行 mcp list/export 等早期子命令。早期分发在 i18n::init 前返回，默认 dict 为空，t1 回退 key；MCP 又以 key 作为含占位符的模板，name 等 replace 无效，所以服务器名称/参数也不展示。

证据：src/entry.rs:245 对比 :322；src/core/i18n.rs:25、:32、:108；src/commands/mcp.rs:363、:371 起 List 模板。实际输出 cmd.mcp.list.headercmd.mcp.list.item  (from project (.star/mcp.json))，下一行继续 disabled/item key，无 audit_fixture_A 名称；export 仅 cmd.mcp.export.success。日志 cli-directory-repro.log、cli-export-directory-repro.log。clap help 正常，不依赖该词典。

应在早期子命令前建立可用词典/语言上下文。以真实独立进程验收英文/中文 list/status/成功/错误消息无原始 key，含名称、来源、禁用状态；不能只测预先 reset_for_tests 的同进程调用。

### F11 · P2 · MCP 命令失败仍返回成功退出码

**状态：已确认缺失；当前 binary 直接复现。**

场景：CI/IDE 依赖 exit code 判断 import/add/export 成败。分发捕获 execute_mcp_command 的 Err 后只 eprintln，仍 Ok(true)，main 正常结束；Git 同处却 exit 1。脚本会将失败配置操作当成功。

证据：src/entry.rs:138 至 :142，对照 :147 至 :149。mcp import <TEMP>/does-not-exist-597a322e.json 输出系统找不到指定文件 (os error 2)，**LASTEXITCODE=0**；无网络/配置写入。见 cli-error-exit-repro.log、cli-repro-exit-codes.txt。

应传播业务失败为非零退出。真实进程验收缺文件、坏 JSON、不可写目的地、无效 transport 和成功路径，分别断言 stderr 与退出码。

### F12 · P2 · Hook 禁用策略与 if 条件没有进入执行契约

**状态：已确认缺失；静态确认，未执行用户 hook。**

场景：导入 disableAllHooks、allowManagedHooksOnly 或 handler.if，期望停用、限制来源或按条件执行。loader 只取 root.hooks，解析 args/timeout/once/statusMessage 等却无 if；ManagedHook 无条件字段，两个禁用键无生产读取点。限制静默忽略，可能运行用户本以为不会运行的脚本。

证据：src/core/hooks/settings_hooks.rs:53、:63、:165、:185、:193；src/core/hooks/store.rs:121（类型）、:360（合并）；src/core/hooks/runner.rs:526（执行）。应实现限制或明确拒绝/警告不支持的限制。以无害本地 marker 验收全禁用、managed-only、if true/false/无效值和 user/project/plugin 组合；保留已完成 once/statusMessage/exec args。

## 已修历史线索、能力边界和覆盖情况

| 检查面 | 当前核验结果/源码 | 验证限度 |
|---|---|---|
| 主对话和工具闭环 | -p、TUI worker、stream、steering、确认总线、取消排空有真实入口：src/entry.rs:1288、src/runtime/streaming_session.rs、src/agent/agent_loop.rs | 运行中取消 drain mock 通过；未调真实模型，不声称实际开发任务完成率 |
| 模型不可用 | 缺密钥诊断、错误分类、fallback/recovery 存在；ModelFallbackManager 是 live path：src/llm/client.rs:346、src/agent/model_fallback.rs、src/agent/agent_llm.rs | 401/429/5xx/长流断线完整场景仍待验证，不沿用其他窗口供应商失败 |
| Auto Bash 反复弹窗 | 历史问题已有修复：本地只读 allowlist 先于分类器，复合命令分段复核显式规则：src/core/policy/policy_engine.rs:493、:503 | readonly_bash_chains 1 passed；会话授权执行器测试受用户扩展清单阻断，不宣称完整端到端通过 |
| 权限/凭据/边界 | ask/deny、Auto 项目路径边界、敏感路径逐次确认有实际 gate：src/agent/tool_executor.rs:1240、:1275、:1344；src/core/policy/project_edit.rs、src/agent/sensitive_paths.rs | 未做系统性绕过测试；启发式扫描不是运行时文件访问监控，未知 MCP schema 不等于被本地路径隔离 |
| 压缩摘要 | 已进入后续消息：src/agent/agent_loop.rs:793、:811、:851、:852 替换 messages，不能再报摘要没进下轮 | 真实模型摘要保真/长任务续接待评测 |
| 最近工具结果/ToolSearch 正文 | 最近批次保护和 llm_content 优先到模型已接线：src/agent/agent_loop.rs:649、src/agent/tool_executor.rs:2027 | 两项测试通过；可调预算仍见 F7 |
| memory 双阈值 | 已有 200 行/25 KiB 写前拒绝，保留旧数据：src/commands/memory.rs:7、:74、:84 | 对应测试 1 passed；不等于自动记忆抽取已实现 |
| 恢复上下文 | 原生 agent messages、pending local context、last usage、旧 transcript 兼容存在；TUI 异步加载→worker ack→UI commit：src/utils/session_manager.rs:12、:194；src/ui/services/session_restore.rs | F1/F6 仍有缺口；未做断电恢复 |
| MCP 发现/短名单 | 插件 MCP 在 discover 前接入；ToolSearch 返回 schema；核心名单和发现工具有实际调用：src/agent/workflows/star_agent.rs:1306、:1325；src/core/tools/tool_search.rs:308；src/agent/tool_routing/helpers.rs | 不是整条配置/注册链断开；热撤销、取消、内容缺口见 F2/F3/F9；未逐项验所有缓存失效 |
| CodebaseSearch/调用边 UI | 后端保留同名候选，structure 有歧义提示，UI 测试断言 Graph confidence：src/core/context/call_graph.rs:398、:860；src/core/tools/codebase_search.rs:2264；src/ui/components/tool_render.rs:2778、:2832 | 候选和渲染文本测试各 1 passed，不再报后端有字段但 UI 无提示 |
| ProjectMap freshness | 已递归检查项目项，不再仅看根 mtime：src/core/tools/project_map.rs:778、:804；文件修改失效测试通过 | 命中/retain 都遍历，内存全局锁内也检查（:900、:930）；大仓库成本未量化，不能宣称已解决 freshness 成本 |
| 原生协议 | Chat Completions/Anthropic 是主路径；Responses、Zen Gemini 原生、SystemOne 尚未接入且明确报错：src/llm/client.rs:763、:775、:779、:783 | GeminiProvider/ProviderFactory 未发现外部生产 factory 调用，不能凭模块算已接原生 Gemini；SystemOne 是概率评分接口，是否加入聊天产品应另决策 |
| 浏览器 | 内建 /chrome 只连 CDP/列 targets：src/commands/mod.rs:435 → src/commands/parity/web.rs:506、:524；src/core/chrome/mod.rs:166 导航、:172 截图为占位，slash 未暴露 | 部分实现；可选 DevTools MCP 可提供真实自动化但未执行，不能把占位成功文本算导航完成 |
| 沙箱 | 默认关闭、opt-in；Bash 原生包装接 shell 生命周期：src/core/tools/shell.rs:1239；Windows 原生不支持，自定义 network/filesystem 明确拒绝：src/core/sandbox/session.rs:10、:21、:41 | 拒绝自定义规则和 WSL 不等于原生 PowerShell 隔离测试通过；未验 Linux/macOS 真隔离；hooks、!、MCP 等不在统一隔离范围 |
| 其他明示能力边界 | /keybindings 是帮助而非文件重绑定编辑器；/autofix-pr 开 PR 无 CI 修复循环：src/commands/parity/trigger.rs:289 | 已有明确范围说明，作为产品投入项，不自动升级为优先缺陷；未逐键验 rules/output-style/插件 frontmatter |

文档漂移单独处理：README 仍提读取 CLAUDE.md，当前仓库指南/实现改为 STAR/STARCODE/AGENTS 并有 override 语义；实际 binary 名称以 Cargo 为准。docs/10 的 memory、lease、调用边 UI 线索已过期或仅部分更新；沙箱字段“全仓无读取点”也不准确，当前解析后明确拒绝自定义规则。不能机械照抄旧报告。

## 验证账本

Cargo 均 --locked --offline，独立 --target-dir 指向本目录 target；无新测试、快照刷新或依赖安装。执行后立即记录 LASTEXITCODE；日志末尾展示不替代退出码。

| 检查/测试筛选 | 真实结果 | 日志 |
|---|---|---|
| cargo metadata --no-deps --format-version 1 | exit 0，确认 lib/bin | cargo-metadata.json、baseline-after.txt |
| readonly_bash_chains_skip_the_classifier_but_honor_each_segments_rules | exit 0，1 passed | cargo-auto-test.log |
| bash_session_approval_skips_repeat_prompts_and_preserves_explicit_ask_reason | exit 101，1 failed，在断言前因默认用户扩展清单坏 JSON 阻断；设置 STAR_CONFIG_DIR 复核仍相同失败 | 同名 .log、isolated- 同名 .log |
| session_lease_blocks_a_second_open_until_owner_drops_it | exit 0，1 passed | 同名 .log |
| memory_index_limit_rejects_writes_without_modifying_existing_data | exit 0，1 passed | 同名 .log |
| tool_budget_preserves_recent_batch_until_model_reads_it | exit 0，1 passed | 同名 .log |
| llm_content_reaches_the_agent_level_result | exit 0，1 passed | 同名 .log |
| project_map_cache_invalidates_when_a_project_file_changes | exit 0，1 passed | 同名 .log |
| ambiguous_names_keep_every_candidate | exit 0，1 passed | 同名 .log |
| abort_drains_context_once_and_keeps_targeted_control_responsive | exit 0，1 passed | 同名 .log |
| startup_settings_do_not_silently_ignore_custom_security_rules | exit 0，1 passed | 同名 .log |
| wsl_does_not_enable_native_powershell_isolation | exit 0，1 passed | 同名 .log |
| core::mcp::request::tests | exit 0，5 passed | core_mcp_request_tests.log |
| codebase_search_structure_output_is_not_reported_as_zero_ranked_results | exit 0，1 passed，含 UI 歧义提示断言 | isolated- 同名 .log |
| headless_interrupt_drains_agent_and_keeps_usage_before_session_end | Cargo exit 0，但 0 tests；cfg(all(test, unix)) 限制，Windows 未执行，不计通过 | 同名 .log；src/entry.rs:1540 |
| cargo build --bin starcode-cli | exit 0，当前 Windows binary 成功，有现有 dead_code warning | cargo-build-bin.log |
| 当前 binary --help / mcp --help | 均 exit 0 | cli-help.txt、cli-mcp-help.txt |
| 当前 binary TEMP 目录/错误/列表复现 | 命令 exit 0，但暴露 F5/F10/F11 | cli-*.log、export-directory-repro.json |

合计：**16 个不同测试通过，1 个因本机用户扩展配置在断言前阻断，1 个 Unix-only 筛选为 0 项未执行**。阻断测试隔离复核又失败一次，不重复计数。测试批处理总退出 1，不是全绿。详见 test-results.txt。

旧 39d910263d9502f147c069dad7432265c28ab36b 的编译阻塞不适用于当前结果：本轮库测试和 binary 已从当前提交编译成功；未运行全库/all-targets gate，不代表全项目/全平台通过。

## 未覆盖和后续验收边界

- 未跑全量库测试、所有 integration targets、全部 UI 快照、fmt/clippy/doc gate；此次无代码改动，这些也不能替代定向功能证据。
- 未调真实模型完成多轮编程任务，未实测供应商认证/限流/流式中断计费，未做真实 MCP 写入或多媒体终端呈现、可见双 TUI 并发。模型不可用的完整恢复属于“实现存在但仍待验证”。
- 未验 Unix SIGTERM；src/entry.rs:258 当前仅安装 ctrl_c，SIGTERM 收尾需专项实现/验证，不能以 Windows 取消 mock 代替。
- 未验 Linux/macOS 真机隔离/进程树回收；Windows 拒绝测试不等于跨平台沙箱验收。
- 未跑大仓库 ProjectMap 命中耗时、MCP 超大输入峰值内存/磁盘基准；静态确认遍历/完整接收，但未量化规模。历史 LNK1104 和结构查询耗时不沿用为本轮故障。
- 未系统验全部插件 frontmatter、动态工作流并发/取消/重放、所有配置键和所有工具异常恢复；这是重点功能审查，不是全项目无遗漏保证。
- 后续须用普通初始化后注册的 MCP 工具、真实独立 CLI 进程验收；只测 helper、registryless fallback 或预先初始化的全局状态，会漏掉本轮接线问题。

证据/报告目录：C:/Users/Administrator/AppData/Local/Temp/starcode-functional-audit-20261223-597a322e/。TEMP 可能被清理，建议协调者将报告附到事项 7。




