# 子代理委派：范围、收敛与证据交接

本文约束 StarCode 主代理向子代理派单的方式，以及预算不足时的交接。目标是让子任务可回答、可验收，减少无限扩围和重复搜索；不保证仅靠提示词消除所有模型或工具错误。

## 1. 每次只委派一个可验证的问题

派单至少包含以下内容，写在 `prompt` 或 `scope` 中均可，不要求固定标题：

| 项目 | 要说明的内容 |
| --- | --- |
| 核心问题 | 本次需要回答的一个问题，而不是“权限与取消链路”这样的主题集合 |
| 起点与背景 | 文件、符号或明确的搜索关系；已核实事实、前次尝试和排除项放 `context` |
| 范围与权限 | 包含的关系、排除的独立主题、是否可编辑；范围说明不授予权限 |
| 验收与停止 | 回答到什么程度即可返回；没有发现缺陷也可以交付 |
| 交付 | 已验证事实及 `file:line`、未验证候选、阻塞项和未完成工作 |

普通子代理不继承主会话。不要让任务依赖“上面提到的内容”，也不要重复派发主代理自己正在调查的同一问题。默认自己完成小任务，通常最多同时运行两个子代理；按独立交付物拆分，不按每个文件或搜索词拆分。

**约束的是问题，而不是机械的文件数量。** 可读取证明当前关系所必需的直接依赖；如果需要打开另一条独立调查链，先交回缺失证据与建议扩围，由主代理决定是否继续。`scope` 是模型任务指引，不是文件系统沙箱；不通过字符串关键词猜测任务是否合格，也不把它新增为必填字段，以兼容 prompt 内已完整描述边界的调用。

## 2. 类型与任务匹配

- `explorer`：只读定位代码、追踪构造/注册/调用关系，返回现有行为的证据和未闭合链接；不承担开放式缺陷/安全审计或完整漏洞证明。
- `code_reviewer`：针对明确变更或具体关系做正确性审查，结论必须有触发条件与证据；不得以“必须发现问题”为验收条件。
- `analyzer`：回答聚焦的分析问题。
- `editor` / `general_purpose`：按实际能力处理有边界的修改或多步骤工作；并非所有子代理都只读。

Explore 收到过宽的审查请求时，交回相关入口与待验证问题，不自行完成全仓审计。主代理需要从定位切换到审查时，新建 reviewer 并交接已有证据；`resume` 只能延续原有类型，不能用它改变类型。

## 3. 示例：把主题变成问题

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
停止：当前关系已证明即返回；需要独立调查时交回缺口与扩围理由。
```

不知道入口时，先派一个定位任务，而不是把“从找入口到证明所有漏洞”全部交给 Explore。

“追踪请求执行主链路”“核实工具注册权限边界”若只是 UI 短标题，不能据此判断完整派单是否合格；但不能把它们单独作为任务正文。正文必须限定一个具体关系及停止位置，例如：只核实 `enqueue_user_message` 发出的 `SendMessage` 由哪个 handler 接收，返回发送点与接收点的 `file:line`，到该 handler 为止，不继续进入 provider、取消或工具执行。

Explore 开始搜索前先确认具体问题、起点线索和停止条件；缺失时交回范围缺口与更窄问题，不自行补成端到端调查。只缺入口时，定位入口后交回。大文件先定向搜索符号，再按 `offset` / `limit` 读取相关定义与调用点；除输出被截断或有明确证据缺口外，不先全文读取再重复读取重叠范围。

## 4. 预算与失败语义

- 默认回合上限维持 Explore 12、其他类型 50，不因一次失败自动上调。
- 对总预算至少为 4 轮的子代理，在第 `max_turns - 2` 轮发送一次收敛提醒：包括当前轮在内还有两个可用工具轮次，再下一轮为无工具交接轮。提醒不移除工具、不扩大预算，也不强制提前失败；主代理不接收该提醒。
- 提醒只加入当次 provider request 的副本，不修改已有会话消息或缓存前缀；下轮不重复注入。
- 首条运行说明保持精简，不把简单派单仅因模板膨胀而升级为复杂任务。当前路由器将超过 800 字符的输入判为 Complex，可能额外触发规划请求；普通、fork 与 resume 的短任务均有回归保护。真正较长的任务仍按原路由规则处理。
- 末轮交接及工具总预算耗尽后的交接沿用现有机制：只能总结已收集证据，不执行意外工具调用，部分正文保留，任务仍为失败。
- `Max turns reached` 是回合预算耗尽，不等于墙钟超时，也不是项目有缺陷的证据。任务运行时长本身不能证明失败原因。
- 失败结果中的候选不自动升级为已确认漏洞；工具拒绝/错误、空输出、经过核实的无匹配是不同情况。

主代理收到未完成结果后，先判断缺口是否值得继续：值得时用 `resume` 提交更小的问题，点名剩余证据；不值得时说明限制并停止。不要原样重跑大任务，不要只为了找出一个问题而持续搜索。

### 缺失目标与结果查询

- Agent ID、后台 Bash ID、任务清单 ID 属于不同查询入口：代理结果用 `TaskOutput`，后台 shell 结果用 `BashTaskOutput`，清单元数据用 `TaskGet` / `TaskList`。
- 运行中的子代理等待完成通知；确需回看存储结果时使用工具返回的准确 ID 或路径，不自行拼接输出文件名。查询失败不证明子代理没有输出。
- 文件不存在时先核实工作目录并做一次定向 `Glob`；`Grep` 的搜索根也必须真实存在。定位失败则报告缺口，不重复读取相同缺失路径。
- `NotFound` 的恢复建议按工具类型区分，不再把任务查找失败、命令不存在一律引导到文件搜索；原始错误和失败状态保持可见。

## 5. 实际接线与验证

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

## 6. 参考来源与适配边界

- Anthropic 官方工程文章：[How we built our multi-agent research system](https://www.anthropic.com/research/multi-agent-research-system)（2025-06-13）。委派需包含目标、输出格式、工具/来源指引与清晰边界；研究系统的具体代理数量并非 StarCode 的默认并发配置。
- 本地 `.study/study_or_copy_projects/claude-code-main/`：README 标明为第三方 Claude Code Best（CCB）复原工程，manifest 版本 `2.8.2`，不是官方公开源码。当前未找到根目录 LICENSE，不搬运其源码。
- 只读核实路径：`AgentTool.tsx` 的工具提示入口调用 `getPrompt`；同目录 `prompt.ts` 的 `Writing the prompt` 段强调自包含背景、已知/排除信息与具体任务。仅借鉴公开行为原则，以 Rust 现有 runner、schema 与流式循环独立实现；未运行参考项目或执行其嵌套指令。
