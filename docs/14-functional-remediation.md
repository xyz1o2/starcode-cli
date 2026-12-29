# 第 14 章 功能审查与修复验收

## 14.1 初始基线与范围

2026-12-23 在现有工作区审查 sc-dev-m，冻结 HEAD 为 479d23e31720c106fcb125594203d64c6371e130，开始和结束工作区干净。完整的十二项初始发现、精确源码行号、调用链、复现、验收点和未覆盖范围保留在[原始审查记录](archive/2026-12-23-functional-audit.zh-CN.md)，归档不随后续修复改写。本文跟踪当前修复状态，不能把初始发现直接当作修复后的现状。

本轮先修 F1–F6 六项 P1；F7–F12 六项 P2 保持待办。直接在 sc-dev-m 本地实施，不提交、推送或调用真实外部模型/MCP 业务写入。验证使用本地 mock、独立进程和 TEMP 配置，保护用户真实配置。

## 14.2 修复与验收台账

| ID | 级别 | 初始缺口与影响 | 本轮状态 | 必须验收 |
|---|---|---|---|---|
| F1 | P1 | TUI 恢复无租约，多窗口完整快照互相覆盖 | 已修，Windows 定向通过 | worker 持租约；CLI↔CLI/CLI↔worker、TUI 恢复/保存、失败切换、强杀释放后重开 |
| F2 | P1 | 注册 MCP 包装器忽略取消，远端执行占全局锁 | 已修，回环入口通过 | 注册执行器 stop/取消、原始调用 ID/参数、另一服务、终态/错误清理、60 秒预算 |
| F3 | P1 | MCP refresh 不撤销 disabled/删除项及旧 schema | 已修，回环入口通过 | 配置→McpRefresh→registry/ToolSearch/模型 schema/执行；缓存、插件撤销、进行中请求 |
| F4 | P1 | STAR_CONFIG_DIR 仍混入默认用户插件和设置 | 已修，独立 CLI 通过 | custom-root 读写隔离、默认文件不变、坏插件错误可见、坏权限 settings 阻止启动 |
| F5 | P1 | -d 被早期 MCP/Git/Doctor 分发忽略，操作错项目 | 已修，独立 CLI 通过 | A/B export、add/remove、无 -d、相对/无效目录、Doctor/Git 检查、headless 保存 |
| F6 | P1 | headless 保存错误丢弃、秒级 ID 可覆盖、模式不一致 | 已修，独立 CLI 通过 | 三格式保存/恢复、并发 UUID、确定性写失败、取消保存和重开 |
| F7 | P2 | SelfConfig 工具结果预算声明与实际处理未接通 | 待办 | 真实消息链改值生效、完整结果可找回、Unicode 和最近结果保护 |
| F8 | P2 | MCP 大结果缺接收界限、保留清理和磁盘配额 | 待办 | 有界接收、峰值内存、配额/过期/写失败 |
| F9 | P2 | MCP 图片/音频/资源/structuredContent 在包装器丢失 | 待办 | 多类型结果保真、UI/模型输入、不静默空成功 |
| F10 | P2 | 早期 CLI 未初始化 i18n，列表显示 key 丢服务器名 | 待办 | 独立进程英文/中文 list/status/错误消息 |
| F11 | P2 | MCP 子命令失败仍退出 0 | 待办 | 真进程错误与成功退出码，不能只看 stderr |
| F12 | P2 | hook disable/managed-only/if 限制未消费 | 部分：`disableAllHooks` / `allowManagedHooksOnly` 已实现并验证（§14.7）；handler `if` 仍待办 | 来源/条件门控、坏值反馈、保留 once/args |

## 14.3 能力边界

- 主模型路径为 OpenAI Chat Completions 与 Anthropic；Responses、Zen Gemini 原生与 SystemOne 未接入。模块存在不代表主对话支持，SystemOne 是否适合聊天另行决定。
- 内建 /chrome 仅连接 CDP 和列 targets；导航、截图等后端占位不算完成。自配 DevTools MCP 是可选外部能力。
- Bash 原生沙箱默认关闭、opt-in；Windows 原生 PowerShell 不支持，WSL 可用不等于已隔离。自定义规则当前明确拒绝；hooks、!、MCP 不属于统一 OS 隔离范围。
- memory 200 行/25 KiB、最近工具结果保护和 ToolSearch 正文、调用边歧义 UI 提示已有实现与初始定向证据，不重复报旧问题。ProjectMap 已递归检查 freshness，但大仓库成本未量化。

## 14.4 本轮验证

实施前：原审查库测试/binary 离线构建成功，16 项定向测试通过，1 项因默认用户扩展清单坏 JSON 在断言前阻断，1 个 Unix-only 筛选在 Windows 为 0 项，详见原始记录。旧 worker 的 `p1-third.log` 为 4 项通过、退出码 0；此前 `p1-second.log` 有 1 项失败，`fix-check4.log` 有 E0509，不能将它们混作全部入口通过。

2026-12-24 接续时分支 sc-dev-m、HEAD `602900f5839bd05228c65592301e9f83b452e86c`，工作区干净，旧代码、测试与文档首版已在现有提交中。接续过程中共享工作区被外部推进到 `418b6c5f2e690db5009a05d3d871faaa2e207de1`，包含本轮代码与测试；本 worker 没有执行提交、推送或切换分支。以下记录区分此次实际运行结果与初始基线。

终版整理期间共享 HEAD 再由外部推进到 `27f24708fc34674d73c98b19491e9387cae457e5`，纳入此前文档与更严格竞态断言；仍非本 worker 提交。本次最后补充验证记录保留为工作区改动，不重写外部提交历史。

所有 Cargo 验证使用 `--locked --offline --target-dir <TEMP>/starcode-functional-audit-20261223-597a322e/target`，复用已无运行者占用的独立 TEMP 缓存；子进程显式传 `STAR_CONFIG_DIR`，不安装依赖、不修改真实用户配置、不访问外部业务服务。日志保留在同一个 TEMP 目录，不能作为仓库唯一证据，行为和数量同时写入本文。

| 实际命令（省略上述公共 Cargo 参数） | 数量 / 退出码 | 证据 |
|---|---|---|
| `cargo test --lib p1_ -- --test-threads=1` | 9 passed，exit 0，61.03 秒 | `continue-lib-final.log`；注册 MCP 的 60 秒预算也真实等待到终态 |
| `cargo test --test p1_functional -- --test-threads=1` | 9 passed，exit 0，5.96 秒 | `continue-cli-secure.log`；其中 8 项行为测试、1 项由父测试调用的子进程探针，不重复算探针为独立入口验收 |
| `cargo test --lib ui::services::session_restore -- --test-threads=1` | 7 passed，exit 0 | worker 恢复/保存与 UI 确认、失败回退、项目切换、断连和调度边界 |
| `cargo test --lib core::mcp -- --test-threads=1` | 29 passed，exit 0 | 请求 controller、server 与 transport 回归 |
| `cargo test --lib core::config -- --test-threads=1` | 121 passed，exit 0 | 配置/provider/storage 根与优先级 |
| `cargo test --lib core::tools::tool_search -- --test-threads=1` | 21 passed，exit 0 | 搜索与 schema 发现行为 |
| `cargo test --lib utils::session_manager -- --test-threads=1` | 13 passed，exit 0 | 保存、旧快照兼容、latest、锁和非法 ID |
| `cargo test --lib runtime::control_requests -- --test-threads=1` | 4 passed，exit 0 | 空闲 worker 控制回归 |
| `cargo test --lib runtime::session -- --test-threads=1` | 10 passed，exit 0 | 流式控制/延期动作 |
| `cargo test --lib core::plugins -- --test-threads=1` | 5 passed，exit 0 | 本地插件清单与 MCP 发现 |
| `cargo test --lib core::policy::settings_rules -- --test-threads=1` | 17 passed，exit 0 | 权限来源/优先级与项目层限制 |
| `cargo test --lib readonly_cache_is_scoped -- --test-threads=1` | 1 passed，exit 0 | 缓存按项目/当前权限隔离 |
| `cargo test --lib bash_session_approval_skips_repeat_prompts -- --test-threads=1` | 1 passed，exit 0 | 原默认用户坏扩展阻断的真实 Bash 授权回归，现在独立配置根通过 |
| `cargo test --lib entry:: -- --test-threads=1` | 1 passed，exit 0 | 三格式保存报告 helper，仅作补充 |
| `cargo test --lib core::tools::tool_registry -- --test-threads=1` / `headless_hook_tests` | 各 0 项，exit 0，不计验收 | 前者无同名模块测试；后者 `cfg(all(test, unix))` 在 Windows 不编译 |
| `cargo check --workspace --all-targets --locked --offline` | exit 0 | `continue-check-final.log` |
| `cargo fmt --all -- --check` | exit 0 | `continue-fmt-final.log` |
| `cargo test --lib p1_registered_mcp_completion_race -- --test-threads=1` | 1 passed，exit 0，0.47 秒 | `continue-race-final.log`；正常/isError/协议错误与四次同时完成/取消竞争，远端只调用一次 |
| `cargo clippy --workspace --all-targets --locked --offline -- -D clippy::await_holding_lock -D clippy::await_holding_refcell_ref` | exit 0 | `continue-clippy-final.log`；存量 advisory warnings 保留，没有启用全量 `-D warnings` |
| `python <TEMP>/check_continue_docs.py` | 5 文件、79 相对链接、0 broken，exit 0 | SUMMARY、README 与第 10/12/14 章目标文件存在；不等同所有站内锚点验收 |

新增 headless 三格式测试实际执行 12 次 CLI，使用回环 HTTP provider 返回公开 fixture；另测并发新会话、A/B `-d` 保存、CLI 所有者互斥/强制退出释放、remote cancel 保存与再次恢复。确定性保存失败用目录代替 `.latest` 文件，任务完成后持久化失败必可见，适用于 Windows 管理员权限；没有以只读属性声称覆盖写失败。

本轮中间失败保留：新 provider mock 在 Windows 继承非阻塞 socket 导致夹具 panic/析构重复 panic，退出 `0xc0000409`，已修夹具后 2 项通过；新增 McpRefresh 入口回归发现结果缓存短路，6 passed/1 failed、exit 101，修复后 9 项通过；坏安全 settings 曾被旧加载器跳过，CLI 8 passed/1 failed、exit 101，补公共 bootstrap 校验后 9 项通过。中间失败、0 tests 与运行未结束均未记为通过。

## 14.5 修复位置与现行契约

| ID | 生产接线 | 现行行为与回归落点 |
|---|---|---|
| F1 | `utils/session_manager.rs`、`runtime/messages.rs`、`runtime/control_requests.rs`、`runtime/session.rs`、`ui/services/session_restore.rs`、`agent/workflows/star_agent.rs`、`entry.rs` | `SessionLease` 随真实 worker/agent 持有；先取得目标租约再提交上下文，加载失败/worker 拒绝保留旧租约；保存校验租约路径。`session_restore` 7 项及独立 CLI 所有者测试 |
| F2 | `tools/mcp_tool.rs`、`core/mcp/manager.rs`、`core/mcp/server.rs`、`agent/tool_executor.rs`、`runtime/control_requests.rs` | 包装器通过请求 controller，关联 originating tool-call ID；全局映射锁不跨远端等待，按服务锁；取消通知支持/不支持均如实报告，禁止自动重放，完成/错误/future 丢弃清理登记。注册调用预算 60 秒，取消发送最多另 5 秒 |
| F3 | `tools/mcp_tool.rs::refresh_runtime`、`core/tools/tool_registry.rs`、`core/tools/tool_search.rs`、`agent/tool_executor.rs`、`agent/agent_core.rs` | manager 按来源完整替换；schema 和 ToolSearch live/frozen 同步撤销，模型工具缓存随 generation 更新。McpRefresh 不得命中旧结果缓存，其它工具缓存加入 registry generation；刷新整体预算 65 秒 |
| F4 | `core/config/storage.rs`、`settings_manager.rs`、`runtime_bootstrap.rs`、`external_configs.rs`、`core/plugins/mod.rs`、`extensions/registry.rs`、prompts/secure-storage/permission 路径 | 全局文件统一 `Storage::global_star_dir()`；非空 STAR_CONFIG_DIR 不混读旧默认根，空/未设置仍走默认。不自动迁移真实默认根；外部兼容默认读取在 custom-root 下隔离，显式外部根仍尊重。有效权限 settings 坏 JSON/读失败阻止 runtime 启动 |
| F5 | `entry.rs::run` | 所有早期与交互/headless 分发前一次解析 `-d`，相对 `-d` 从调用者 cwd 解析，后续相对文件参数相对所选 cwd。非法目录直接非零失败；无 `-d` 保持原 cwd |
| F6 | `entry.rs`、`agent/workflows/star_agent.rs`、`utils/session_manager.rs` | UUID 身份代替秒级时间戳；三格式共用 lease/保存。新会话在设置 STAR_HEADLESS_SESSION 时开启保存（`0/false/off` 关闭，空值沿用已设置语义），resume 总保存同一 canonical ID。stream-json result 增加 task_is_error/persistence，保存失败 session_id 为 null、is_error=true；text/jsonl 保留正文协议并通过 stderr/非零退出暴露写失败 |

刷新策略：本地配置/插件解析失败保持上一完整快照；进入远端发现阶段先撤 MCP schema，禁止新派发，失败服务清空工具/resources/prompts，健康服务统一发布。已派发请求持有原连接，可完成或被原 owner 取消；旧 wrapper 在 manager 撤销后不能新派发。ToolSearch 与模型 schema 均由 registry 当前代数装配，内建工具保留。插件初始化错误在 headless 仍沿用“错误可见后继续主任务”契约，不能把它当作插件初始化成功。

## 14.6 未验证边界与下一步

- 本轮为原生 Windows、本地回环与独立 CLI 验证；没有完整真实终端两窗口 TTY 操作，也未执行 Linux/macOS 平台验收。TUI 恢复/切换/保存经过生产 service 与 worker 控制入口，CLI↔CLI 经过真实二进制。
- 并发新会话验证为两个同时启动子进程，身份由 UUID 生成；不依赖或强制两个进程恰好落在同一墙钟秒。
- remote cancel 收尾经实际 CLI 验证；Ctrl+C drain 的既有库回归为 Unix-only，本轮 Windows 未运行。原生 Windows Console Ctrl+C 与 Unix SIGTERM 未作人工入口验收。远端协议取消发送成功不代表远端已停止；不支持取消时结果未知。
- 默认根未覆盖路径兼容仅作只读路径探针；未修改真实 home 制造坏 fixture。新有效根与坏 sibling 的隔离、默认真实文件字节不变、坏有效根解析反馈已验证。
- 不声称全仓、全平台全绿；中间命令失败与未验证平台保留。F7–F12 六项 P2 维持 14.2 待办，没有本轮实现。

下一轮最高价值候选是 F8：MCP 大结果的有界接收、磁盘配额和过期清理，直接影响响应延迟、内存与长期使用稳定性；其次补 F11 子命令真实失败退出码，使自动化调用能准确判断成功。Responses/Gemini 原生链路、内建 Chrome、Windows 原生沙箱仍按 14.3 的能力边界记录。

## 14.7 Hooks 安全门禁实现（`disableAllHooks` / `allowManagedHooksOnly`，2026-12-27）

**范围与作用域**：本轮只实现 `disableAllHooks` 与 `allowManagedHooksOnly` 两项门禁，不新增事件、不改 handler `if`、文件监听、UI 或无关 P2/P3。配置读取顺序沿用现有 settings 加载（低 → 高）：global（`STAR_CONFIG_DIR`/`~/.star/settings.json`）→ 项目 `.star/settings.json` → 项目 `.star/settings.local.json` → 显式 managed 文件（`STAR_HOOKS_MANAGED_SETTINGS_FILE`）。只有 managed 文件解析出的 hook 标为 managed 来源；`.star/hooks.json`（`/hooks` store）、plugin hook、子代理/技能定义级 hook 均为非 managed。来源标记是加载时派生字段（`#[serde(skip)]`），持久化文件里手写 `source_kind` 不会生效。

**生效语义（对齐 Claude Code）**：

- managed 层 `disableAllHooks: true`：停用全部 hook（含 managed）；工具本身照常执行。
- managed 层 `allowManagedHooksOnly: true`：只执行 managed 来源 hook；用户/项目/plugin/定义级 hook 全部跳过。该键只在 managed 层生效：非 managed 层写 `false` 不能解除，写 `true` 不会反向屏蔽用户 hook。
- 非 managed 层 `disableAllHooks: true`：不能关闭 managed hook，收紧为只保留 managed 来源；未配置 managed hook 时等价于全停用。更高优先级层的显式布尔值覆盖低层（global < project settings.json < project settings.local.json，managed 显式值最高）；`null` 视为未设置。
- 两项都未配置且配置可读：`Unrestricted`，保持既有 hook 执行行为不变。

**fail-closed 与诊断**：任一受支持设置文件存在但不可读（权限/IO/目录）、JSON 无法解析或根不是对象、或 `disableAllHooks` / `allowManagedHooksOnly` 不是布尔值/`null` 时，`resolve_hooks_gate` 返回带文件、键与原因的 `HooksGateError::diagnostic()`。真实 PreToolUse 入口（`run_pre_tool_hooks_scoped` → `run_with_owner`）把该错误作为 hook engine 错误向上返回：受保护的工具调用不执行、任何 hook 不执行，诊断进入模型/工具错误文本（用户可见）。`ToolExecutor::pass_gate` / `pass_gate_registryless` 再解析一次门禁作纵深防御（无确认总线时同样 fail-closed）。`hooks_maybe_enabled_for_event`（`agent/hooks.rs`）保持原来的 fail-open 短路优化（`unwrap_or(true)`）；坏配置经它继续进入真实执行路径后由门禁拦截，没有通过翻转该 helper 的错误语义实现。

**显式 deny 优先级**：策略引擎的显式 `deny` 在 `pass_gate*` 中先于 hook 的 `allow`/`ask` 与 bypass 返回；managed hook 的 `allow` 不能放行命中显式 deny 的工具。`permissions.deny`（settings 显式 deny）在 `BypassPermissions` 下仍先于 bypass 生效（由既有策略引擎保证，本轮未改动其顺序）；坏配置场景下工具同样被阻止。

**源码落点**：`src/core/hooks/policy.rs`（门禁解析、优先级与诊断）、`src/core/hooks/settings_hooks.rs`（managed 文件与来源标记）、`src/core/hooks/store.rs`（`list_hooks` 门控、`source_kind` 不落盘）、`src/core/hooks/runner.rs::run_with_owner`（执行前统一过滤，覆盖显式传入的定义级 hook）、`src/agent/hooks.rs`（PreToolUse 诊断透传）、`src/agent/tool_executor.rs`（门禁纵深防御与显式 deny 优先）。

**真实入口回归**：`HooksGateFixture` 用临时 global 目录（`STAR_CONFIG_DIR`）、临时项目 `.star/`、临时 managed 文件（`STAR_HOOKS_MANAGED_SETTINGS_FILE`）和项目 `.star/extensions` 下的 plugin 清单隔离环境；每个用例只写自己的临时目录，不读/改真实用户配置。真实路径为 `run_pre_tool_hooks_scoped` + `run_defined_pre_tool_hooks_scoped`（从磁盘加载 settings/plugin/managed hook 并执行真实 hook 进程）→ 把 hook 决定写入会话账本 → `ToolExecutor::execute` 消费决定并执行 `CountingTool`；hook 用无害 marker 文件与 JSON 输出验收。

**验证（Windows 原生，所有命令带 `--locked --offline`，测试进程 `STAR_CONFIG_DIR` 指向临时空目录）**：

| 实际命令 | 结果 / 退出码 |
| --- | --- |
| `cargo test --lib pretooluse_gate -- --test-threads=1` | **6 passed / 0 failed / 0 ignored / 3549 filtered out，exit 0**；覆盖默认无门禁（global/project/managed/plugin 全跑）、global/project 优先级与非 managed disable-all、managed-only vs plugin/project、managed disable-all、坏 JSON/非法类型/不可读 managed fail-closed 与诊断、显式 deny 高于 managed hook allow 与 bypass |
| `cargo test --lib hook_runner_gates_definition_hooks -- --test-threads=1` | **1 passed / 0 failed / 0 ignored / 3554 filtered out，exit 0**；定义级 hook 无门禁时运行，managed-only / disable-all 下由 runner 过滤，坏配置下 runner 返回 fail-closed 诊断 |
| `cargo test --lib hook_pretool -- --test-threads=1` | **4 passed / 0 failed，exit 0**（既有 PreToolUse 决定回归） |
| `cargo test --lib hook_allow_cannot_bypass_policy_deny_or_plan -- --test-threads=1` | **1 passed / 0 failed，exit 0** |
| `cargo test --lib "commands::hooks::" -- --test-threads=1` | **9 passed / 0 failed，exit 0** |
| `cargo test --lib "core::hooks::policy::" -- --test-threads=1` | **2 passed / 0 failed，exit 0** |
| `cargo test --lib "core::i18n::" -- --test-threads=1` | **4 passed / 0 failed，exit 0**（词典未被本次改动破坏） |
| `cargo test --lib custom_agent_fields_and_hooks_are_parsed_without_shell_execution -- --test-threads=1` | **1 passed / 0 failed，exit 0** |
| `cargo test --lib "core::hooks::" -- --test-threads=1` | **19 passed / 1 failed / 0 ignored，exit 101**：`core::hooks::runner::tests::invalid_rewrite_never_authorizes_original_arguments`。该既有测试依赖 i18n 已被其他测试初始化（断言的英文 `updatedInput` 来自词典）；单独过滤 `core::hooks::` 时 `t1` 返回 key `hook.invalid_updated_input`，与本轮改动无关（`parse_hook_output` 与词典均未改） |
| `cargo check --lib --tests --locked --offline` | **exit 0** |
| `cargo clippy --lib --tests --locked --offline -- -D clippy::await_holding_lock -D clippy::await_holding_refcell_ref` | **exit 0**（仅既有 advisory warnings，新代码无新增） |
| `cargo fmt --all -- --check` | **exit 1**，仅既有 `src/agent/agent_tool_process.rs:1412` 排版差异；本次改动的 Hooks 文件 `rustfmt --edition 2021` 通过 |

**未验证边界**：仅跑 Windows 原生定向测试；未跑 Linux/macOS、完整 lib 套件、全 workspace/all-targets 或 doctest，历史全量中的快照与 Unix-only 失败不在本轮范围。managed 文件仅支持显式 `STAR_HOOKS_MANAGED_SETTINGS_FILE`，未接系统级默认路径 / MDM / 热重载；`/hooks` UI 展示门禁状态、handler `if`、9 个未注册事件、settings 文件监听均未实现。测试验证 hook 进程、marker 与 JSON 决策以及工具门禁，不证明真实终端渲染。

**HEAD / 分支 / 工作区**：`sc-dev-m`，HEAD `e96fb7b499586f5c3c299394d024b66aa1ac6a3e`；未切换分支、未新建 worktree、未提交/推送/合并。工作区保留任务开始前已有的未提交改动（`docs/04`、`docs/06`、`src/ui/components/highlight/quick_open.rs`、`src/ui/events/modal_input.rs`、`src/agent/skills/loader.rs` 中的 `source_kind` 字段等）；Hooks 门禁改动与其并列未提交。
