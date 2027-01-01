# 第 4 章 工具编排与子代理委派

> 状态：2026-12-19 复核。工具编排第一单元已接线并有专项回归，整体验收仍有未闭合项；第二、第三单元未实施。委派规范按当前实现与测试约定维护。
> 未完成项与验收要求见 4.1 的实施状态与第 10 章；唯一架构基线见第 9 章。

## 4.1 工具编排、上下文隔离与子代理范围控制

状态：第一单元通用工具桥已接线并通过专项回归，整体验收仍有未闭合项；第二、第三单元未实施。2026-11-30。

架构基线：[兼容基线](09-compatibility-baseline.md)。本文维护本功能的行为契约、实现落点与验证要求，不替代仓库架构基线。

### 1. 目标

减少确定性工具步骤之间的模型往返，让中间数据留在执行环境，只将显式选定的结果返回模型；同时让子代理任务有明确边界与终点。

定义披露、执行调度、结果披露是三个独立问题。异步运行不自动节省上下文；减少主模型回传也不等于减少子代理内部的模型轮次。

### 2. 现状与迁移评估

#### 2.1 来源与术语

- 官方 [MCP client runtimes](https://code.claude.com/docs/en/mcp#mcp-client-runtimes) 区分 SDK 2.0、客户端运行时 v2 与日期格式的协议 revision，不能把它们和工具编排统称为“MCP 2.0 协议”。
- 官方 [Tool Search](https://code.claude.com/docs/en/mcp#scale-with-mcp-tool-search) 解决定义按需披露，不自动隔离中间结果。
- 官方 [Code execution with MCP](https://www.anthropic.com/engineering/code-execution-with-mcp) 说明用代码组织调用、过滤中间数据、只返回显式输出的方式；文章没有定义名为 MCP 2.0 的正式协议版本。
- `.claude/claude-code-main` 的包名是 `claude-code-best`，它是第三方改造副本，不作为官方实现事实的证据。

本轮保持 provider-neutral，不移入厂商专有运行时、默认模型、遥测或内部 feature flag；不改变权限配置、项目指令加载规则或已安装 binary。

#### 2.2 StarCode 已有能力

| 能力 | 实际落点 | 结论 |
|---|---|---|
| 子代理轮数兜底 | `src/agent/subagent/runner.rs` 的 `DEFAULT_SUBAGENT_MAX_ROUNDS` 与 `default_max_rounds_for` | 非 Explorer 默认 50 轮；Explorer 按 `search_breadth` 档位取 10/24/32 轮并已写入子配置；不是无上限，也不是任务范围的充分保证 |
| Explorer 工具隔离 | 同文件 `run_inner` 内的 `EXPLORER_READONLY_TOOLS` 白名单（`runner.rs` 约 1417-1428 行），不是 `apply_request_tool_limits` | 复用现有只读白名单，不为模仿参考实现而开放 Bash |
| 动态代码编排 | `src/core/tools/workflow_runtime.cjs` | 已支持 await、parallel、pipeline 和普通 `tool()`；普通工具仍受独立权限与调度边界约束 |
| 动态工具执行入口 | `src/core/tools/workflow_dynamic.rs` | 普通 `tool()` 与 `agent()` 均通过固定本次运行的 ToolRegistry 和 ToolExecutor；普通工具按注册实现的只读声明调度 |
| 动态结果隔离 | 同文件最终 ToolResult 构造 | 模型收到 result、状态、journal 路径，不自动注入全部中间结果 |
| 工具按需披露 | `src/core/tools/tool_search.rs`、`src/agent/tool_routing/helpers.rs` | 已有 schema 搜索与短名单；发现记录按用户消息冻结，不是严格的发现即 API 激活 |
| 旧工作流 | `src/core/tools/workflow.rs` 的 .sh/JSON 分支 | 仍是 shell 执行，不能声称逐步骤都经过 ToolExecutor，或已有动态路径的结果隔离 |

ToolSearch 源码说明，执行器目前不以短名单作为工具可执行权限边界。因此“未加入当前 API tools 数组”不等于“执行器禁止调用”；但不同 provider 是否接受未声明的直接调用是另一层约束，必须分别验证。

#### 2.3 参考副本的可取与不可取

下表路径均相对本地参考副本 `.claude/claude-code-main/`。

| 参考单元 | 已确认行为 | 处理建议 |
|---|---|---|
| `packages/builtin-tools/src/tools/AgentTool/built-in/exploreAgent.ts` | 快速只读搜索、thoroughness、禁止再次委派、omitClaudeMd | 参考任务契约；不复制默认模型，也不改变现有指令加载安全边界 |
| `packages/builtin-tools/src/tools/AgentTool/prompt.ts` | 已知文件、单符号、两三个文件查找不启动代理，明确问题与预期输出 | 在 StarCode 提示中适配，不需要 FFI 或算法移植 |
| `packages/builtin-tools/src/tools/ExecuteTool/ExecuteTool.ts` | 目标定位、发现/启用检查、schema 校验、权限检查、分发与包装 | 参考行为顺序，复用 Rust ToolExecutor，不直搬 TS 回调运行时 |
| `src/services/api/claude.ts` | 自建搜索启用时 deferred 定义不进入 API tools 数组，通过 ExecuteExtraTool 调用 | 参考稳定入口；不移植整个 API 层，不视作官方标准实现 |
| `src/services/searchExtraTools/toolIndex.ts` | 名称拆分、字段加权 TF-IDF、CJK 匹配约束、排序 | 可独立录制的算法候选；非编排功能前置条件，Rust 已有名称分词和检索，避免重复实现 |
| `packages/builtin-tools/src/tools/REPLTool/REPLTool.ts` | call 仅返回内部运行时不可用的错误 | 阻塞：实际引擎不在副本中，移植占位实现不能获得工具编排能力 |

参考 ExecuteTool 依赖 TS Tool/ToolUseContext、Zod、消息构造与权限回调，不是一个可直接跨语言桥接的纯函数。REPL 的文本说明还表示汇集工具结果，不能据其宣称已实现“只回最终选定结果”。本地未发现根 LICENSE 文件；复制源代码前还需核对授权来源与署名要求，当前仅参考行为契约。

### 3. 实现契约

#### 3.1 第一单元：普通工具的动态编排桥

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

#### 3.2 重放与副作用

现有工作流有 journal/resume。通用工具不能无条件继承 Agent 的缓存重放规则：

- 指纹至少包含目标工具名、参数、标签、输入及影响行为的上下文；插件或注册实现变化时不能误命中。
- 新版 journal 结构明确区分 Agent 与普通工具，旧 journal 可读或明确报告不兼容。
- 第一版普通工具不复用历史执行结果；仅保留现有 Agent 重放。之后单独定义只读工具缓存的时效与失效规则。
- 写文件、发送消息等副作用不能因 resume 再执行而无提示重复，也不能伪装为本次已执行。若恢复流程将触及这类已完成步骤，应停止并说明需要重新运行或确认，不自动重放整个脚本。
- 未执行的 journal 命中不是新调用，不伪造执行事件或宣称已重新验证权限。

#### 3.3 结果与上下文

- 中间结果通过宿主协议返回脚本，不加入父会话 messages。进度通过 UI/event 通道展示，不默认为模型文本。
- 最终模型结果仅包含脚本选定的 return、状态与产物引用；脚本自行 return 全部原文仍会占用上下文，不作虚假的零成本保证。
- 对最终输出及中间协议消息设置独立字节上限。超限返回显式截断标记、原始大小与可读取引用，不静默丢尾部。
- journal/产物保存在 Storage 解析的项目工作流路径，不引入硬编码全局路径。不得记录 model credentials；工具返回的敏感内容也不能因“只是 journal”而视作安全。
- 工作流错误只返回必要诊断与对应步骤，不把全部已成功输出拼接回父模型。
- Node VM 不是安全沙箱。第一版不新增任意模块导入、网络或 shell 权限；执行任意脚本仍受既有审批边界约束，不把结果隔离称为安全隔离。

#### 3.4 第二单元：子代理范围与收敛

委派前至少说明问题、已知证据、调查路径、排除范围、预期交付和停止条件。已知文件、单个符号和少数文件直接使用工具。

推荐任务形状：只检查指定模块生产路径，找最多三项具有具体触发条件的问题，排除测试与其他模块；证据足够或预算用尽即返回，未确认项明确标注，不自行扩成全库审计。

先收紧 tool-description-runagent.md 与 system-prompt-task-agent-usage.md。之后对 quick/medium/very thorough 的轮数、工具次数、结果量配置制定边界；不简单将所有任务改成一个更小的硬轮数，也不改默认模型。预算临近应提示收尾，预算耗尽应回传已有证据和未完成项。已有 max_rounds 保持可用，其精确终止语义需由测试锁定。

#### 3.5 第三单元：发现与调用闭环

当前短名单冻结用于缓存稳定，不等于所有 provider 都接受调用未声明工具。后续对比两种路径后再选型：

1. provider 原生延迟 schema / reference（仅适用支持该能力的 provider）。
2. 稳定的通用执行入口，显式定位、验证并调用已发现目标（provider-neutral）。

本轮优先完成脚本内部的通用调用桥，不顺手重写主模型工具路由或改变注册名。发现状态必须考虑会话隔离，不能把进程级集合直接当作授权凭据。

### 4. rust-anything 的适用范围与顺序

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

### 5. 验收要求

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

### 6. 当前实施状态

#### 第一单元：已实现，整体验收未完成

- JavaScript 动态 Workflow 已接入普通 `tool(name, params, {label})`，严格按注册名和 schema 校验，并通过 ToolExecutor、调用方权限门和继承的工具 scope 执行；`WorkflowTool` 已在 agent runtime bootstrap 注册。
- 只读并发、写/未知互斥、取消后等待清理、结果隔离与大小限制、私有 artifact、普通调用不缓存、潜在副作用阻止 resume 均有 `workflow_tool_tests.rs` fixture 覆盖。只读性取自实现声明，不以展示用 Kind 推断。
- 确认等待预算只接入动态 Workflow 创建的直接 ToolExecutor；Agent 子代理内部的审批等待尚未纳入该预算，不能声称嵌套 Agent 全程暂停预算。Node VM 不是安全沙箱，Node 进程的宿主环境继承也尚未被此项工作收紧。
- 验证记录（2026-11-30）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、`cargo test --lib workflow -- --test-threads=1`（49 passed）、`cargo test --workspace --doc`（0 passed、3 ignored）、`cargo clippy --workspace --all-targets`、`cargo build --release --locked` 均退出成功；clippy 输出警告。
- 完整串行 lib 测试本次为 2769 passed、30 failed、7 ignored。失败集中在 `/tmp` 权限、提示词参考标识符/紧凑长度、MCP 重定向错误断言和一个 UI 输入断言；使用独立 `TMPDIR` 后，self-tuning 15 项及 self-config 11 项通过。其余失败未在本轮逐项复跑，故完整 lib gate 仍未通过。
- 以上原生 Rust 集成不是 rust-anything 等价移植或 gate 结果；未执行 rust-anything gate、性能基准或真实 TUI 交互验证。

#### 后续单元

- 第二单元“子代理范围与收敛”未完成；第三单元“发现与调用闭环”未完成。第一单元完成不表示这两项已实施。
- 已确认参考 REPL 为占位实现，通用调用与权限链应复用 Rust 现有基础。
- rust-anything 的参考仓库规则查询返回空规则。整库 analyze 因连续 1829 秒没有响应或进度被中止，未产出 start_here、依赖 fit 或风险评估；本文的迁移建议来自源码核对，不是分析器结论。
- 已执行 rust-anything doctor：Cargo、Node、MCP 服务握手及 skill 版本检查通过，必需环境就绪；这些结果不能定位或修复本次 analyze 停滞。未安装的其他语言运行时与 wasm 等为可选项，不为本次 TS/Rust 目标盲目安装。未修改超时配置，也未重试整库分析；若继续自动分析，先限定候选单元与依赖范围。
- 尚未执行 bridge、record、build、diff、bench、shadow、gate 或 enable。
- 按 rust-anything 的迁移流程，实际移植前需确认计划与第一个单元；推荐第一单元为原生 Workflow 通用工具桥，不为了套用迁移流程引入无用 FFI。

## 4.2 子代理委派：范围、收敛与证据交接

本文约束 StarCode 主代理向子代理派单的方式，以及预算不足时的交接。目标是让子任务可回答、可验收，减少无限扩围和重复搜索；不保证仅靠提示词消除所有模型或工具错误。

### 1. 每次只委派一个可验证的问题

派单至少包含以下内容，写在 `prompt` 或 `scope` 中均可，不要求固定标题：

| 项目 | 要说明的内容 |
| --- | --- |
| 核心问题 | 本次需要回答的一个问题，而不是“权限与取消链路”这样的主题集合 |
| 起点与背景 | 文件、符号或明确的搜索关系；已核实事实、前次尝试和排除项放 `context` |
| 范围与权限 | 包含的关系、排除的独立主题、是否可编辑；范围说明不授予权限 |
| 验收与停止 | 回答到什么程度即可返回；没有发现缺陷也可以交付 |
| 交付 | 已验证事实及 `file:line`、未验证候选、阻塞项和未完成工作 |

普通子代理不继承主会话。不要让任务依赖“上面提到的内容”，也不要重复派发主代理自己正在调查的同一问题。默认自己完成小任务，通常最多同时运行两个子代理；按独立交付物拆分，不按每个文件或搜索词拆分。

每批启动前，简短说明**本轮准确新增几个、每个回答什么并交付什么、主代理做什么独立工作或为何需要等待**。选择数量时计入已有运行任务；两个是通常上限，不是必须填满的配额，也不为未知后续工作预报固定总数。文件范围不能替代行动目标。派单明确要求：问题回答完或遇到阻塞后交接并结束本轮；后续只执行主代理明确追加的具体任务，不自行继续探索或常驻等待。

**约束的是问题，而不是机械的文件数量。** 可读取证明当前关系所必需的直接依赖；如果需要打开另一条独立调查链，先交回缺失证据与建议扩围，由主代理决定是否继续。`scope` 是模型任务指引，不是文件系统沙箱；不通过字符串关键词猜测任务是否合格，也不把它新增为必填字段，以兼容 prompt 内已完整描述边界的调用。

### 2. 类型与任务匹配

- `explorer`：只读定位代码、追踪构造/注册/调用关系，返回现有行为的证据和未闭合链接；不承担开放式缺陷/安全审计或完整漏洞证明。
- `code_reviewer`：针对明确变更或具体关系做正确性审查，结论必须有触发条件与证据；不得以“必须发现问题”为验收条件。
- `analyzer`：回答聚焦的分析问题。
- `editor` / `general_purpose`：按实际能力处理有边界的修改或多步骤工作；并非所有子代理都只读。

Explore 收到过宽的审查请求时，交回相关入口与待验证问题，不自行完成全仓审计。主代理需要从定位切换到审查时，新建 reviewer 并交接已有证据；`resume` 只能延续原有类型，不能用它改变类型。

### 3. 示例：把主题变成问题

不合格的派单：

> 审查权限与取消运行链路，寻找所有漏洞。

合格的派单示例（具体路径和行为需由主代理先核实）：

```text
目标：只核实 shell 沙箱失败后的重试是否遵守适用的权限决策。
起点：已定位的执行器重试分支与 shell 重试判断函数。
范围：该分支的直接调用与权限决策来源，允许必要的直接依赖。
排除：取消、UI 确认展示、权限持久化和其他工具；不修改代码。
验收：给出重试调用链与权限检查位置；若有缺陷，给出触发条件。
交付：已验证事实(file:line)、未验证候选、阻塞项、未完成工作。
停止：当前关系已证明或遇到阻塞即交接并结束本轮；需要独立调查时交回缺口与扩围理由。
续派：不自行扩展或等待；同领域追问由主代理运行中发具体消息，结束后用 resume 续派。
```

不知道入口时，先派一个定位任务，而不是把“从找入口到证明所有漏洞”全部交给 Explore。

“追踪请求执行主链路”“核实工具注册权限边界”若只是 UI 短标题，不能据此判断完整派单是否合格；但不能把它们单独作为任务正文。正文必须限定一个具体关系及停止位置，例如：只核实 `enqueue_user_message` 发出的 `SendMessage` 由哪个 handler 接收，返回发送点与接收点的 `file:line`，到该 handler 为止，不继续进入 provider、取消或工具执行。

Explore 开始搜索前先确认具体问题、起点线索和停止条件；缺失时交回范围缺口与更窄问题，不自行补成端到端调查。只缺入口时，定位入口后交回。大文件先定向搜索符号，再按 `offset` / `limit` 读取相关定义与调用点；除输出被截断或有明确证据缺口外，不先全文读取再重复读取重叠范围。

#### 连续派令与上下文复用

- **运行中**：用 `SendMessage` 追加一个具体问题、验收与停止条件，后续 turn 才能接收，不保证立即抢占，也不增加预算。向已关闭的本地代理投递失败时，不反复发送，改走结束后的续派。
- **已结束**：成功交付后仍有相关追问，或未完成但值得补证据时，优先 `Agent(resume=最近一次已结束任务ID, prompt=新的聚焦问题)`。resume 创建新任务 ID，从有效快照载入历史；不是原实例常驻 idle，不能恢复已被压缩移除的历史。快照缺失时明确报告，不能假装已经恢复。
- **不适合复用**：独立领域或更换专用类型时另开有边界的新任务，不强行让 Explore 转成 reviewer。简单已知位置的查询由主代理直接完成，不为复用而增加一次委派。
- **交接增量**：续派不重贴旧转录、不重跑已回答的搜索；只传新的问题、变化的约束及必要的新证据。已有证据缺失或代码变化时，定向重核受影响的断言。子代理返回简短结论增量及 `file:line`，主会话不搬入源码全文。

这种方式可以减少主上下文装载和重复检索，但复用的历史仍可能参与模型计费，不能保证总 token 必然下降。此处是提示词派工约定，不新增强制并发上限、常驻等待状态或调度器。

### 4. 预算与失败语义

- 默认回合上限：Explore 按 `search_breadth` 档位取（quick 10 / medium 24 / very_thorough 32 轮），其他类型 50，不因一次失败自动上调。
- Explore 的完整预算（`search_breadth` 三档，`core::agents::EXPLORER_BUDGET_*`）：
  - quick：10 轮 / 24 请求 / 180s，每轮 6 次工具调用、每工具 5 次、总计 48 次；
  - medium（缺省）：24 轮 / 40 请求 / 300s，每轮 8 次、每工具 6 次、总计 128 次；
  - very_thorough：32 轮 / 64 请求 / 600s，每轮 12 次、每工具 10 次、总计 192 次。
  未传 `search_breadth` 时从 `scope`/`prompt` 文字兜底解析，解析不到按 medium；其他子代理类型忽略该参数。
- 对总预算至少为 4 轮的子代理，在第 `max_turns - 2` 轮发送一次收敛提醒：包括当前轮在内还有两个可用工具轮次，再下一轮为无工具交接轮。提醒不移除工具、不扩大预算，也不强制提前失败；主代理不接收该提醒。
- 提醒只加入当次 provider request 的副本，不修改已有会话消息或缓存前缀；下轮不重复注入。
- 首条运行说明保持精简，不把简单派单仅因模板膨胀而升级为复杂任务。当前路由器将超过 800 字符的输入判为 Complex，可能额外触发规划请求；普通、fork 与 resume 的短任务均有回归保护。真正较长的任务仍按原路由规则处理。
- 末轮交接及工具总预算耗尽后的交接沿用现有机制：只能总结已收集证据，不执行意外工具调用，部分正文保留。
- 部分完成（`HandoffStatus::Partial`）：预算/轮数用尽但已有实质中间结果（工具证据或非空中间结论）时，状态为 `partial` 而非 `failed`；空结果仍判 `failed`。主代理必须把它当作未完成，如实转述未完成范围。
- 后台并发上限：同时运行的后台子代理最多 6 个（`STAR_MAX_CONCURRENT_SUBAGENTS` 可调）；超出时返回明确失败交接，不静默丢弃。
- `Max turns reached` 是回合预算耗尽，不等于墙钟超时，也不是项目有缺陷的证据。任务运行时长本身不能证明失败原因。
- 失败结果中的候选不自动升级为已确认漏洞；工具拒绝/错误、空输出、经过核实的无匹配是不同情况。

主代理收到未完成结果后，先判断缺口是否值得继续：值得时用 `resume` 提交更小的问题，点名剩余证据；不值得时说明限制并停止。不要原样重跑大任务，不要只为了找出一个问题而持续搜索。

#### 缺失目标与结果查询

- Agent ID、后台 Bash ID、任务清单 ID 属于不同查询入口：代理结果用 `TaskOutput`，后台 shell 结果用 `BashTaskOutput`，清单元数据用 `TaskGet` / `TaskList`。
- 运行中的子代理等待完成通知；确需回看存储结果时使用工具返回的准确 ID 或路径，不自行拼接输出文件名。查询失败不证明子代理没有输出。
- 文件不存在时先核实工作目录并做一次定向 `Glob`；`Grep` 的搜索根也必须真实存在。定位失败则报告缺口，不重复读取相同缺失路径。
- `NotFound` 的恢复建议按工具类型区分，不再把任务查找失败、命令不存在一律引导到文件搜索；原始错误和失败状态保持可见。

### 5. 实际接线与验证

```text
runtime_bootstrap/agent_runtime.rs 注册 AgentTool
  → AgentToolParams(prompt/context/scope) 合并交接
  → route_agent_call 选择同步、后台或 fork
  → StarAgentRunner::run_inner
  → subagent_initial_input 附加范围与证据交接要求
  → Agent::run_agentic_loop / execute_turn
  → 收敛提醒 → 必要时末轮交接
  → 同步错误或后台 Failed 通知保留部分结果
```

模型看到的委派规则位于：

- `src/core/prompts/system-prompts/system-prompt-task-agent-usage.md`：主代理工具目录中的委派协议。
- `src/core/prompts/system-prompts/tool-description-runagent.md`：Agent 说明，`tool_descriptions.rs` 将注册名 `Agent` 映射到 `runagent`。
- `src/core/prompts/system-prompts/system-prompt-explorer.md`：`PromptMode::Explorer` 的只读搜索提示。
- `src/core/tools/agent_tool.rs`：schema 的 prompt/scope 说明及交接字段合并。
- `src/agent/subagent/runner.rs`：所有类型首条输入中的范围与交付要求。
- `src/agent/loop_engineering.rs`、`src/agent/agent_loop.rs`：收敛提醒时机和最终交接。

提示词可被运行时目录覆盖；存在覆盖文件时，需要同步相应内容或移除旧覆盖，不能认为 embedded 修改必定覆盖本地配置。

回归验证使用本地 mock HTTP provider，不调用真实付费模型：检查完整 brief 到达 provider、收敛轮工具仍在、提醒下一轮不再注入、最终轮无工具、部分正文保留且仍为失败。另有提示词约束、上下文完整性与预算边界单元测试。

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --lib core::prompts::tests -- --test-threads=1
cargo test --lib core::tools::agent_tool::tests -- --test-threads=1
cargo test --lib scope_convergence_warning -- --test-threads=1
cargo test --lib agent::subagent::runner::tests -- --test-threads=1
```

这些测试验证接线与失败语义，不证明所有模型都会遵循派单，也不提供真实任务耗时改善的数据。

### 6. 参考来源与适配边界

- Anthropic 官方工程文章：[How we built our multi-agent research system](https://www.anthropic.com/research/multi-agent-research-system)（2025-06-13）。委派需包含目标、输出格式、工具/来源指引与清晰边界；研究系统的具体代理数量并非 StarCode 的默认并发配置。
- 本地 `.study/study_or_copy_projects/claude-code-main/`：README 标明为第三方 Claude Code Best（CCB）复原工程，manifest 版本 `2.8.2`，不是官方公开源码。当前未找到根目录 LICENSE，不搬运其源码。
- 只读核实路径：`AgentTool.tsx` 的工具提示入口调用 `getPrompt`；同目录 `prompt.ts` 的 `Writing the prompt` 段强调自包含背景、已知/排除信息与具体任务。仅借鉴公开行为原则，以 Rust 现有 runner、schema 与流式循环独立实现；未运行参考项目或执行其嵌套指令。


### 7. 主代理与 Explore 的边界、生命周期和可靠结果交接（本轮闭环）

#### 7.1 故障根因（已在本轮追踪与测试确认）

owner 看到的 `Trace LLM retry paths · Explore`（Max turns reached，partial final summary retained）和 `Audit non-LLM HTTP retries · Explore`（Max turns reached，final summary could not complete within the turn budget）并不是 SDK 把轮数上限写死导致的“无解宿主限制”，而是 StarCode 交接链路在以下位置叠加断链：

1. **前台 `Agent` 失败只给 UI 一句短原因，工具 `llm_content` 与状态字段不可靠**：
   `AgentToolInvocation` 同步路径原先在 `Ok` 时把 `llm_content` 设为 `None`；失败时把 runner 的错误文本放到 `llm_content`，但 `error` 触发 `ToolExecutor` 组装 `StructuredError` 显示串，且 UI 卡片只截断显示一行 `last_tool_info`。`TaskOutput` 对失败任务落盘的正文与 `SubagentTasks` 状态存在不一致风险。
2. **轮数预算被额外非流式规划请求与重试偷走**：
   `subagent_initial_input` 拼接后的 brief 超过 800 字符被 `Router::classify` 判为 `Complex`，`run_input_stream` 在首次模型调用前并发触发 `maybe_generate_auto_plan` 额外发一条非流式 planner 请求；预检阶段（语义路由/规划加载）对取消和暂停不敏感。
   同时 `ToolCallBudget` 只限制工具次数不限制 provider 请求次数，重试/输出续写每次都在同一 `turn` 内发出额外请求；模型第 `max_turns` 轮被强制无工具后若返回工具调用或 `LlmResult::Retry`，`finish_budget_summary` 直接报错，没有正文就只剩一句 `final summary could not complete within the turn budget`。
3. **`<task-notification>` 的接收边界漏洞**：
   - 只在 `run_agentic_loop` 的 turn 起点 `drain_for_next_turn()` 注入；若主代理在后台子代理失败通知到达前已经结束（例如被中断、Max turns、超时放弃或用户空闲），通知躺在进程内队列里无人消费。
   - `abandon_inflight()` 原先只清空 `inflight_ids`，迟到的通知仍会 `enqueue` 并可能把空闲 worker 或下一轮用户会话拉出一次无上下文准备的模型调用；`INFLIGHT_STALE_SECS` 到期直接从 `inflight_ids` 删除而不产生任何终态状态包，主代理永远不知道发生了什么。
   - `NotificationQueue::enqueue` 原先只在 `notified_ids`（已 drain）里查重，尚未 drain 的重复入队会重复进 pending（双写）。
4. **同步子代理不在 `SubagentTasks` 注册表中登记**：
   `StarAgentRunner::run_with_task_control` 原先只在 `tasks: Some(...)`（后台）时登记取消/输入句柄；同步 `Agent` 调用时 `TaskStop`、Ctrl+C 定向停止、TaskOutput 都拿不到它的真实句柄。`resume_background_subagent` 和同步 UI 续跑此前没有接入任何 UI/命令入口（`resume_background_subagent` 只有测试调用点）。
5. **取消、暂停、超时与关闭语义混杂**：
   - 超时原先没有独立的墙钟预算，只靠 300s 流静默超时 + 1800s 工具 watchdog；工具 watchdog 一旦超时直接 drop 子代理 future，既丢 partial 也丢会话快照。
   - `SubAgentErrorKind` 只有 `Stopped` 表达所有非失败中断，取消、暂停、关闭无法区分；`shutdown_request` 在 `SendMessage` 中被硬编码映射成 `TaskAssignment` 普通文本消息，完全不传播取消！
6. **环境阻断（非本轮代码缺陷，已用隔离配置规避）**：
   本机 `C:\Users\Administrator\.star\extensions\star-extension.json` 内容是损坏的 7 字节 `{broken`（mtime 2026-12-23 06:31:25），另有真实用户 `~/.star/hooks.json` 中的 `PermissionRequest`/`PreToolUse` hook。它们导致本地 mock 测试中 `PreToolUse` hook 引擎报错并拦截只读 `Read` 工具，使 `turn_budget_*` 和 `background_stop_*` 测试在原样环境下超时或缺工具结果。验证时使用独立 `STAR_CONFIG_DIR` 临时目录隔离，不修改真实用户文件。

#### 7.2 职责表（main ↔ 子代理）

| 职责 | main（主代理 / 主会话） | 子代理（Explore / 其他类型） |
| --- | --- | --- |
| 目标与范围 | 理解用户目标、把大主题拆成单一问题、写清 `prompt`/`context`/`scope`、验收与排除项 | 只执行 brief 里的一个核心问题；缺边界时交回范围缺口，不自行扩展成全仓审计 |
| 工具与权限 | 按类型匹配代理；可直接完成的 1–3 次查找自己做，不为小查询派子代理 | Explorer 仅只读检索工具（Read/Grep/Glob/LS/ReadManyFiles/CodebaseSearch/RepoMap/ProjectMap/NotebookRead）；所有子代理均禁止 Agent/Skill/WorkflowTool/AskUserQuestion，不可派生孙任务 |
| 预算制定 | 设定或接受按类型默认轮数/时间/请求预算；失败后不盲目加大预算 | 在预算内收敛；预留末轮做无工具总结 |
| 过程控制 | 选择前台（依赖答案时优先）或后台（可并行做独立工作时） | 接收安全边界暂停请求（`pause_requested`），在 turn/工具/流边界确认并保存检查点 |
| 结果验收与收敛 | 收到状态包后核对 `status`；区分已验证事实、候选和未完成；决定是否 `resume` 补缺或向用户汇报限制 | 不自行宣布“任务已完成”（状态由 runner 裁决）；失败时仍把已有证据留在会话供 runner 提取 |

#### 7.3 开启条件与结束条件、默认预算

- **开启条件**：跨文件定位/追踪或独立多步骤交付物，且边界（起点、排除项、验收、停止条件）可写成一段自包含 brief；小范围已知路径读取由 main 自己做。
- **前台 vs 后台**：
  - 下一步依赖该答案 → 显式 `background: false`（前台同步，结果直接作为 `tool_result` 进入 main 上下文并返回给下一轮 provider 请求）。
  - 有独立主线工作可并行推进 → `background: true`（后台，Explorer 仍默认后台）。后台启动后 main 若说 Done 且还有未终结子任务，会等待其通知（默认等待上限 `STAR_BG_WAIT_TIMEOUT_SECS` 600s），空闲 worker 期间到达的通知也会唤醒 main 消费。
- **默认预算**：
  - Explorer：按 `search_breadth` 三档（`core::agents::EXPLORER_BUDGET_*`）：
    - quick：`max_rounds=10`、`time_budget_secs=180`、`request_budget=24`，每轮 6 / 每工具 5 / 总 48；
    - medium（缺省）：`max_rounds=24`、`time_budget_secs=300`、`request_budget=40`，每轮 8 / 每工具 6 / 总 128；
    - very_thorough：`max_rounds=32`、`time_budget_secs=600`、`request_budget=64`，每轮 12 / 每工具 10 / 总 192。
    末轮保留无工具交接。
  - 其他类型：`max_rounds=50`、`time_budget_secs=600`、`request_budget=80`。
  - 硬上限：`max_rounds <= 100`、`time_budget_secs` 限制在 `1..=1500` 秒（低于 1800s 工具 watchdog，避免 watchdog 强杀丢快照）。
- **各自结束/暂停结果**：
  - 完整答案：`status = completed`（必须有非空最终正文；空正文自动降级为 `failed`，绝不伪造成功）。
  - 轮数耗尽：`status = max_turns`，`reason` 明确区分 `partial final summary retained` 与 `final summary could not complete within the turn budget`（或末轮返回工具调用/重试）。
  - 请求或工具预算耗尽：`status = budget_exhausted`。
  - 墙钟超时：`status = timeout`（不等同于用户取消，不打上 `cancel` 标志而误判）。
  - 异常/panic：由 `catch_unwind` + 后台监督器兜底为 `status = failed`，读取最近一次安全边界记录的 `partial_messages` 生成部分成果与证据链，不发布旧会话冒充新快照。
  - 取消：`status = cancelled`（`NotificationStatus::Killed`），传播到子代理模型流与工具批次。
  - 暂停：`status = paused`（`AgentTaskStatus::Paused`），保留检查点与部分成果，不是成功也不是取消。
  - 关闭：用户/主代理显式 `close` 后，不可逆标记 `closed=true`，传播取消并清理输入邮箱；永远不会自动复活，也不能 `resume`。

#### 7.4 状态转换与交接包契约

```text
spawn / run
  └─ Registered (Running, inflight 已登记)
       ├─ 正常完成 + 非空正文      → Completed（保存 session 快照 + .txt/.json + 一次终态通知）
       ├─ Max turns / Retry 失败    → MaxTurns（本地构造 handoff，不再调模型总结）
       ├─ 工具/请求预算耗尽         → BudgetExhausted
       ├─ 墙钟到期 / main 等待超时   → Timeout（超时取消流，保留最近安全边界 partial）
       ├─ 异常 / panic              → Failed
       ├─ 请求暂停 (pause) ──→ Pausing（暂停请求中，绝不提前声称已暂停）
       │       ├─ 到达安全边界且无 cancel → Paused（原子保存 checkpoint，释放流，投递 paused 包）
       │       └─ 期间到达 cancel/close   → Cancelled（取消优先，竞态裁决在 SubagentTasks 同一把锁下）
       ├─ 请求取消 (stop/Abort/ESC) ──→ Cancelled（Cancelled/Killed 终态包）
       └─ 显式关闭 (close) / 会话关闭 ──→ Cancelled + closed=true（永久不可恢复、不可 resume）
```

**`SubAgentHandoff`（定义于 `src/core/agents/mod.rs`）字段契约**：

- 身份：`task_id`（本次执行唯一身份）、`attempt`、`origin_task_id`（续派链原始任务身份，不随 resume 改变）、`resumed_from`（直接来源 ID）。
- 状态与原因：`status`（snake_case 状态枚举）与 `reason`（人类可读的真实失败/暂停原因）。
- 成果：`partial_result`（末轮正文或中间助手说明，标明未经验证；无正文时明确写 `(none — task did not produce an acceptable conclusion; do NOT treat it as success)`），以及 `evidence`（直接从会话中真实执行的 tool result 提取，最多 12 条、总量约 6K 字符上限，不重跑工具、不编造）。
- 收敛：`unfinished`（未完成范围）和 `next_step`（明确 `Agent(resume=...)` 或收敛动作）。
- 预算与恢复：`turns_used`/`max_rounds`、`requests_used`/`request_budget`、`tool_use_count`、`total_tokens`、`duration_ms`、`checkpoint_saved`、`remaining_turn_budget`。

**交付与去重保证**：

- **不依赖失败子代理再调用一次模型**：`finish_budget_summary` 失败后 runner 直接从 `session_context_snapshot()` 与 `RunExitState::partial_messages` 本地组装 handoff。
- **同步路径**：`AgentToolInvocation` 把完整 `handoff.render_for_main()` 放进 `ToolResult.llm_content` 和 `output`（`Agent` 已加入 `ToolResultBudget` 豁免列表，不被旧工具结果释放砍成 2KB），main 下一轮 provider 请求必然看得到；`ToolResult.data` 另附结构化 `handoff` JSON。main 的 `LoopState.consecutive_failures` 不把 `Agent`/`TaskOutput`/`TaskStop` 工具返回的子任务未完成当作 main 自身工具故障。
- **后台路径**：唯一终态入队一次 `TaskNotification`（`enqueue` 对 pending 和已 drain 的 task_id 双重去重）。lead 在 turn 边界统一 drain 注入 `<task-notification>`（合并相邻 user 消息保持协议交替），UI 同时收到非成功终态的状态行与可见提示。已放弃等待（abandoned）的迟到通知不再偷偷触发新 main turn，但仍持久化到 `TaskOutput`。
- **快照与持久化**：终态和暂停都会落盘 `.txt`（渲染后的交接包）和 `.json`（`StoredTask` 保持 `version: 1` 向后兼容，新增字段带 `serde(default)`），`TaskOutput` 在通知消费后、跨进程重启后仍可查询完整 handoff 与 `next_actions`。

#### 7.5 暂停与继续的真实语义（不做过度承诺）

- **暂停（pause）**：协作式安全边界确认。请求发出后，若子代理在工具边界或 turn 起点，立即停止派发新工具/新输入并确认暂停；若卡在长时间模型流或退避中，600ms 宽限后通过独立的 `abort_stream` token 打断当前流回到 `TurnResult::Error` 边界确认暂停（不污染用户的 `abort_flag`）。
  - 确认暂停的条件是 `tasks.mark_paused` 原子检查 `!cancelled && !closed && status.is_none()`，若确认前收到取消或关闭，取消获胜。
  - 暂停后输入队列关闭，`send_input` 拒绝投递；本地实例退出执行，不在后台空转等待。
- **继续（resume）**：通过 `Agent(resume="<paused_task_id>", prompt="<剩余缺口>")` 或用户 `/subagent resume <id> [prompt]` 启动一个**新的 task_id**，但在 handoff 中记录 `origin_task_id = 原任务 ID`。
  - **不重置预算**：当源任务处于已暂停状态（内存或持久化 `.json` 中 `paused=true`），resume 自动继承原 `max_rounds_budget` 与 `request_budget_total`，从中扣除已累计消耗的轮数和请求数，只给本次运行分配**剩余预算**；同时恢复原生会话上下文（含已完成的工具结果，无需重跑工具）。
  - **不并发双跑**：`SubagentTasks::is_lineage_executing_except` 检查源任务本身及同一 `resumed_from_task` 链上的任何仍在执行的任务；源任务或其续派仍在运行时，任何新的 resume 都会被预检拒绝。已暂停实例自身的输入队列已关闭，因此不会有两条执行体共享同一个实例 ID 并发跑。
- **明确不承诺的能力**：
  - 不恢复半截 HTTP 响应、半个 token 流或进程调用栈（被打断的当前模型响应作废，续跑时基于已落盘消息由 provider 重新生成）。
  - 进程崩溃（SIGKILL / 断电）时只能恢复**最后一次已保存快照**（暂停检查点或此前终态快照），不保证崩溃瞬间未落盘的内存状态。
  - 子代理执行被暂停打断的那一轮工具结果若在会话中缺失，由既有的 tool sequence repair 补齐合成占位 tool 响应，保证 provider 协议不报 400。

#### 7.6 用户在真实入口怎么操作

| 操作 | 斜杠命令 / 键盘入口 | 模型工具入口 | 语义 |
| --- | --- | --- | --- |
| 查看状态/部分成果 | `/list-agents`（或 `/list-agents all`）、`/subagent status [task_id]`、`/subagent help` | `TaskOutput(task_id)` | 显示 lifecycle、status、部分成果摘要和可执行动作 |
| 暂停（安全边界） | 后台代理选择器焦点在代理行上按 `P`；详情页内按 `Alt+P`；`/subagent pause <task_id>` | `TaskStop(task_id, pause=true)` | 回执明确说明尚未暂停；到安全边界后收到 `status="paused"` 通知与 UI `Paused` 状态 |
| 继续（保留预算/证据） | 选择器焦点行按 `R`（详情页内打字请以 Alt+R 触发不带输入的续派，或直接在详情输入框打字按 Enter）；`/subagent resume <task_id> [剩余问题]` | `Agent(resume="<task_id>", prompt="<剩余缺口>")` | 新 task_id + 原 `origin_task_id`；从已暂停任务续派时继承剩余轮数/请求预算与检查点，失败/结束任务续派保留原生上下文与证据；拒绝并发双跑 |
| 取消 | 详情页 `Ctrl+C`（既有定向停止，不取消 main）；选择器按 `S`/`X`；`/subagent stop <task_id>` | `TaskStop(task_id)` 或 `SendMessage` 定向 `shutdown_request` | 传播取消到子代理模型流和工具；收到 `cancelled` 通知后才算真正停止 |
| 永久关闭 | 选择器焦点行按 `C` 或详情页按 `Alt+C`；`/subagent close <task_id>` | `TaskStop(task_id, close=true)` | 传播取消、关闭邮箱、标记 `closed=true` 与持久化；之后不能 `resume`、不会自动复活 |
| 收束 | `/subagent converge <task_id>` | main 直接读 handoff/`TaskOutput` 后向用户总结 | 请求取消子任务并让 main 立即基于已有证据收敛回答，区分已验证与未验证 |

UI 改进要点：
- `AgentTaskStatus` 新增 `Paused`（`Paused` 任务保留在选择器/详情入口中，不会自动退出详情，也不被迟到的 `Running` 进度帧复活）。**失败/结束/暂停的 Agent 卡片现在可通过点击或 `open_agent_view_from_entry` 重新打开详情**：详情顶部显示真实终态原因横幅，底部追加完整 `handoff` Markdown 报告（部分成果、工具证据、未完成项与建议下一步）；详情输入框提示当前是“输入追问以续派”（暂停或已结束）还是“只读”（已关闭/被拒绝），用户在已结束/暂停详情里直接打字按 Enter 会自动发起 `ResumeSubagentFromDetail`（空闲时立即执行、主回合运行中时排到回合结束后的 deferred 队列），返回新 task_id 的回执与 toast；裸字母不再被快捷键拦截，保证用户能正常输入任意追问文字。详情页内的显式无草稿控制快捷键改为 `Alt+P/R/X/C`。
- 终态卡片 `last_tool_info` 显示真实受限原因（Max turns / Timeout / Budget exhausted）+ 部分成果首行摘要 + `Agent(resume=...)` 提示，不再是一句无解释的 `Failed`。
- `<task-notification>` XML 字段做 `& < >` 转义，防止部分正文里的 `</task-notification>` 截断状态包注入。
- worker 空闲时监控 `NotificationQueue.wakeup` 与 pending 计数，后台子代理在 main 回合刚结束后完成时也会自动唤醒 main 消费结果；会话/worker 退出（`Shutdown` / `SessionEnd` 前）会调用 `shutdown_background_subagents` 取消并短暂等待子任务收尾，headless `-p` 退出前同样清理后台子代理。
- `SendMessage(message_type="shutdown_request")` 现在对具体后台子代理真实调用 `request_stop` 传播取消（广播目标明确拒绝，防止误杀全队）。

#### 7.7 实现入口与接线位置

- 状态包类型与渲染：`src/core/agents/mod.rs`（`SubAgentHandoff`、`HandoffStatus`、`SubAgentRunData`、`SubAgentRequest` 预算字段）。
- 本地确定性状态包构造：`src/agent/subagent/handoff.rs`。
- 运行退出共享状态与主会话取消清理：`src/agent/agent_core.rs`（`RunExitState`、`deliver_abandoned_subagent_timeouts`、`shutdown_background_subagents`）。
- 前后台统一执行与终态裁决：`src/agent/subagent/runner.rs`（`run_with_task_control`、`run_inner`、`AsyncSubagentRunner::spawn_background` 监督包装）。
- 循环预算、暂停与超时安全边界：`src/agent/agent_loop.rs`、`src/agent/agent_llm.rs`（`call_llm` 请求预算与 `deadline`/`abort_stream` select、`handle_llm_error` 有界重试闸）、`src/agent/agent_tool_process.rs`（工具批次执行前暂停门、不将 `Agent` 失败计入 main 失败预算）、`src/agent/agent_run.rs`（子代理跳过隐藏的非流式 auto-plan 请求、preflight 转发 `run_exit`）。
- 任务表并发/关闭/暂停仲裁：`src/agent/subagent/tasks.rs`、`src/agent/subagent/session.rs`（`save_checkpoint` 覆盖式原子写、`closed` 持久化标记）、`src/agent/subagent/notification.rs`（去重、abandoned 隔离、UI payload）。
- 工具与控制入口：`src/core/tools/agent_tool.rs`（同步/后台交接返回与父级深度/范围传递）、`src/core/tools/task_management.rs`（`TaskStop` 的 `pause`/`close`、`TaskOutput` 状态包）、`src/core/tools/cross_agent.rs`（`shutdown_request` 真实取消传播）、`src/runtime/control_requests.rs`、`src/runtime/session.rs`、`src/runtime/messages.rs`、`src/ui/services/worker.rs`。
- 提示词：`tool-description-runagent.md`、`system-prompt-task-agent-usage.md`、`system-prompt-explorer.md`（注意运行时 `STAR_PROMPT_DIR` → `~/.starcode/prompts/` → `./.star/prompts/` 目录若存在同名覆盖文件，需同步更新或移除覆盖）。

#### 7.8 尚未实现或明确保留的边界

1. **SDK 轮数上限不是故障本身**：没有把 Explore 的默认 `max_rounds` 无限调大，也没有把 `Max turns reached` 标成成功；它仍然是一个受限结果（`status="max_turns"`），main 必须如实汇报或做有界补缺。
2. **墙钟超时的精确粒度**：超时使用 `tokio::time` deadline 与 `abort_stream` 取消在途 HTTP 流和退避 sleep；但若某个自定义第三方工具内部完全忽略 `abort_signal` 且长时间阻塞在同步代码里，只有它回到工具边界才会响应（工具 watchdog 1800s 仍是最后兜底）。
3. **跨进程续跑（重启后 resume）**：终态和暂停检查点均已落盘（`.json` session + `AgentSession`），`Agent(resume=...)` 在当前进程内可恢复；CLI 进程重启后目前没有专门的交互命令直接浏览并恢复上一个进程的后台子代理列表（跨进程 `TaskOutput` 读取已支持）。用户跨会话恢复主会话后，可用 `Agent(resume="<已结束 task_id>")` 在会话工作目录与项目一致时恢复对应项目的子代理快照。
4. **多轮输入下的累计预算**：`SendSubagentInput` 发送给仍在运行的子代理的补充输入受 `rounds` 累计上限约束（`used_turns >= rounds` 时拒绝继续开新回合并以 `max_turns` 收尾）；但 `SubagentTasks` 的 `send_input` 入队回执只代表已入队，最终消费时若预算已耗尽会在交接包的 `unfinished` 中说明。
5. **不承诺消除所有网络错误**：重试、fallback、网关 5xx/429 仍可能发生；本轮修的是生命周期与结果交接闭环——无论网络或模型失败多少次，main 都必须拿到真实状态、已有证据和明确的下一步，而不是只有面板日志。

#### 7.9 本轮离线验证记录

所有测试均在独立 `TEMP` target 目录（`CARGO_TARGET_DIR`）运行，并通过 `STAR_CONFIG_DIR` 指向空临时目录隔离本机 `~/.star` 下的损坏 `extensions/star-extension.json` 与用户自定义 `hooks.json`（不修改真实用户配置）。provider 全部由 127.0.0.1 本地 SSE 模拟服务提供，未调用真实模型。

- `cargo check --workspace --all-targets --locked`：exit 0（仅既有 `hooks/runner.rs` 的 `armed` / `run_one_hook` dead_code 提示）。
- `cargo fmt --all -- --check`：exit 0。
- CI 阻塞 clippy（`cargo clippy --workspace --all-targets --locked --offline -- -D clippy::await_holding_lock -D clippy::await_holding_refcell_ref`）：exit 0。
- `cargo test --workspace --doc`：exit 0（0 passed，3 ignored，无实际执行的 doctest）。
- 新增故障注入与生命周期集成测试 `agent::subagent::handoff_tests`（10 项，全部通过）：
  1. `max_turns_with_partial_summary_reaches_main_tool_result_and_next_provider_request`：真实 `StarAgent` main 循环调同步 Explore，末轮总结保留 partial 但仍 `status=max_turns`；断言 main 的 `session_context_snapshot` 与下一次发往 provider 的请求体都包含 `max_turns` 交接包与 partial/evidence，且 main 自身正常收敛。
  2. `max_turns_without_partial_and_final_summary_retry_explicitly_report_no_conclusion`：流式断流触发 `LlmResult::Retry` 导致末轮总结无法完成，精确复现 `Max turns reached; final summary could not complete within the turn budget`；断言 `partial_result` 为空时明确写出“未完成、无可验收结论，不得当成成功”，同时首轮工具证据仍在 handoff 中。
  3. `background_explorer_max_turns_delivers_task_notification_to_main_and_main_converges`：后台 Explore 默认后台启动、Max turns 后只投递一次 `<task-notification><status>max_turns</status>` 进 main 会话与 provider 请求，main 等待后收敛汇报未完成范围。
  4. `wall_clock_timeout_preserves_partial_tool_evidence_and_delivers_timeout_handoff`：墙钟超时（2s）打断在途挂起流，交付 `status=timeout` 而非取消或成功，保留第 1 轮工具证据且超时后不再发出新请求。
  5. `pause_saves_checkpoint_rejects_new_work_and_resume_keeps_budget_and_evidence`：暂停回执明确“尚未暂停”，确认后 `status=paused`、`checkpoint_saved=true`、拒绝暂停后新输入、不派发新请求；`resume` 继承 `origin_task_id` 与原会话证据、剩余轮数预算不重置回 8、不重复首轮 Read 工具调用。
  6. `main_cancel_propagates_to_sync_child_and_delivers_cancelled_tool_result`：main 取消传播到同步子代理并快速终止其挂起请求，main 的 `tool_result` 收到 `cancelled` 状态包且子代理无重试请求。
  7. `close_is_irreversible_resume_rejected_and_pause_close_race_consistent`：关闭后内存和持久化快照均 `closed=true`，同步和后台 `resume` 均被拒绝且 0 次模型请求；50 轮完成/暂停/取消/关闭随机时序竞态保证取消/关闭优先且状态不回退、通知不双写。
  8. `explorer_schema_and_execution_block_writes_and_nested_agent_spawning`：模型尝试调用 `Agent`/`Write`/`Bash` 全部被 schema 与执行双层拦截、不写文件、不发非流式 planner 隐藏请求，Explorer 在知情后交接。
  9. `task_stop_cancel_on_background_task_emits_killed_notification_once_with_handoff`：`TaskStop` 取消后台子代理后只收到一次终态通知，`status=cancelled`，handoff 保留首轮工具证据，`TaskOutput` 与 `SubagentTasks` 状态一致。
  10. `concurrent_resume_of_same_running_source_is_rejected_without_double_work`：源任务的续派还在运行时，对同一来源的第二次 resume 被明确拒绝（不并发双跑），取消后无残留模型请求。
- 另新增 `tasks` 暂停/取消/关闭仲裁、`notification` 状态包与 XML 转义/去重、`bg_agent` 选择器 `P/R/X/C` 控制请求、`extended` `/subagent` 命令分发、`cross_agent` 定向 `shutdown_request` 真实取消传播等单元测试。
- 全量 `cargo test --lib -- --test-threads=1`（隔离 `STAR_CONFIG_DIR`）实际运行 **3481 passed / 5 failed / 7 ignored，exit code 101，耗时 185.20s**，不是全绿。5 项失败均与本改动无关且属于 Windows 工作树既有基线问题：
  - `ui::components::chat_input::tests::{snapshot_bash_prefix, snapshot_command_prefix, snapshot_default_placeholder, snapshot_plan_single_line}`：仓库 HEAD 中只追踪了 `chat_input_bypass_multiline.snap`，这 4 个 `.snap` 基线文件在 HEAD 中缺失（`git ls-tree` 已核实），测试按快照规则首次自动新建 `.snap` 并打印提示后报错。测试自动生成的 4 个未追踪 `.snap` 已删除，未擅自提交基线。
  - `tools::search::tests::missing_search_paths_fail_without_searching_the_working_directory`：期望路径串为 `/missing/directory`，Windows 实际返回 `\missing\directory`，纯路径分隔符断言差异（文件未改动）。
- 补充定向测试退出码记录：`cargo test --lib agent::subagent -- --test-threads=1` 在最终代码上 **82 passed, 0 failed，exit code 0**；`cross_agent` 2 项测试 exit code 0；`cargo check --workspace --all-targets --locked` exit code 0；CI clippy（含 `-D clippy::await_holding_lock -D clippy::await_holding_refcell_ref`）最终运行 **exit code 0**。


#### 7.10 易用性收尾：失败/暂停详情可打开、交接报告可见、输入即续派（本轮第二项）

**选中问题与真实入口证据**：在 §7 的交接状态包落地后，状态包虽然进了 main 模型上下文、`.json` 落盘和 `last_tool_info` 卡片摘要，但普通用户在 TUI 上仍面临三个直接断点：

1. 点击已结束/已失败 Agent 卡片毫无反应：`open_agent_view_from_entry`（`src/ui/state/store/mod.rs`，由 `src/ui/events/mouse.rs` 点击处理调用）原来只允许 `Running | Background`（上一轮加上 `Paused`）打开详情，失败/完成/取消卡片点击直接返回 `false`。
2. 即使进入详情（例如暂停时）也只能看到工具调用列表 `sub_entries`：非 `sub_entries.is_empty()` 时表头连 `last_tool_info`（失败原因）都不显示，完整的 `SubAgentHandoff`（部分成果、工具证据、未完成范围与下一步）没有进入 UI 载荷 `StreamingChunk.agent_handoff_summary` / `AgentTaskInfo.handoff_summary`。
3. 详情页输入对已结束/暂停任务是负体验：输入框显示只读提示 `Agent transcript (read-only)`，但用户打字按 Enter 仍走 `submit_subagent_input` → `SubagentTasks::send_input`，报 `Task ... is no longer accepting input`。此外上一轮在详情页拦截空输入下的裸字母 `p/r/x/c` 作为快捷键，导致用户无法输入以这些字母开头的追问（如 `remaining: ...`、`please check ...`）。

**本轮最小闭环改动**：

- **详情可打开**：`open_agent_view_from_entry` 改为优先打开组内仍在运行的成员；若组内或单卡都是已结束/暂停的后台子代理，则允许打开其详情（`Rejected` 与用户拒绝的任务除外；`BashTask` 走原日志逻辑）。
- **交接报告与原因横幅真实显示**：
  - `TaskNotification::ui_payload()` 对带子代理状态包的通知调用新增的 `SubAgentHandoff::render_for_detail()`（Markdown 格式：Status、Reason、部分成果 Findings、Collected evidence、Unfinished、Next step），通过 `AgentTaskUpdatePayload.handoff_summary` → `StreamingChunk.agent_handoff_summary` → `StreamMessage::AgentTaskUpdate.handoff_summary` → `AgentTaskUpdateArgs` → `AgentTaskInfo.handoff_summary` 传递；终态/暂停的 `ui_payload` 更新不会清空已有摘要（迟到的进度帧沿用 `prior.handoff_summary`）。
  - `render_teammate_header` 对 `Failed / Killed / Paused / Completed` 始终显示一行终态原因横幅（即使下面有工具转录）；`render_teammate_view` 与缓存路径 `render_cached_teammate_view` 在文档尾部追加 `render_teammate_handoff_summary`（Markdown 排版）；卡片打开终态/暂停详情时首帧定位报告开头，选择器打开则从任务说明开始（滚动隔离与锚点的后续修复见 §7.11）。已同步更新不依赖旧键序的快照测试：`agent_task` 相关既有测试全部通过（未更新任何 `.snap`）。
- **输入即续派，区分三种语义**：
  - `detail_input_action`（`src/ui/app/logic.rs`）明确分类：
    - 仍在运行且为后台代理 → `LiveQueueInput`（走原有 `SendSubagentInput` 队列，不打断当前请求）。
    - 已暂停 / 失败 / 完成 / 已取消且未关闭的后台或子代理任务（排除 `BashTask`）→ `ResumeFromCheckpoint`：用户在详情输入框直接打字按 Enter，发送新协议消息 `AgentRequest::ResumeSubagentFromDetail { task_id, input, response }`，回执返回**新 task_id**。
    - 已关闭（`closed_subagent_tasks` 或关闭回执）、`Rejected`、正在执行续派启动中（`pending_subagent_resume`）或 `BashTask` → `ExplainUnavailable`：给出明确 toast（例如关闭任务提示“已关闭，不能续跑；按 Esc 回主会话”），绝不报错 `not accepting input`，也绝不发送请求。
  - **运行时入口**：
    - 空闲 worker（`src/runtime/control_requests.rs::handle_request`）：直接调用真实的 `StarAgent::resume_background_subagent`（内部校验 closed/并发预算与快照），以 `response` 返回新 `agent_id`。
    - 主会话运行中（`src/runtime/session.rs::handle_streaming_request`）：写入 `DeferredContextAction::ResumeSubagent` 推迟到主回合结束后的 `apply_deferred_context_actions` 执行（与 `/subtask` 相同的既有延迟上下文执行路径），用真实的 `StarAgent` client 启动，不抢跑克隆旧上下文；`Shutdown` 屏障显式拒绝并回执错误。
  - **键盘与占位提示**：
    - 详情页裸字母一律进入输入框草稿（修复 `remaining` / `please` 开头被快捷键吞掉的缺陷）；无草稿的控制快捷键改为 `Alt+P`（暂停）、`Alt+R`（不带草稿续派）、`Alt+X`（停止）、`Alt+C`（关闭）；选择器焦点（`bg_agent_selection`）下仍可直接按 `P/R/X/C`。
    - 详情页 placeholder 按状态区分：运行中 `"Message this agent…"`；暂停 `"Paused — type to resume from checkpoint…"`；已结束/失败/已取消（未关闭） `"Ended — type to resume (new task ID)…"`；已关闭/拒绝/Bash `"Agent transcript (read-only)"`。
    - 选择器提示更新为 `↑/↓ select · Enter view · P pause · R resume · X stop · C close`；上一轮 `notification.rs` 中误写的 `/agents resume` 更正为真实存在的 `/subagent resume`。

**顺带修复的并发同源 resume 竞态（TOCTOU）**：
在测试 `ResumeSubagentFromDetail` 的并发拒绝行为时发现：上一轮 `SubagentTasks` 的防双跑只在 `precheck_request`（后台任务 spawn 之后异步执行时）检查 `is_lineage_executing_except`。若两个同源 resume 几乎同时调用 `spawn_background`，两者都会先完成注册（`status=None`），随后在各自后台任务里互相看到对方处于 running 而双双拒绝（对称误判），或者原本在检查窗口外抢跑。本轮新增 `SubagentTasks::register_with_lineage_checked`（在同一把注册表锁内原子检查“源或同源续派是否仍在执行”，成功即插入带 `resumed_from_task` 的新执行条目，失败则调用 `record_rejected_attempt` 写入一条 `status=Failed`、无输入队列、不可运行的终态记录并投递一条明确的失败通知），从源头关闭 TOCTOU 窗口；`precheck_request` 只保留对未走注册器直接调用者的兜底检查。

**验收边界与未支持**：
- 支持：TUI 中打开失败/结束/暂停详情、查看完整交接报告与证据、在详情中输入追问一键续派（保留文字追问与图片透传；已结束任务图片附件目前仅透传给 `resume` 用户输入参数）、空闲与主回合进行中两种时序真实执行、并发同源 resume 严格只有一个能运行。
- 未支持/限制：
  - 从 `Failed`/`Completed`/`Killed` 来源续派属于“同类型新尝试”（新 `max_rounds` 使用类型默认值、轮数重新计数，但保留原生会话上下文与已收集证据，继承已累计 `requests_used` 供审计），只有从**已暂停**来源续派才继承扣减后的剩余轮数与剩余请求预算（与 §7.5 设计一致）。
  - 详情页对 `Killed` 但未 `closed` 的任务允许续派（创建新 task_id，不复用旧执行体）；对已显式 `close` 的任务坚决拒绝续派。
  - 若续派来源没有原生会话快照（例如进程被强杀且从未完成首轮、或外部手工构造的无快照卡片），`StarAgent::resume_background_subagent` 会返回明确错误 toast（`Cannot resume agent ...`），草稿保留在输入框中，不会误发成主会话用户消息。


**本轮（§7.10）测试与门禁实测记录**（`CARGO_TARGET_DIR` 指向独立目录，`STAR_CONFIG_DIR` 指向临时空目录隔离本机损坏的 `star-extension.json`；注：第一轮使用的 C: 盘 TEMP target 在后期出现 C: 盘磁盘空间耗尽与混合路径分隔符缓存损坏，已切换到 `G:/orca_workspace/starcode/.cargo-target-explore-handoff` 独立 target 重新全量编译验证，该目录位于仓库外层未追踪目录，不进入 git）：

- `cargo fmt --all -- --check`：exit 0。
- `cargo check --workspace --all-targets --locked`：exit 0。
- CI 阻塞 clippy（`cargo clippy --workspace --all-targets --locked --offline -- -D clippy::await_holding_lock -D clippy::await_holding_refcell_ref`）：exit 0。
- 本轮新增/更新的核心入口测试（非 0 tests）：
  - `agent::subagent::handoff_tests::failed_explore_card_opens_in_ui_shows_handoff_and_detail_input_resumes_from_saved_context`（1 passed，exit 0）：本地 SSE mock 跑真实后台 Explore Max turns → `handle_stream_chunk` / `handle_stream_update` 更新真实 `ChatState` → `open_agent_view_from_entry` 打开失败卡片 → `render_chat_lines` 渲染出 Max turns 横幅、部分成果 `FOUND retry_once` 与证据 `RETRY_FUNC_FOUND_AT_42` → 逐字符键入 `remaining: verify retry_backoff only`（断言裸字母不被快捷键吞掉）→ Enter 发送 `AgentRequest::ResumeSubagentFromDetail` → 真实 `StarAgent::resume_background_subagent` 执行并从原会话快照续出增量结论 `RESUMED_VERIFIED` → 回执 ack 后草稿清空 → `close` 后详情输入明确拒绝且不发送请求。
  - `runtime::control_requests::tests::resume_subagent_from_detail_idle_and_deferred_both_launch_from_checkpoint`（1 passed，exit 0）：直接调用真实的 `handle_request`（空闲）与 `handle_streaming_request` + `apply_deferred_context_actions`（主回合忙时推迟）两条真实 runtime 路径，驱动本地 SSE 端点验证续派确实执行；同时验证“第一次续派仍在运行时对同一来源并发再发 resume”被立即/原子拒绝（`Failed` 终态、`partial_result` 为空、0 次额外模型请求）。
  - `agent::subagent::tasks::tests::concurrent_atomic_lineage_reservations_allow_exactly_one_winner`（1 passed，exit 0）：32 轮 × 16 并发同源原子注册，恰好 1 个获胜，其余全部拒绝；关闭后的源原子注册直接返回 `Err`。
  - `detail_input_action_covers_terminal_paused_running_closed_and_bash`、`alt_letter_actions_work_in_detail_view_without_stealing_typing`：状态分类纯函数与 Alt 快捷键/裸字母输入隔离测试。
  - 既有 `ui::events::input`（129 passed，exit 0）、`ui::services::stream::tests`、`ui::components::chat_history`、`ui::components::chat_input`、`agent::subagent` 等回归全部通过（为既有 5 个 `subagent_detail_*` 测试补充了运行中 `active_agent_tasks` 条目以匹配“只有运行中实例才走 `SendSubagentInput`”的新语义）。
- 全量 `cargo test --lib -- --test-threads=1`（跳过上述 5 项已核实 Windows HEAD 基线失败 `--skip snapshot_bash_prefix --skip snapshot_command_prefix --skip snapshot_default_placeholder --skip snapshot_plan_single_line --skip missing_search_paths_fail_without_searching_the_working_directory`）：**3487 passed / 0 failed / 7 ignored（5 filtered out），exit 0，181.99s**。上一轮本文件 §7.9 记录的不排除基线运行（当时未做本轮 UI 改动）为 3481 passed / 5 failed（exit 101）；本轮不宣称不排除基线时为全绿。

#### 7.11 详情视口隔离与鼠标坐标一致性（2026-12-24 短上下文接续）

本轮只接续滚动与鼠标问题，未重做 §7.9/§7.10 的交接、生命周期和续派实现。实际工作目录为 `G:/orca_workspace/starcode/explore-handoff`，分支保持 `xyz1o2/explore-handoff`；启动检查 `orca terminal list --json` 返回 0 个终端，因此没有旧 Orca 测试终端可接续。保留全部既有未提交文件及新文件，没有切分支、创建工作区、提交、推送或合并；成果仍未合入 `sc-dev-m`。

**核实后的缺陷与最小修复**：

- 既有 `terminal_handoff_ux_tests` 两项仅打印复现信息、未断言行为，不能视为验收。将它们改为真实 `draw_ui` + `handle_key_event` + `handle_mouse_event` 断言，并补充矩阵测试。主视图 `scroll=54 / auto_follow=false` 开详情后，详情不再继承主滚动；退出（Esc、选择器 Enter、子任务首次终态自动返回）恢复主会话原 scroll/auto_follow。
- `ChatState::enter_teammate_view` 首次进入保存主 scroll、auto_follow、总行数与新消息提示；切换其他详情不覆盖主视图快照，详情初始 scroll=0、auto_follow=false。`exit_teammate_view` 恢复并取走快照，不清除打字机进度或主会话条目缓存。
- 卡片打开已结束/暂停且有报告的详情设置一次性报告锚点；`render_page` 按首帧实际内容宽度（始终少一列给 scrollbar）计算报告起点，`draw_ui` 落库后清除锚点。长工具转录后第一眼可见报告**开头**，不是报告末尾；选择器/Enter 入口仍从任务说明开始，重新点卡片重新定位报告。没有报告的卡片从说明开始。
- `map_mouse_to_chat_position` 将详情视为条目 0 的整份文档，row 使用 `scroll + 屏幕相对行号`，不读主 `last_item_heights`。普通详情点击禁止执行主会话卡片/工具/thinking 的折叠操作；拖选越出视口或落到内容末尾下方时钳到详情末行。`selection::entry_rendered_lines` 采用与实际绘制完全一致的内容宽度，避免窄视口复制重新折行导致错拼。
- 主流 `Start` 不再改动当前详情的 auto_follow；任务进度更新不再用主 `virtual_list` 夹取详情 scroll；删除隐藏主历史条目不再覆盖详情总行数/scroll。首次终态自动退出保留既有行为，但不强制将原本向上阅读的主会话改为 auto_follow=true。确认卡仍按既有安全规则退出详情并显示主确认，不改权限链路。

**确定性验收与实际退出码**（全部单线程，不更新或接受快照）：

| 本轮实际命令 | 实测结果 |
| --- | --- |
| `cargo test --lib terminal_handoff_ux_tests -- --test-threads=1` | **5 passed / 0 failed**，exit 0；真实 TestBackend 绘制和事件入口，非人工 TTY |
| `cargo test --lib ui::services::stream::tests -- --test-threads=1` | **104 passed / 0 failed**，exit 0；包含新增隐藏主条目删除不夹取详情视口回归 |
| `cargo test --lib ui::events::input -- --test-threads=1` | **129 passed / 0 failed**，exit 0 |
| `cargo test --lib ui::state::store::tests -- --test-threads=1` | **36 passed / 0 failed**，exit 0 |
| `cargo test --lib ui::events::mouse::tests -- --test-threads=1` | **42 passed / 0 failed**，exit 0 |
| `cargo test --lib ui::selection::tests -- --test-threads=1` | **8 passed / 0 failed**，exit 0 |
| `cargo test --lib teammate_view -- --test-threads=1` | **18 passed / 0 failed**，exit 0；含缓存/非缓存文档等价 |
| `cargo test --lib resume_subagent_from_detail -- --test-threads=1` | **1 passed / 0 failed**，exit 0；真实空闲/deferred runtime 接本地 SSE mock |
| `cargo test --lib failed_explore_card_opens_in_ui -- --test-threads=1` | **1 passed / 0 failed**，exit 0；真实 StarAgent 后台失败、详情输入、检查点续派链路，本地 SSE mock |
| `cargo fmt --all -- --check` | 最终 exit 0（首次检查 exit 1，随后只格式化相关 Rust 文件） |
| `cargo check --workspace --all-targets --locked` | 最终 exit 0，0 errors；保留 2 条 Windows 既有 hook dead-code 警告（`armed`、`run_one_hook`） |
| `git diff --check` | exit 0 |

测试矩阵覆盖 44/120 列、Completed/Paused、主 auto_follow=false/true 共 8 组；另有 80 列长报告。断言卡片报告起点、PageUp/PageDown 往返、Ctrl+End 到尾/Ctrl+Home 到首（裸 End/Home 仍保留编辑输入语义）、宽窄重排、退出后原位置、重新打开、选择器 Enter 切换，以及非零 scroll 下中文宽字符/折行正文复制与屏幕一致、点击不穿透、拖选末行钳制、主 stream Start/任务更新不改变详情视口。开发中曾出现测试夹具错误（空白行复制预期、TestBackend 宽字符续占位和 scrollbar 被当正文、遗漏 await/私有入口不可访问）；均修正为真实入口和正确屏幕提取后重新运行，未以早期失败或打印日志宣称通过。`cargo test --lib subagent_resume` 实际为 **0 tests**，不计为续派验收；上表两项非零 SSE 回归才是续派证据。

**TTY 与剩余限制**：本轮没有可靠建立独立 Orca TTY + 隔离配置 + 本地 mock 端到端冒烟，明确记为**人工/PTY TTY 未验证**。TestBackend 验证真实绘制与事件逻辑，但不证明 ConPTY/crossterm 的实际鼠标编码、终端剪贴板或肉眼画面；本地 SSE mock 测试内部隔离 `STAR_CONFIG_DIR`，未调用付费模型，也未修改真实用户配置。详情重新进入按入口策略重置，不持久保存每个任务历史阅读位置；活动任务首次终态仍自动回主会话。退出后遇到终端尺寸改变或主历史实际增删，原 scroll 会由正常渲染范围夹取，不能承诺像素锚点跨重排不变。本轮未跑全量套件，不隐藏或接受 §7.9 的 Windows 五项基线失败，未修改任何 `.snap`、依赖或用户配置，未删除缓存。Bash 审批与 conger→bream 继续暂缓。

#### 7.12 主会话失败交接的直接入口（2026-12-24 代码已合并；运行验收见 §7.13，TTY 与额外边界保留）

**独立复核与选中缺口**：本轮从 `NotificationQueue::drain_for_next_turn` → `agent_loop` 注入 main 消息并发出 `AgentTaskUpdate` → `runtime/stream_chunks.rs` → `ui/services/stream` → 主聊天卡片/后台选择器追踪。没有预设交接包缺失：现有代码已经保留 Max turns/失败/暂停的原因、partial 有无、未完成范围和详情 Markdown，也已有详情输入续派。真正的入口缺口是 `background_agent_rows()` 排除了所有 Failed 任务，而同组仍有 Running/Background 成员时 `open_agent_view_from_entry()` 固定优先打开运行成员；失败成员既不在可按键选择的行里，也不能由组卡指定打开，用户不得不找 task_id 走命令。

**有界实现**：

- `background_agent_rows()` 保留未关闭、非 Bash、带真实非空 `handoff_summary` 的后台 Failed 任务（Max turns、budget exhausted、timeout 均映射 Failed）；Paused 保持既有入口。成功、拒绝、无交接的终态不新增常驻入口。仍按启动时间排序，沿用 8 行上限；超过上限先收起最老 Failed，避免挤掉 Running/Background/Paused。数据仍以 task_id 唯一的 `active_agent_tasks` 为源，不新建第二套通知或任务表。
- 失败/暂停选择器行显示 `Enter findings · R retry · C close`，复用既有 Enter 和鼠标行打开详情的真实路径；不用手抄 ID。窄屏仍优先保留任务标题，操作提示可能被既有宽度规则裁掉。
- 选择器 `R` / 详情 `Alt+R` 是**无草稿续派**，改走 `ResumeSubagentFromDetail` 的带回执路径（空闲执行、主回合忙时 deferred），不再走忙时明确拒绝的 `ResumeBackgroundAgent`。有文字/粘贴附件草稿时只提示保留草稿，不发送请求；要用草稿追问必须显式进详情并按 Enter。等待回执时禁止重复 R，审批期间不发续派；Running 不允许 resume，非运行任务不发 pause/stop，closed 不发任何续派。
- 成功 close 回执将其移出选择器并释放旧行焦点；原终态自动退出详情及焦点释放行为不变。恢复预算、快照有效性及同源原子防双跑仍由既有 runtime/runner 校验，不新增绕过或自动增加预算。

**新增/增强的定向回归代码（尚未运行通过）**：

1. `background_explorer_max_turns_delivers_task_notification_to_main_and_main_converges`：在既有真实 main + 本地 SSE 测试返回 main 流 chunk，继续驱动 `handle_stream_chunk` / `handle_stream_update`；模拟同组仍在运行成员、迟到 Background 帧，断言只有一个失败行，组卡仍打开运行成员、选择器 Enter 可直接打开失败成员，并由 `render_chat_lines` 断言原因/partial/evidence/Unfinished。
2. `resume_subagent_from_detail_idle_and_deferred_both_launch_from_checkpoint`：既有本地 SSE runtime 测试改为通过真实 `handle_key_event(R)` 生成请求，再走空闲 `handle_request` 与忙时 `handle_streaming_request` + `apply_deferred_context_actions`，保留同源并发拒绝断言。
3. `handoff_selector_preserves_drafts_blocks_invalid_actions_and_duplicate_resume`：真实 stream/event 入口覆盖 Failed/Paused 草稿保留、无效 pause/stop、重复 R 和 closed 拒绝；更新既有选择器动作与 Alt 快捷键测试的协议期望。
4. `failed_handoff_rows_do_not_displace_running_or_paused_tasks`：覆盖上限优先级与 close 移除。

**本轮实际验证**：

- `CARGO_TARGET_DIR=G:/orca_workspace/starcode/.cargo-target-explore-handoff`（独立于仓库、复用既有该任务缓存，未删除旧缓存）；`STAR_CONFIG_DIR` 指向新建的仓库外空临时目录。没有安装依赖或改用户配置。
- `cargo check --workspace --all-targets --locked --offline` 首次及最终检查 exit 0；仅保留 Windows 既有 hook 警告 `armed`/`run_one_hook`。此检查包含测试目标类型检查，**不代表执行回归通过**。
- `cargo fmt --all -- --check` 和 `git diff --check` exit 0；另用 `python -I` 离线读取两份词典，确认 JSON 可解析、key 集合相同、3 个新增动作 key 在双语中均存在（exit 0），不替代 i18n 四类 Rust 测试。
- `cargo test --lib handoff_selector --locked --offline -- --test-threads=1` **exit 101**：在 lib test 编译/codegen 阶段 `memory allocation of 8388608 bytes failed`、`rustc-LLVM ERROR: out of memory`（进程状态 `0xc0000409`）；测试未开始，实际执行数为 **0**，不是一次“0 tests 通过”。按任务约束不盲目重试、不调整预算或删除缓存。其余 SSE/定向回归、i18n 四类单元测试及真实 TTY 本轮均**未执行**；历史 §7.9–7.11 的通过记录不能当作本轮通过证据。

**待验证与明确边界**：这是一项代码完成但运行验收未完成的最小入口改进，不能宣称用户操作闭环已验证。下一步在可完成 lib test 编译的环境单线程执行上述非零定向测试、`ui::events::input`/stream/store/selector 回归与 i18n 四类测试，再做隔离配置+本地 mock 的真实 TTY 冒烟；无 partial/无快照与暂停剩余预算耗尽时应复核错误回执和草稿保留。Paused 的组头汇总仍有未专门计数的候选（可能显示 completed），`/subagent status <id>` 仍泛列动作、`/subagent converge` 仍要求 ID，本轮没有扩展修复；C 是永久关闭而非请求 main 自动总结。超过 8 行的失败入口仍可能被收起，历史卡片/命令保留；不承诺跨进程选择器恢复。本 child 分支仍为 `xyz1o2/explore-handoff`，保留全部前三轮未提交成果，未合入 `sc-dev-m`，未提交、推送、合并或改 `.snap`；Bash 审批与 conger→bream 继续暂缓。

> 2026-12-27 校正：本段与 §7.11 中“未合入 `sc-dev-m` / child 分支”为当轮工作区实况。此后 `8f4104f`（原 `xyz1o2/explore-handoff` 成果）已是 `sc-dev-m` 历史的一部分：`7e1fedc`（Merge branch `xyz1o2/greet-user` into `sc-dev-m`）的第一父提交即 `8f4104f`；当前本地分支 `xyz1o2/amphipod` 仍指向 `8f4104f`（`xyz1o2/explore-handoff` 已不在本地/远端引用中），`sc-dev-m` 与本地 `main` 均包含该提交。当前 HEAD `e96fb7b` 已包含 §7.9–§7.12 的全部实现与测试代码，运行验收与残余边界见 §7.13。

#### 7.13 `sc-dev-m` 核对与 Linux 隔离环境回归（2026-12-27）

**核对结论（无需重复修改）**：`git merge-base --is-ancestor 8f4104f HEAD` 成功；`sc-dev-m` HEAD 为 `e96fb7b`，工作区干净，未新建 worktree/分支、未 reset/clean/checkout。对主会话子任务通知与后续操作的实际入口逐项核对均为已合入代码：`background_agent_rows()`（`src/ui/state/store/mod.rs`）保留未关闭、非 Bash、带非空 `handoff_summary` 的后台 Failed 行与 Paused 行，8 行上限优先收起失败行；选择器行 `Enter findings · R retry · C close`（`src/ui/components/bg_agent_selector.rs`、`i18n/*.json`）；选择器 `R`/详情 `Alt+R` 走 `ResumeSubagentFromDetail`（`src/ui/events/input/bg_agent.rs`、`src/ui/app/logic.rs::queue_subagent_resume`），有草稿时只提示且不发请求、等待回执时禁止重复 R、审批期间不发续派；空闲 `control_requests::handle_request` 直接 `resume_background_subagent`，主回合忙碌时 `runtime/session.rs::handle_streaming_request` 进入 `DeferredContextAction::ResumeSubagent`，在 `apply_deferred_context_actions` 执行，Shutdown 屏障显式拒绝；草稿只在成功回执且与提交内容一致时清空（失败保留）；同源并发防双跑由 `SubagentTasks::register_with_lineage_checked` 在同锁内原子拒绝；close 成功回执清焦点、移出选择器、退出详情。本轮**未修改任何源码或测试**，只校正本节与 §7.12 文档。

**Linux 隔离回归（WSL Debian 13，cargo/rustc 1.99.1，`--locked --offline` 复用既有 cargo registry，未安装依赖）**：设置 `STAR_CONFIG_DIR=$(mktemp -d /tmp/starcode-config-XXXXXX)` 隔离用户配置；首次 lib test 编译在 Windows 侧 OOM，改用单 job 低 debug 方案一次成功（`CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 cargo test --lib --no-run`，写入既有 `target/` 缓存，未删除缓存，7m42s，exit 0，产出 `target/debug/deps/starcode_cli-1a97228279471011`，`--list` 为 3635 个测试）。

| 实际命令（均为单线程 `--test-threads=1`） | 实测结果 |
| --- | --- |
| `agent::subagent::handoff_tests`（全部，含 `background_explorer_max_turns_delivers_task_notification_to_main_and_main_converges`、`failed_explore_card_opens_in_ui_shows_handoff_and_detail_input_resumes_from_saved_context` 等本地 127.0.0.1 SSE mock） | **11 passed / 0 failed / 0 ignored**，exit 0（25.04s） |
| `runtime::control_requests::tests::resume_subagent_from_detail_idle_and_deferred_both_launch_from_checkpoint`（本地 SSE mock） | **1 passed / 0 failed / 0 ignored / 3634 filtered out**，exit 0（3.01s） |
| `ui::events::input::bg_agent::tests` | **8 passed / 0 failed**，exit 0 |
| `ui::state::store::tests` | **37 passed / 0 failed**，exit 0 |
| `ui::app::logic::detail_input_action_tests` | **1 passed / 0 failed**，exit 0 |
| `ui::components::bg_agent_selector::tests` | **10 passed / 0 failed**，exit 0 |
| `ui::components::agent_task_render::tests` | **17 passed / 0 failed**，exit 0 |
| `agent::subagent::tasks::tests` | **8 passed / 0 failed**，exit 0 |
| `agent::subagent::notification::tests` | **12 passed / 0 failed**，exit 0 |
| `ui::events::mouse::tests` | **42 passed / 0 failed**，exit 0 |
| `ui::services::stream::tests` | **104 passed / 0 failed**，exit 0 |
| `core::i18n` 四类词典测试 | **4 passed / 0 failed**，exit 0 |
| 全量 `--lib -- --test-threads=1`（`STAR_CONFIG_DIR` 临时空目录） | **3619 passed / 9 failed / 7 ignored / 0 filtered out**，exit 101，292.43s（非全绿） |

**全量 9 项失败均与本任务范围无关**：4 项 `ui::components::chat_input::tests::snapshot_*` 为仓库 HEAD 仅追踪 `chat_input_bypass_multiline.snap`、其余 4 个基线缺失，测试按规则自动新建未追踪 `.snap` 后失败（本轮已删除这 4 个未追踪文件，未改任何已追踪 `.snap`）；其余 5 项（`agent::reference_guards::embedded_prompts_only_mention_registered_tools_or_whitelisted_words`，`tool-description-bash.md:29` 反引号 `bash`，既有提交 `192b93e`；3 项 Unix 生命周期 hook 测试 `lifecycle_hooks_isolate_projects_and_close_failed_attempts`、`lifecycle_hooks_freeze_the_current_session_root_for_each_attempt`、`stop_hook_closes_control_before_reporting_the_outcome`；`commands::memory::tests::memory_lives_under_the_project_star_directory` 的 Windows/Linux 路径分隔符差异）中，4 项在 2026-12-25 既有预编译二进制 (`target/debug/deps/starcode_cli-5568efbb1cfa268d`) 上单独复跑同样 exit 101（`lifecycle_hooks_isolate_projects_and_close_failed_attempts` 未单独复跑，与另两项 hook 属同一时序组）。`cargo fmt --all -- --check` 本轮在 WSL 返回 exit 1，仅报既有 `src/agent/agent_tool_process.rs:1412` 排版差异，未格式化或改动该文件。

**未运行边界**：本轮未运行 `cargo check --workspace --all-targets --locked`、clippy、doc tests、Windows 目标构建/测试；未运行真实 TTY/PTY + 本地 mock 端到端冒烟（人工/PTY TTY 仍未验证）；TestBackend / SSE mock 只证明事件、状态、渲染与 runtime 接线，不证明真实终端鼠标编码与肉眼画面。`G:/orca_workspace/starcode/explore-handoff` 目录为空且非 git 仓库，`G:/orca_workspace/starcode/.cargo-target-explore-handoff` 为不完整旧 target，本轮均未使用或删除。Bash 审批与 conger→bream 仍按 owner 要求暂缓，未恢复。`cargo test` 全量运行后再查 `git status` 已确认工作区仅本节改动，无其它未追踪产物。
