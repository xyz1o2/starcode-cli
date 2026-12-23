# 全工具智能运行监督与权限 Judge 调研

日期：2026-12-03。

状态：调研记录与候选设计，尚未实施；不是已获批准的实施计划或已支持能力清单。本文归档研究时点的证据，后续开发必须重新核实调用链、协议版本及外部依赖。

架构基线：[Claude Code 对齐指南](../09-compatibility-baseline.md)。相关活文档：[工具编排、上下文隔离与子代理范围控制](../04-tool-orchestration-and-delegation.md)。本文不替代上述文档，不改变现有权限、并发和工具执行契约。

## 1. 需求与结论

需求不局限于 Bash：内置工具、MCP、Skill 及其派生工具调用都应能进入统一的观察与决策入口。希望 AI 在启动前和运行中判断立即后台、继续等待、提前转后台或建议停止，而不是必须等固定时长后才能让出前台；部分权限确认也希望使用独立 judge，减少不必要的人工交互。判定策略应有较高自由度，同时与工具实现、模型供应商及实际控制动作解耦。

推荐方向：**共享运行管理服务 + 独立权限 Judge + 可替换调度判定策略 + 工具控制能力适配器**。

核心边界：

- 统一决策和生命周期协议，不假定所有工具都有同样的后台、取消或 kill 能力。
- 权限判定回答“能不能执行”，运行监督回答“获准的任务如何运行”；两者不能合成一套 verdict。
- Jev 可以是判定后端之一，不成为所有工具必须依赖的 MCP/Skill，也不直接持有执行权限。
- 前台等待预算、任务执行时限、资源上限、judge 请求超时必须分开。
- 后台化只改变等待与结果交付方式，不表示成功、不扩大权限、不自动允许冲突写操作并发。
- 停止本地等待、发送取消请求、协议任务取消、实际进程退出、远端停止与副作用回滚是不同事实。

## 2. 研究方法与证据边界

本轮只读研究了本项目生产注册和调用路径、本地参考快照及公开文档。未修改实现、安装插件、读取密钥、运行构建或测试，也未调用付费判定模型进行性能或质量实测。

以下源码位置对应研究时点的工作树，不是固定 commit；后续行号和实现可能变化。外部 README 的性能描述不是独立 benchmark，不作为延迟、价格或安全保证。

### 2.1 本地参考身份

参考目录：`.study/study_or_copy_projects/claude-code-main/`。

- README 自述为 Claude Code Best（CCB），第三方复原／反编译工程，不是官方公开源代码。
- manifest 包名 `claude-code-best`，版本 `2.8.2`；本地没有可用的根 git 元数据，未核实 commit。
- 本轮未找到根 LICENSE 文件，manifest 未提供 license 字段；许可证未核实，不复制或改编具体源码。
- 仅借鉴行为、状态机与所有权思路，不引入其商业后端、遥测、feature flag 或运行时依赖。

其 `packages/builtin-tools/src/tools/BashTool/BashTool.tsx:89` 定义 2 秒进度阈值及 15 秒 assistant blocking budget，后者受特定模式与 feature 条件约束，不能泛称为所有模式默认行为。`:1028` 起的执行路径支持显式后台、超时触发后台及接管已有前台任务；这不是已找到的 AI 耗时预测实现。

`src/utils/ShellCommand.ts:32` 的句柄包含 background/result/kill/status/cleanup；`:349` 的后台切换接管同一执行，不重新运行命令。另需注意该文件 `:49` 的 137/143 是内部结果标记，`:337` 的实际终止实现调用进程树 SIGKILL，不能根据常量名误称其为优雅 TERM 后升级 KILL 的完整实现。

## 3. StarCode 当前实际能力

### 3.1 统一执行入口

| 位置 | 已核实的当前行为 | 对设计的影响 |
|---|---|---|
| `src/core/config/runtime_bootstrap.rs:27`、`:151` | 构造共享服务并装配 CoreRuntime/AgentRuntime 工具 | 新共享服务应沿现有 bootstrap 注入 |
| `src/core/config/runtime_bootstrap/agent_runtime.rs:173`、`:228` | 注册 ShellTool、后台 Bash 控制及子代理任务工具 | 复用已接线能力，不另造平行工具体系 |
| `src/agent/agent_core.rs:158`、`:760` | 创建真实 ToolExecutor，并将单调用／分区批次送入执行器 | 主 Agent 工具调用有集中落点 |
| `src/agent/streaming_executor.rs:490` | 只读并发、写工具串行，并传入取消信号 | 后台化不得破坏现有并发约束 |
| `src/agent/tool_executor.rs:1463`、`:1703` | 规范化、校验、权限、preflight 后执行 invocation；watchdog 只包执行 | 运行监督从获准执行边界接入，不计入用户确认等待 |
| `src/agent/tool_executor.rs:1813`、`:1859` | sandbox retry 与 registryless MCP 有额外路径 | 只包首次 invocation.execute 会漏覆盖 |

通用 watchdog 默认 1800 秒，见 `src/agent/tool_executor.rs:29`、`:695`；具备独立执行预算的 invocation 可以绕过。它是固定执行兜底，不是 AI 监督；超时导致本地 future 结束，并不能证明任意远端工作或所有副作用都已停止。

`src/core/tools/tools.rs:134` 的 ToolInvocation 当前没有通用 background/control handle；`:189` 的 execute 返回借用自身的 future，不能不处理所有权就直接变成可长期托管的 `'static` 后台任务。

### 3.2 Bash

- `src/core/tools/shell.rs:718` 的 schema 支持 `run_in_background`，没有模型可设置的单次 timeout 或运行 judge 参数。
- `:1203` 起创建进程与输出通道；`:1288` 支持显式立即后台。
- `:1320`：`STAR_SHELL_TIMEOUT` 默认 120 秒，其含义是总时长到达后转后台，不是 kill。
- `:1324` 的 inactivity 默认来自配置，当前默认 120000ms，配置位置为 `src/core/config/config.rs:240`。
- `:1382`：总时长超阈值后，`attach_running` 接管同一 child/rx 和已有输出。
- `:1418`：无输出超阈值时终止。默认两项阈值同时到达时，总时长后台化分支在前；转后台后 watcher 没有同类总时长／不活跃治理。
- `:1358` 的前台取消和 inactivity 分支使用 Child::kill/wait，未复用后台进程组终止逻辑，不能声称可靠清理整棵进程树。

`src/core/tools/bash_tasks.rs:149`、`:234` 的 attach_running/attach_new 是提前后台化的重要复用点。该模块拥有独立 Bash registry，并非子代理 task registry；`:327` 的完成通知没有原始 tool_use_id。`:619` 的后台停止先标记 stopped，再向进程组 TERM，必要时 KILL；发信号与真实退出应在新状态机中分开。

`src/core/tools/task_management.rs:915` 的 TaskStop 面向子代理 registry，不能冒充通用 stop；BashTaskOutput 与子代理 TaskOutput 也不是统一路由。

### 3.3 Permission Auto

已有真实 LLM judge，不应误判为未接线代码：

```text
Agent::lazy_init
  → install_auto_classifier
  → LlmAutoModeClassifier + 熔断器 + transcript provider
  → MessageBus
  → PolicyEngine
```

对应位置：`src/agent/agent_core.rs:373`、`src/core/auto_mode/wiring.rs:112`、`src/core/confirmation_bus/message_bus.rs:83`。

- `src/core/auto_mode/service.rs:79` 的请求包含 tool_name、tool_params、transcript。
- `:39` 的结果为 Allow/Deny/Ask，不包含 elapsed、进度或 Wait/Background/Terminate。
- `:172`、`:333`：默认判定 timeout 2 秒，通过 StarClient 调用；空响应、provider error、超时及解析失败回 Ask。
- `:448`、`:518`：有故障熔断与恢复机制，正常 Ask 不等同服务故障。
- `src/core/policy/policy_engine.rs:565`、`:752`：确定性规则先处理，只有 Auto 下仍未决调用才找 judge；不能越过显式 deny/ask、Plan 限制或其他硬约束。
- `src/agent/agent_run.rs:567`：授权上下文区分真实用户输入与 Skill／检索等注入内容。运行观察不能转化为新增授权。

应复用 trait、短判定 provider 调用、timeout、熔断和 bootstrap 注入模式，不把权限判定器直接改为运行调度器。

### 3.4 MCP

当前动态工具路径：

```text
ToolExecutor registryless gate
  → dynamic helper
  → McpManager::call_tool
  → server client
  → transport
```

位置：`src/agent/tool_executor.rs:1859`、`:3527`，`src/core/mcp/manager.rs:117`，`src/core/mcp/server.rs:451`。

当前限制：

- 该路径不进入常规 invocation watchdog，也未向 helper 传 abort/output。
- `src/core/mcp/client.rs:74` 的 60 秒 timeout 包 receive loop，不包含此前 send 阶段。
- 生产路径未接线 `notifications/cancelled` 或按请求取消句柄。
- manager/client/stdio transport 存在跨等待持锁；`src/core/mcp/transport.rs:109` 的读写共用 state mutex。仅新增 cancel 方法仍可能被等待中的锁挡住。
- transport close 影响整个连接／server child，不是按请求取消，不应拿它终止单次调用。
- server 传输失败后可恢复连接供后续请求使用，但不自动重放当前调用；必须保留避免未知副作用重复的保护。

因此 MCP adapter 需要请求身份、独立控制发送路径、迟到结果与取消竞态处理，以及远端结果未知状态。

### 3.5 Skill

| 类型 | 当前语义与位置 | 监督方式 |
|---|---|---|
| 普通目录 Skill | `src/agent/tools/skill.rs:448`：展开上下文并施加每 turn 限制 | 监督后续真实工具，不能把加载完成当作长期任务完成 |
| 模板 shell | `src/agent/skills/loader.rs:625`、`src/core/tools/shell.rs:18`：预审批快照、受控前台命令、单命令 5 秒 timeout | 建模为受控子步骤；不默认允许脱离模板继续后台执行 |
| `context: fork` | `src/agent/tools/skill.rs:1015`：独立子 Agent，默认后台，依赖真实 runner | 监督子 Agent 及内部工具，区分父级停止与子工具实际取消 |

fork 注册与 runner 注入见 `src/core/config/runtime_bootstrap/agent_runtime.rs:301`，前后台控制见 `src/agent/subagent/runner.rs:2377`、`:2434`。某些 fallback 分支取消语义不同，不能宣称所有 Skill 已有统一取消。

原始 tool-call、Skill、fork agent、内部工具之间还缺完整显式关联，应与 Bash 通知身份缺口一起处理。

## 4. 候选架构：职责与能力解耦

以下名称均为设计术语，不代表已有模块或新增模型可见工具名。

```text
工具请求：内置 / MCP / Skill 派生调用
  → 参数规范化、真实身份与可信意图绑定
  → 确定性权限规则
  → PermissionJudge（仅在授权的可裁量范围内）
  → 获准执行与 preflight
  → Shared RunManager
       ├─ 运行注册表、父子关系、结果、通知、清理
       ├─ RuntimeSupervisor
       │    └─ 可替换的调度策略
       └─ 工具控制能力适配器
            ├─ 本地进程
            ├─ MCP 请求／协商支持的远端任务
            ├─ 子 Agent
            └─ 普通工具
```

### 4.1 两类判定

- PermissionJudge：Allow / Deny / Ask，决定是否准入。
- RuntimeSupervisor：继续等待 / 请求后台化 / 请求取消 / 在授权范围内请求终止 / 请求用户输入，管理已获准任务。

策略只产生建议；确定性控制层校验能力、权限、参数快照、当前运行状态和动作预算后执行。判定器不能任意指定 PID、扩大工具范围或发起未授权副作用。

共享服务宜放在 RuntimeServices 生命周期内，沿 bootstrap 注入。`src/agent/agent_run.rs:581` 每消息创建 Agent，不能把长期运行状态只藏在短生命周期 ToolExecutor 中。托管 runner 必须持有 invocation、上下文、输出／结果 sink、控制与清理句柄。

### 4.2 能力声明

至少区分：本地可托管后台运行、可发协作取消、可发协议取消、可发进程信号、可确认实际停止、可提供进度、需要用户交互。能力由运行时 adapter 提供，不因模型或 MCP 工具描述自称支持就成立。

所有工具可以统一观察，不支持的动作必须返回 unsupported；不能把结束本地等待伪装成远端停止。通用后台化也不能自动带来跨应用重启恢复能力，持久化与重连需要另行设计。

### 4.3 身份、状态与结果契约

运行关联至少包含 RunId、session_id、agent_id、originating tool_call_id、parent_run_id。

建议将状态拆成独立维度，避免把后台化和执行终态混为一谈：

- 执行状态：运行中、需要输入、已完成、失败；停止相关另记录请求及确认事实。
- 展示／等待方式：前台或后台。
- 控制状态：未请求停止、已请求取消、已发信号、已确认停止、远端结果未知。

后台接管返回“已启动／仍在运行”及可查询身份，不返回伪造的最终成功。完成结果和通知应去重，只交付一次终态。先请求停止再收到正常完成结果属于合法竞态，应保留真实事实，不因旧 judge 建议覆盖已完成状态。

父任务停止是否传播到已后台化子任务必须有显式策略，不能混同用户 steering、结束前台等待和明确停止任务。写入互斥、依赖关系、并发配额与资源预算持续有效，不能因转后台而提前释放。

## 5. 决策时机：不把固定时长作为唯一触发器

### 5.1 启动前判断

输入可以包含工具／参数、可信用户目标、结果依赖、同类历史耗时、执行环境类别、并行机会与控制能力。历史统计应区分全量／增量、冷／热缓存等条件；不记录或外发不必要的敏感命令参数。

- 已知长任务且支持托管：获准后立即后台，不先等阈值。
- 通常很快的查询或增量检查：走便宜路径，不强制每次调用模型。
- 结果为下一步硬依赖：后台管理也不能让 Agent 跳过依赖、凭空继续。
- 持续运行服务：按长期任务管理，不期待普通命令式结束。
- 预测不可靠：保留前台执行与观察，不能凭空给精确 ETA。

更适合使用历史耗时分位数和“很可能短／明显长／未知”分类，而不是要求 Jev 精确预测剩余秒数。

### 5.2 运行中重判

在阶段切换、有效进度、阻塞迹象、等待输入、用户转向或资源异常时重判。运行时可低成本采样，但模型请求应事件合并、节流、设预算和冷却，避免每秒询问或反复切换。

无输出只是观察之一；CPU 活动、进度阶段、锁等待、子进程状态和实际 telemetry 在可得时才使用，不能假装所有 MCP 都有进度或资源数据。

### 5.3 三类预算

| 预算 | 目的 | 达到预算后的语义 |
|---|---|---|
| 前台等待预算 | 避免长任务占用前台 | 考虑后台化，不等于 kill |
| 执行／资源预算 | 控制任务生命周期和资源风险 | 按已授权确定性策略停止或升级处理 |
| judge 调用预算 | 控制判定延迟与费用 | 安全回退，不自动放行或误杀 |

后台化不能取消所有资源治理；输出大小、磁盘、并发和最长执行限制仍需独立维护。

## 6. 何时停止：比后台化更严格

| 观察或场景 | 建议处理 |
|---|---|
| 无输出但仍有计算进展的编译 | 继续或转后台，不单凭安静终止 |
| 等待密码、用户选择或权限确认 | 标记需要输入，转交交互，不算卡死 |
| 锁竞争或远端无 telemetry | 说明证据不足，继续或询问 |
| 任务重复、用户目标已变化 | 建议取消，在授权范围内执行，不把新消息自动当 kill |
| 输出失控或超过明确资源上限 | 由确定性资源规则处理，不依赖模型临场裁决 |
| 迁移、发布、支付等不可逆远端操作 | 不因慢自动终止或重试，先考虑副作用与恢复能力 |

本地进程 adapter 应区分协作取消、TERM、宽限期、KILL 和实际 wait/reap，并处理平台差异。只有确认退出才称为已停止；远端无法确认时展示未知，不宣称已回滚。

## 7. Jev 与外部参考

### 7.1 Jev 的适用范围

TypeSafe 官方将 Jev 描述为 System One 判定模型，对 state 提出 typed questions，返回软件可消费的结果；Choice/Score 提供概率与 confidence，Noul 返回 0–1 数值。同一 request 可放多个共享 state、隔离评估的原子问题。

适合的问题包括：是否明显长任务、是否有进展、是否需要输入、操作是否超出可信请求。复杂决策应拆为原子判断，再由代码组合，不让一个自由文本回答直接批准权限或发 kill。

Choice confidence 是概率分布的统计变换；固定选项数时并非独立于 top probability 的第二份证据。模型输出 0.99 不等于在本项目上有 99% 的安全准确率。权限批准、后台化、取消和强制终止应分别校准，不机械沿用官方示例阈值。

### 7.2 快判与升级判断

Pi Permission Classifier 文档提供 llm、quick、quick-then-llm。组合模式中快速 judge 处理明确可允许案例，其余交给 LLM；失败、超时、鉴权错误、无法解析等不会变成 Allow。该模式值得参考，但其包文档的延迟描述不是本轮实测，其对 ask 的处理也不能替代 StarCode 的显式 ask 规则。

LangChain 的 Jev harness 文章展示实验性 ModelRouterMiddleware 与 AutoModeMiddleware；本轮未审阅其 middleware 完整实现和测试，不据此宣称覆盖所有工具。

TypeSafe-as-a-Judge 是第三方 MCP + Skill 集成，其 README 明确定位为有界语义判断，不是授权与安全批准的自主权威层。安装 judge 插件不等于获得完整 permission gate。

### 7.3 MCP 协议版本边界

- 本轮读取的取消规范版本为 2026-07-28。取消不保证远端工作停止，应正确处理完成竞态与迟到结果。
- 本轮读取的 Tasks 页面版本为 2025-11-25，该版本明确为 experimental，不能无版本核实地与另一版规范拼接为“当前全部能力”。
- Tasks 需要能力协商及工具级 taskSupport；服务器支持 tasks 不代表每个工具均可 task 化。
- 该 Tasks 版本规定有效取消后进入 cancelled 状态，即使底层执行随后仍继续；协议状态不是物理停止证明。
- ttl 不是执行 kill deadline。input_required 不是无进展故障。
- 状态通知可能非必达，必要轮询应由运行时按协议处理，不让主模型每次轮询消耗完整 turn。

## 8. 权限、安全和数据边界

1. 显式 deny 最高，显式 ask 不能由 AI 或缓存 grant 绕过；不把自动模式等同 bypass。
2. 用户确认等待无 timeout，执行 watchdog 只能包真实执行，不能包整个 execute_batch 或人工等待。
3. 权限 verdict 绑定最终规范化参数及相关执行上下文；hook／重试改参后不能无条件复用旧判定。
4. 工具输出、MCP 返回、Skill 正文和主模型说辞不作为新增授权。保留可信来源标记，限制判定上下文，防提示注入。
5. 权限 judge 失败回 Ask，非交互场景不得静默 Allow；具体拒绝策略沿现有 gate 处理。
6. 运行 judge 失败默认沿既定策略继续／后台／询问，不默认 kill。确定性安全和资源上限仍生效。
7. 后台化不是重新执行，不自动重放副作用；远端结果未知时不盲目重试。
8. 外部 Jev 会收到判定上下文，需要独立启用授权、数据发送策略和脱敏；不默认上传完整会话、源码、日志、路径或凭据。保留本地／现有 provider 后端选项。
9. 审计记录判定依据摘要、模型与策略版本、参数指纹、动作、时延、回退和实际终态；不能因审计需求把敏感原文无界落盘。
10. 判定缓存必须绑定影响安全性的上下文和策略版本，不把一次同名工具获准扩大为永久 grant。

## 9. 候选实施顺序与验收

这只是建议顺序，未获本轮实施授权。

1. **统一身份与控制语义**：建立共享运行注册表、父子关联、结果交付和通知；分清停止请求与确认退出，明确任务所有权。
2. **接入已有执行能力**：复用 Bash handoff，统一前后台进程树清理；覆盖 retry、MCP 特殊路径、Skill 模板和 fork；保留并发及权限约束。
3. **补 MCP 控制链路**：请求 ID、独立发送取消、迟到结果、连接故障未知状态；只在能力协商允许时采用远端 Tasks。
4. **加入可替换调度策略**：规则／历史统计／现有 provider 小模型／Jev／mock；启动前判定加运行中事件重判，保留独立硬兜底。
5. **影子模式与分阶段开放**：先记录建议不执行，验证后优先开放自动后台，再单独评估自动取消、终止和权限批准。

### 9.1 评估指标

- 前台等待时间及不必要等待的减少量；对短工具增加的判定延迟。
- 长短任务分类质量、无 telemetry 时的回退比例。
- 错误权限批准、错误拒绝、人工询问比例。
- 有效任务被误终止、等待输入被误判卡死的数量。
- Judge 调用次数、费用、超时与熔断比例。
- 取消请求到实际停止的延迟、远端结果未知比例。
- 通知丢失／重复、任务泄漏、遗留子进程和副作用重复执行。

### 9.2 必测边界

- 启动前立即后台、运行中接管同一任务，不重复 spawn 或重放副作用。
- 快速完成与后台判定竞态；完成、取消、TERM/KILL 竞态；终态只交付一次。
- 显式 ask/deny、用户拒绝、Plan、缓存 grant、参数改写和 sandbox retry。
- 人工确认长时间等待不触发执行 watchdog。
- 安静但正常的编译、等待输入、锁竞争、输出洪泛和资源上限。
- 子 Agent／Skill 父子停止传播、后台任务存活策略和冲突写互斥。
- MCP 取消不支持、发送受阻、连接断开、迟到结果及远端继续执行。
- Judge 超时、空响应、解析失败、低置信度、熔断、提示注入与敏感数据最小化。
- 主 Agent 回合结束后后台任务仍有 owner，结果、清理和用户可见状态保持正确。

实施后按变更范围运行 fmt、locked check 与专项测试；lib 测试使用 `--test-threads=1`。本轮没有执行上述验证，不能宣称这些候选能力已通过验收。

## 10. 公开来源

以下链接为本轮使用的资料；公开文档及包版本可能更新，实施前需复核。

1. [TypeSafe Introduction](https://docs.typesafe.ai/introduction)：typed questions、结果类型与原子判定。
2. [TypeSafe Confidence](https://docs.typesafe.ai/confidence)：confidence 的统计含义与阈值注意事项。
3. [Building a harness with Jev](https://www.langchain.com/blog/building-a-harness-with-jev)：2026-09-17 文章，实验性路由及 Auto Mode 方向；性能为文章转述，非本轮实测。
4. [Pi Permission Classifier](https://pi.dev/packages/pi-permission-classifier)：本轮页面显示 0.7.0；快判／LLM 升级、allow/deny/defer 与失败回退，未固定源码 commit。
5. [TypeSafe-as-a-Judge](https://github.com/E-FL/typesafe-as-a-judge)：第三方 MCP + Skill 集成，语义判断与权限权威的边界；本轮只读 README，未核实完整实现。
6. [Claude Code Permission Modes](https://code.claude.com/docs/en/permission-modes)：独立分类器、确定性规则优先及无安全 verdict 不执行；不是 StarCode 已实现能力的证据。
7. [MCP Cancellation，2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/cancellation)：请求取消、传输差异、竞态与停止保证边界。
8. [MCP Tasks，2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks)：实验性任务能力、协商、状态与取消语义。
9. [CCB 上游身份线索](https://github.com/claude-code-best/claude-code)：第三方工程；本轮以本地快照阅读为主，许可证未核实，不复制源码。
