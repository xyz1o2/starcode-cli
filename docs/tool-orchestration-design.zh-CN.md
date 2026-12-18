# 工具编排、上下文隔离与子代理范围控制

状态：第一单元通用工具桥已接线并通过专项回归，整体验收仍有未闭合项；第二、第三单元未实施。2026-11-30。

架构基线：[claude-code-alignment.md](claude-code-alignment.md)。本文维护本功能的行为契约、实现落点与验证要求，不替代仓库架构基线。

## 1. 目标

减少确定性工具步骤之间的模型往返，让中间数据留在执行环境，只将显式选定的结果返回模型；同时让子代理任务有明确边界与终点。

定义披露、执行调度、结果披露是三个独立问题。异步运行不自动节省上下文；减少主模型回传也不等于减少子代理内部的模型轮次。

## 2. 现状与迁移评估

### 2.1 来源与术语

- 官方 [MCP client runtimes](https://code.claude.com/docs/en/mcp#mcp-client-runtimes) 区分 SDK 2.0、客户端运行时 v2 与日期格式的协议 revision，不能把它们和工具编排统称为“MCP 2.0 协议”。
- 官方 [Tool Search](https://code.claude.com/docs/en/mcp#scale-with-mcp-tool-search) 解决定义按需披露，不自动隔离中间结果。
- 官方 [Code execution with MCP](https://www.anthropic.com/engineering/code-execution-with-mcp) 说明用代码组织调用、过滤中间数据、只返回显式输出的方式；文章没有定义名为 MCP 2.0 的正式协议版本。
- `.claude/claude-code-main` 的包名是 `claude-code-best`，它是第三方改造副本，不作为官方实现事实的证据。

本轮保持 provider-neutral，不移入厂商专有运行时、默认模型、遥测或内部 feature flag；不改变权限配置、项目指令加载规则或已安装 binary。

### 2.2 StarCode 已有能力

| 能力 | 实际落点 | 结论 |
|---|---|---|
| 子代理轮数兜底 | `src/agent/subagent/runner.rs` 的 `DEFAULT_SUBAGENT_MAX_ROUNDS` 与 `run_with_progress` | 默认 50 轮并已写入子配置；不是无上限，也不是任务范围的充分保证 |
| Explorer 工具隔离 | 同文件 `EXPLORER_READONLY_TOOLS` 与 `apply_request_tool_limits` | 复用现有只读白名单，不为模仿参考实现而开放 Bash |
| 动态代码编排 | `src/core/tools/workflow_runtime.cjs` | 已支持 await、parallel、pipeline 和普通 `tool()`；普通工具仍受独立权限与调度边界约束 |
| 动态工具执行入口 | `src/core/tools/workflow_dynamic.rs` | 普通 `tool()` 与 `agent()` 均通过固定本次运行的 ToolRegistry 和 ToolExecutor；普通工具按注册实现的只读声明调度 |
| 动态结果隔离 | 同文件最终 ToolResult 构造 | 模型收到 result、状态、journal 路径，不自动注入全部中间结果 |
| 工具按需披露 | `src/core/tools/tool_search.rs`、`src/agent/tool_routing/helpers.rs` | 已有 schema 搜索与短名单；发现记录按用户消息冻结，不是严格的发现即 API 激活 |
| 旧工作流 | `src/core/tools/workflow.rs` 的 .sh/JSON 分支 | 仍是 shell 执行，不能声称逐步骤都经过 ToolExecutor，或已有动态路径的结果隔离 |

ToolSearch 源码说明，执行器目前不以短名单作为工具可执行权限边界。因此“未加入当前 API tools 数组”不等于“执行器禁止调用”；但不同 provider 是否接受未声明的直接调用是另一层约束，必须分别验证。

### 2.3 参考副本的可取与不可取

| 参考单元 | 已确认行为 | 处理建议 |
|---|---|---|
| `packages/builtin-tools/src/tools/AgentTool/built-in/exploreAgent.ts` | 快速只读搜索、thoroughness、禁止再次委派、omitClaudeMd | 参考任务契约；不复制默认模型，也不改变现有指令加载安全边界 |
| `packages/builtin-tools/src/tools/AgentTool/prompt.ts` | 已知文件、单符号、两三个文件查找不启动代理，明确问题与预期输出 | 在 StarCode 提示中适配，不需要 FFI 或算法移植 |
| `packages/builtin-tools/src/tools/ExecuteTool/ExecuteTool.ts` | 目标定位、发现/启用检查、schema 校验、权限检查、分发与包装 | 参考行为顺序，复用 Rust ToolExecutor，不直搬 TS 回调运行时 |
| `src/services/api/claude.ts` | 自建搜索启用时 deferred 定义不进入 API tools 数组，通过 ExecuteExtraTool 调用 | 参考稳定入口；不移植整个 API 层，不视作官方标准实现 |
| `src/services/searchExtraTools/toolIndex.ts` | 名称拆分、字段加权 TF-IDF、CJK 匹配约束、排序 | 可独立录制的算法候选；非编排功能前置条件，Rust 已有名称分词和检索，避免重复实现 |
| `packages/builtin-tools/src/tools/REPLTool/REPLTool.ts` | call 仅返回内部运行时不可用的错误 | 阻塞：实际引擎不在副本中，移植占位实现不能获得工具编排能力 |

参考 ExecuteTool 依赖 TS Tool/ToolUseContext、Zod、消息构造与权限回调，不是一个可直接跨语言桥接的纯函数。REPL 的文本说明还表示汇集工具结果，不能据其宣称已实现“只回最终选定结果”。本地未发现根 LICENSE 文件；复制源代码前还需核对授权来源与署名要求，当前仅参考行为契约。

## 3. 实现契约

### 3.1 第一单元：普通工具的动态编排桥

第一单元已扩展现有 WorkflowTool，复用既有 Node 运行时；以下 API 已在 JavaScript 动态路径支持（具体参数仍须使用 ToolSearch 返回的真实 schema）：

```javascript
export const meta = { name: 'collect-evidence', description: 'Collect bounded evidence' };
const matches = await tool('Grep', { pattern: 'target_symbol', path: 'src/target', output_mode: 'files_with_matches' }, { label: 'locate' });
// 具体参数须使用 ToolSearch 返回的真实 schema；此处只展示调度形状。
return { evidence: matches };
```

- 保留 agent、parallel、pipeline 和旧脚本兼容性；新增通用调用桥 tool(name, params, opts)。仅接受注册表中的准确工具名，不新增 snake_case 别名。
- 不隐式创建 Agent。脚本内确定性的过滤、映射、分支不额外请求模型。
- 每次实际调用都构造真实目标 StarToolCall，并由 ToolExecutor 执行；不直接调用 invocation.execute，不复制权限引擎。
- 明确继承调用者身份、递归深度、允许工具集、父 client、必要上下文、message bus 和取消令牌；避免脚本获得比调用者更大的能力。
- 对嵌套 WorkflowTool、Agent 及交互工具单独定义可调用性，默认不允许通用入口递归启动编排；现有 agent 接口继续走其原有约束。
- 参数验证、显式 deny/ask、用户拒绝和取消必须保持原语义，不能把外层脚本审批当作内部工具的一揽子授权。
- 有依赖步骤使用 await；独立调用通过限并发队列执行。不可仅因 Promise.all 就宣称写操作并行安全；第一版对有副作用和未知类别工具保守串行。
- 直接由动态桥创建的 ToolExecutor 使用独立有效执行预算，用户确认等待不计入该预算；普通工具仍使用既有执行 watchdog。该暂停边界目前不向 Agent 子代理内部的 ToolExecutor 传播，不能扩大表述为覆盖整个嵌套 Agent 调用。
- 后台请求必须持有可追踪生命周期。取消后停止新派发，并取消、等待已派发任务；失败状态不能标为成功。

### 3.2 重放与副作用

现有工作流有 journal/resume。通用工具不能无条件继承 Agent 的缓存重放规则：

- 指纹至少包含目标工具名、参数、标签、输入及影响行为的上下文；插件或注册实现变化时不能误命中。
- 新版 journal 结构明确区分 Agent 与普通工具，旧 journal 可读或明确报告不兼容。
- 第一版普通工具不复用历史执行结果；仅保留现有 Agent 重放。之后单独定义只读工具缓存的时效与失效规则。
- 写文件、发送消息等副作用不能因 resume 再执行而无提示重复，也不能伪装为本次已执行。若恢复流程将触及这类已完成步骤，应停止并说明需要重新运行或确认，不自动重放整个脚本。
- 未执行的 journal 命中不是新调用，不伪造执行事件或宣称已重新验证权限。

### 3.3 结果与上下文

- 中间结果通过宿主协议返回脚本，不加入父会话 messages。进度通过 UI/event 通道展示，不默认为模型文本。
- 最终模型结果仅包含脚本选定的 return、状态与产物引用；脚本自行 return 全部原文仍会占用上下文，不作虚假的零成本保证。
- 对最终输出及中间协议消息设置独立字节上限。超限返回显式截断标记、原始大小与可读取引用，不静默丢尾部。
- journal/产物保存在 Storage 解析的项目工作流路径，不引入硬编码全局路径。不得记录 model credentials；工具返回的敏感内容也不能因“只是 journal”而视作安全。
- 工作流错误只返回必要诊断与对应步骤，不把全部已成功输出拼接回父模型。
- Node VM 不是安全沙箱。第一版不新增任意模块导入、网络或 shell 权限；执行任意脚本仍受既有审批边界约束，不把结果隔离称为安全隔离。

### 3.4 第二单元：子代理范围与收敛

委派前至少说明问题、已知证据、调查路径、排除范围、预期交付和停止条件。已知文件、单个符号和少数文件直接使用工具。

推荐任务形状：只检查指定模块生产路径，找最多三项具有具体触发条件的问题，排除测试与其他模块；证据足够或预算用尽即返回，未确认项明确标注，不自行扩成全库审计。

先收紧 tool-description-runagent.md 与 system-prompt-task-agent-usage.md。之后对 quick/medium/very thorough 的轮数、工具次数、结果量配置制定边界；不简单将所有任务改成一个更小的硬轮数，也不改默认模型。预算临近应提示收尾，预算耗尽应回传已有证据和未完成项。已有 max_rounds 保持可用，其精确终止语义需由测试锁定。

### 3.5 第三单元：发现与调用闭环

当前短名单冻结用于缓存稳定，不等于所有 provider 都接受调用未声明工具。后续对比两种路径后再选型：

1. provider 原生延迟 schema / reference（仅适用支持该能力的 provider）。
2. 稳定的通用执行入口，显式定位、验证并调用已发现目标（provider-neutral）。

本轮优先完成脚本内部的通用调用桥，不顺手重写主模型工具路由或改变注册名。发现状态必须考虑会话隔离，不能把进程级集合直接当作授权凭据。

## 4. rust-anything 的适用范围与顺序

目标是为现有 Rust 应用补功能，不是把 TS 应用整体改写成 Rust。因此不执行 whole-app、app front-door、enable，也不在参考副本中插入生产桥或替换调用方。

| 顺序 | 单元 | 方式 | 原因 |
|---|---|---|---|
| 1 | Workflow 通用工具桥、结果隔离、取消与权限接线 | 原生 Rust 集成，参考 ExecuteTool 行为；不宣称 rust-anything 等价移植 | 依赖宿主状态，StarCode 已有更合适的 ToolExecutor |
| 2 | Explore 委派边界与收敛 | 提示和 Rust 运行时适配 | 文本规则不是 FFI 迁移单元；默认模型/内部指令加载策略不照搬 |
| 3，可选 | parseToolName 及后续纯检索算法 | rust-anything 逐单元 characterize/port/diff/gate | 有纯输入输出可录制；但 Rust 已有相近分词，必须先证明功能缺口，不能仅为使用工具而重写 |
| 保留 | 参考 React/TUI、编辑器、provider API、权限回调运行时 | 留在参考副本，不迁移 | 与目标架构不匹配且已有 Rust 实现 |
| 阻塞 | REPL 内部执行引擎 | 不移植 | 副本只有 stub，缺少可录制的目标行为 |

对真正采用 rust-anything 的算法单元，必须遵循：读取 rules → analyze 风险 → 用户确认首单元 → bridge → record 原始行为和真实输入 → 仅实现 port.rs → build → diff → bench → gate。测试不能替代 diff/gate；没有 gate 结果不能称迁移完成。UTF-16、Unicode 正则、稳定排序、错误形状及依赖边界均需单独检查。不应将自动分析器的“portable”标签直接理解为已适配 StarCode。

分析器若把整条工具 runtime 聚成一个单元，不照单迁移；先划清纯函数和宿主回调边界。未知或无对应 crate 的依赖保留为阻塞项，不静默手写替代库。

## 5. 验收要求

第一单元最低回归覆盖：

- 只使用假工具或临时 fixture，不调用真实收费 provider、外部发送工具、真实用户文件或凭据。
- 两次有依赖的普通工具 await 顺序正确；独立只读工具限并发且保留结果配对；写操作不发生未经定义的并发。
- 未知工具、非法参数、受限工具、显式 deny、ask 后拒绝都不会进入目标执行体；确认期间不被执行 watchdog 中止。
- 中间结果中的唯一标记不出现在最终 llm_content；只有显式选中的 return 出现。脚本失败、输出超限同样不泄漏全部中间结果。
- 调用时确认身份、允许集与权限门继承正确；取消不留下运行的目标任务。
- resume 不重复副作用、不把旧缓存当作新执行；现有 Agent workflow 的重放与失败恢复行为不回退。
- 旧 .sh/JSON 工作流继续按原契约执行，不混称它们已经有新路径的安全属性。
- i18n 用户文案维护双语词典；注释中文；schema 与真实注册名一致；新实现必须有 bootstrap/call-site 证明。

检查命令按实际改动运行并报告，lib 测试始终单线程：

```bash
STAR_LOG_ENABLED=0 cargo test --lib workflow -- --test-threads=1
STAR_LOG_ENABLED=0 cargo test --lib tool_search -- --test-threads=1
cargo check --workspace --all-targets --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
```

跨模块接线完成后再执行相关权限与 i18n 测试，以及仓库要求的完整 gate。静态调查不等于运行验证，不声称未执行的 TUI、测试、迁移 gate 或性能收益。

## 6. 当前实施状态

### 第一单元：已实现，整体验收未完成

- JavaScript 动态 Workflow 已接入普通 `tool(name, params, {label})`，严格按注册名和 schema 校验，并通过 ToolExecutor、调用方权限门和继承的工具 scope 执行；`WorkflowTool` 已在 agent runtime bootstrap 注册。
- 只读并发、写/未知互斥、取消后等待清理、结果隔离与大小限制、私有 artifact、普通调用不缓存、潜在副作用阻止 resume 均有 `workflow_tool_tests.rs` fixture 覆盖。只读性取自实现声明，不以展示用 Kind 推断。
- 确认等待预算只接入动态 Workflow 创建的直接 ToolExecutor；Agent 子代理内部的审批等待尚未纳入该预算，不能声称嵌套 Agent 全程暂停预算。Node VM 不是安全沙箱，Node 进程的宿主环境继承也尚未被此项工作收紧。
- 验证记录（2026-11-30）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、`cargo test --lib workflow -- --test-threads=1`（49 passed）、`cargo test --workspace --doc`（0 passed、3 ignored）、`cargo clippy --workspace --all-targets`、`cargo build --release --locked` 均退出成功；clippy 输出警告。
- 完整串行 lib 测试本次为 2769 passed、30 failed、7 ignored。失败集中在 `/tmp` 权限、提示词参考标识符/紧凑长度、MCP 重定向错误断言和一个 UI 输入断言；使用独立 `TMPDIR` 后，self-tuning 15 项及 self-config 11 项通过。其余失败未在本轮逐项复跑，故完整 lib gate 仍未通过。
- 以上原生 Rust 集成不是 rust-anything 等价移植或 gate 结果；未执行 rust-anything gate、性能基准或真实 TUI 交互验证。

### 后续单元

- 第二单元“子代理范围与收敛”未完成；第三单元“发现与调用闭环”未完成。第一单元完成不表示这两项已实施。
- 已确认参考 REPL 为占位实现，通用调用与权限链应复用 Rust 现有基础。
- rust-anything 的参考仓库规则查询返回空规则。整库 analyze 因连续 1829 秒没有响应或进度被中止，未产出 start_here、依赖 fit 或风险评估；本文的迁移建议来自源码核对，不是分析器结论。
- 已执行 rust-anything doctor：Cargo、Node、MCP 服务握手及 skill 版本检查通过，必需环境就绪；这些结果不能定位或修复本次 analyze 停滞。未安装的其他语言运行时与 wasm 等为可选项，不为本次 TS/Rust 目标盲目安装。未修改超时配置，也未重试整库分析；若继续自动分析，先限定候选单元与依赖范围。
- 尚未执行 bridge、record、build、diff、bench、shadow、gate 或 enable。
- 按 rust-anything 的迁移流程，实际移植前需确认计划与第一个单元；推荐第一单元为原生 Workflow 通用工具桥，不为了套用迁移流程引入无用 FFI。
