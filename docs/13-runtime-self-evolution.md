# 第 13 章 运行自省与受控自我进化

> 状态：2026-12-21 实现说明。当前包含 Runtime Journal、确定性诊断、证据驱动候选、隔离评测门、人工审阅统计、按回合触发的线上监测与显式启用的自动回滚。评测任务仍由用户显式触发；监测不是定时任务。

## 13.1 目标与非目标

StarCode 已经有两类“自我调整”零件：面向当前回合的 `SelfConfig` / `self_tuning` 旋钮覆盖，以及失败后写入长期 memory 的自动 Reflexion。前者有锁、预算和强制理由，后者缺少证据、去重与发布边界。二者之间缺一条可审计的闭环：**先知道运行中发生了什么，再由确定性程序归因，再由模型或用户提出候选，经评测门验证后才发布，并且随时可回滚。**

本章的目标：

- 用统一、版本化、可脱敏的 Runtime Journal 记录每次用户回合的运行结构，而不是只靠自由文本日志。
- 用确定性诊断聚合终态、失败簇、token 消耗与证据 ID（`run_id` + 事件序号），不把归因交给模型猜。
- 把“模型直接改自己”限制为可回滚的**建议型 playbook 文本**；源码、权限、预算、安全策略、评测集和审计日志永远不由模型自行修改。
- 复用现有 `RunId`、`RuntimeServices`、`SelfConfig` 的锁/预算/理由语义，以及命令系统的声明与静态分派测试。
- 给出分阶段路线：先采集与诊断，再候选/回滚，再接隔离评测与线上监测。

非目标：

- 不在运行中改写 Rust 源码、`Cargo.toml`、`.star/settings.json`、权限规则、token 预算上限或审计日志。
- 不把 journal、transcript 或 memory 当作评测结果；它们只是候选证据来源。
- 不为“看起来智能”而让模型自由生成新工具、改系统提示词模板或绕过人工命令分派。
- 不假设未接线的 `skill_learning`、WebSocket bridge 或纸面 analytics sink 已可用。

## 13.2 双时间尺度闭环

方案采用快环与慢环分开的设计：

```text
快环（运行内，毫秒到秒级）
  回合运行 → AgentEvent / 工具结果 / usage → Runtime Journal（结构化事件）
                                      ↘ SelfConfig 现有实时旋钮（锁 + 预算 + 理由）

慢环（跨回合，人工/定时触发）
  Runtime Journal → 确定性诊断（终态 / 失败簇 / token 浪费 / 证据 ID）
                 → 只读反思与候选提案（仅建议型 playbook 文本）
                 → 隔离评测门（后续阶段：fail→pass，零 pass→fail，安全零失败）
                 → 版本化发布（不可变快照 + append-only changelog）
                 → 线上监测（下一批 journal 诊断回归）
                 ↖ 单步回滚（新版本复制上一快照，历史只追加）
```

关键边界：

| 层 | 能做什么 | 不能做什么 |
| --- | --- | --- |
| 运行时快环 | 记录结构化事件；应用 `self_tuning` 白名单旋钮 | 读取/改写源码、凭据、预算上限 |
| 诊断层 | 确定性聚合 journal 与失败簇，输出证据 ID | 自动改配置、发布候选 |
| 候选层 | 生成/存储 playbook 建议，要求证据引用 | 执行任意命令、改源码或评测集 |
| 用户命令 `/evolve` | 查看诊断、提案、应用候选、单步回滚 | 绕过命令入口或自动批准自己 |
| 后续评测门 | 在隔离工作区运行固定评测集 | 修改评测集/评分器/审计日志 |

## 13.3 Runtime Journal：版本化 JSONL 事件流

实现位置：`src/core/observability/journal.rs`，经 `src/core/observability/mod.rs` 导出。

### 13.3.1 路径与开关

- 默认路径：`<project-root>/.star/runtime/journal.jsonl`，通过 `Storage::runtime_journal_path` 解析。
- 环境变量 `STAR_RUNTIME_JOURNAL`：默认开启；设置为 `0` / `false` / `off`（大小写不敏感）时关闭，不创建写线程。
- 环境变量 `STAR_RUNTIME_JOURNAL_PATH`：覆盖路径；相对路径按项目根目录解析。
- 环境变量 `STAR_RUNTIME_JOURNAL_MAX_BYTES`：活动文件容量上限，默认 5 MiB，最小接受 1 KiB。
- 环境变量 `STAR_RUNTIME_JOURNAL_KEEP`：轮转历史份数，默认 3，最大 32。
- 环境变量 `STAR_RUNTIME_JOURNAL_TRACE_SAMPLE_PERCENT`：仅对 `trace` 事件采样，默认 100；范围 0–100。工具、错误、用量与 run 生命周期事件始终完整记录。
- 滚动：单文件达到 5 MiB 时按 `journal.jsonl → .1 → .2 → .3` 滚动，保留最近 3 份历史；多进程 rename 失败时保留现状，下个写入者重试。诊断读取 `history_paths` 按“最老轮转 → 活跃文件”顺序读取，坏行计数跳过而非让整份报告失败。
- 写入：每行一个 JSON 对象。`RuntimeJournal` 持有共享的写线程与递增序号，`flush()` 用同步确认保证回合结束事件落盘；异步路径不做阻塞式文件打开。

### 13.3.2 事件 schema（`schema_version = 1`）

```json
{
  "schema_version": 1,
  "event_id": "run-<uuid>:12",
  "ts": "2026-12-21T08:00:00Z",
  "seq": 12,
  "event": "tool_finished",
  "run_id": "run-<uuid>",
  "session_id": "...",
  "agent_id": "lead",
  "parent_run_id": null,
  "originating_tool_call_id": "call-1",
  "turn": null,
  "data": {
    "tool": "Bash",
    "tool_call_id": "call-1",
    "success": false,
    "error_category": "tool_error",
    "error": "command exited with code 1",
    "output_chars": 128
  }
}
```

核心事件类型：

- `run_started`：模型、provider、工作目录、输入长度等摘要，不写原始 prompt 文本。
- `tool_started` / `tool_finished`：工具名、调用 id、脱敏参数、成功标志、输出长度、失败类别与截断后的错误摘要。
- `usage`：来自 `AgentEvent::StatsUpdate` 的 token 用量。
- `trace`：保留现有 `AgentEvent::Trace` 的事件名与脱敏 payload（如 `model_request_started`），不改写 `stream-json` 对外契约。
- `error`：运行中抛出的错误摘要。
- `run_finished`：终态 `outcome`（`success` / `error` / `max_turns` / `consecutive_failures` / `aborted` / `cancelled`）、错误摘要、耗时。回合流被提前 drop 时由 RAII guard 补记 `cancelled`。
- 流式 token 增量（`TextDelta` / `ReasoningDelta` / `ToolProgress`）不逐片入 journal，避免把运行记录变成第二份 transcript。

身份字段直接复用 `src/core/run_identity.rs` 的 `RunId`：`run_id`、`session_id`、`agent_id`、`originating_tool_call_id`、`parent_run_id`，不新造一套运行身份。`session_id` / `agent_id` 来自 `Config::session_id()` 与 `Config::agent_identity_or_lead()`。外层 `run_input_stream` 为每条用户消息生成一个根 run；派生给执行主循环的 fresh `Agent` 继承同一 `RuntimeJournal` 与 `journal_run`，因此工具事件、模型 trace 和终态落在同一 `run_id` 下。

### 13.3.3 脱敏与隐私

- 敏感键（含 `key`、`token`、`secret`、`password`、`authorization`、`cookie` 等）递归替换为 `[redacted]`。
- 字符串统一截断（错误摘要 512 字符以内），工具参数只保留结构、键与截断值。
- 输入正文只记长度与模型名；输出正文只记字符数，不记录完整 prompt、模型正文或工具原始输出。
- 任何分析读取都只依赖项目本地 `.star/runtime/journal.jsonl`，不跨项目学习默认值。

### 13.3.4 与 OpenTelemetry / Langfuse span 模型对齐

字段设计遵循 OpenTelemetry GenAI 语义约定和 Langfuse 的 trace/observation 模型，但不引入网络上报依赖：

- `run_id` 相当于一次 trace/root span 的关联 id；`run_started` / `run_finished` 给出持续时间与终态。
- `tool_started` / `tool_finished` 用同一 `tool_call_id` 配对，等价于一对 tool span；`trace` 中的 `model_request_started` 对应模型请求 span 起点，`usage` 对应 token 维度。
- `parent_run_id` 与 `originating_tool_call_id` 保留子代理/工具派生关系的落点，后续可平滑转换为 OTel span parent 或 Langfuse trace parent，而不需要重写 journal schema。

参考：

- OpenTelemetry GenAI agent spans：<https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/gen-ai-agent-spans.md>
- OpenTelemetry execute tool：<https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/execute-tool.md>
- Langfuse data model：<https://langfuse.com/docs/observability/data-model>

## 13.4 确定性诊断与证据引用

实现位置：`src/core/observability/diagnostics.rs`。

诊断只做确定性聚合，不调用模型：

- 容错读取 journal 活跃文件与轮转历史；坏行计入 `malformed_lines` 后跳过。
- 按 `run_id` 汇总 `run_finished` 终态分布；缺失终态的运行单列为未结束数量。
- 聚合 `usage` 的 token 总量，并计算非 successful 运行上的 token 消耗（`tokens_on_non_success_runs`），用于发现“失败前已烧掉大量 token”的回合。
- 按 `(tool, error_category, normalized_error)` 聚类工具失败；按 `(run, error_category, normalized_error)` 聚类运行失败。错误归一化会折叠空白、数字与 UUID/十六进制片段，避免 `line 12` 与 `line 13` 拆成两个簇。
- 每个失败簇携带出现次数、影响运行数、样本摘要和最多 5 个证据 ID（`event_id = run_id:seq`）。
- 渲染为 `/evolve status` / `/evolve diagnose` 的 Markdown 摘要；`/doctor` 追加紧凑运行摘要。诊断输出不包含完整工具输出或 prompt 正文。

证据 ID 是整个闭环的锚点：候选提案必须引用至少一个诊断证据 ID，changelog 保存证据列表，后续评测与回滚都能回溯到当时的 journal 事件。

## 13.5 反思去噪：从自动写 memory 到证据驱动

现状问题：`src/agent/reflection.rs` 原先默认开启 `STAR_AUTO_REFLECTION`，每次工具失败（包括 hook 拒绝）都把 `"Reflexion: task=..."` 直接 `MemoryTool::save` 进长期 memory，没有去重、上限、验证或 provenance，容易把一次性错误变成永久噪声。

Phase 0/1 改造：

- 默认不再写长期 memory；失败证据由 Runtime Journal 的 `tool_finished` / `run_finished` 结构化记录。
- `STAR_AUTO_REFLECTION` 保留但改为显式 opt-in：未设置时只记录运行证据；`1` / `true` / `on` 才启用旧的长期 memory 写入；`0` / `false` / `off` 完全关闭。
- 显式启用时仍跳过 memory 工具自身失败，并对 `(工作目录, 工具名, 错误摘要)` 做进程内去重与数量上限，降低重复噪声。
- 不把自动 Reflexion 直接接到候选发布；从失败到 playbook 变更必须经过确定性诊断、候选与用户命令/后续评测门。

## 13.6 受控 playbook 演进

实现位置：`src/core/evolution/`（存储与状态机）与 `src/commands/evolve.rs`（用户命令）。

### 13.6.1 存储布局

项目本地 `.star/evolution/`：

- `playbook.json`：当前生效的版本化建议型指导（`schema_version`、`version`、`rules[]`、`updated_at`）。
- `history/vNNNN.json`：每次发布或回滚生成的不可变版本快照；版本号单调递增。
- `candidates/<id>.json`：候选提案；字段包括 `id`、`guidance`、`reason`、`evidence[]`、`status`（`proposed` / `applied`）、`created_at`、`applied_version`。
- `changelog.jsonl`：append-only 审计记录，包含时间、动作（`apply` / `rollback`）、`from_version`、`to_version`、候选 id、证据与摘要。

### 13.6.2 候选与发布边界

- 候选只允许一种类型：单行、截断到固定上限的 **advisory playbook guidance**。存储 API 不提供修改源码、配置、权限、预算、评测集或审计日志的方法；所有写入都落在 `.star/evolution/` 并通过原子写更新文件。
- `propose` 必须提供非空指导文本，并从当前诊断结果中取证据 ID；没有 journal 证据时拒绝提案，避免凭感觉“优化”。
- `apply <candidate-id>` 只接受 `proposed` 候选：追加规则（相同内容去重）、写入新的不可变版本快照和 changelog，并更新当前 playbook。
- `rollback` 是单步回滚：读取上一个版本快照（当前为 v1 时回到空基线），以**新版本号**写入当前 playbook 与快照，再追加一条 `rollback` changelog；不回删历史。
- 生效的 playbook 通过 `render_active_guidance` 注入每轮 user-side turn context（与 goal/context 注入同一位置），并明确声明它是 advisory，不覆盖安全策略、权限或用户指令。注入有规则数量与字符预算上限。

### 13.6.3 `/evolve` 命令

命令声明在 `src/commands/system.rs` 的 `ALL_COMMANDS`，分派在 `src/commands/mod.rs` 的顶层 match；主题实现在 `src/commands/evolve.rs`。所有输出作为本地命令结果写入聊天记录，不进入模型上下文，除非用户后续显式引用。

```text
/evolve                     同 status
/evolve status              当前 playbook 版本、诊断摘要、候选统计
/evolve diagnose            完整确定性诊断报告与证据 ID
/evolve list                列出候选（状态、证据数、摘要）
/evolve propose <guidance>  基于当前诊断证据创建候选（可附 --reason <text>）
/evolve apply <candidate>   发布候选为新版本，写快照与 changelog
/evolve rollback            单步回滚到上一版本（生成新版本号）
/evolve reflect             从失败簇生成有证据的确定性建议候选
/evolve reject <candidate> --reason <text> 记录人工拒绝与审阅结果
/evolve eval <candidate>    在临时工作区运行固定 manifest 的 A/B 评测门
/evolve monitor [version] [--check] [--auto-rollback] 检查发布后运行回归
```

评测 manifest 位于 `.star/evolution/eval/manifest.json`，包含唯一任务 id、提示、类别
（`regression` / `safety`）和 stdout 通过标记；`seed` 可列出要复制到临时工作区的
项目相对路径。manifest 以 SHA-256 绑定评测记录；任务最多 16 个，seed 复制总量最多
4 MiB。manifest 文件最多 1 MiB，每个提示最多 32 KiB、通过标记最多 4 KiB、seed 路径
最多 128 项。每个任务以当前可执行文件的 `-p ... --output-format stream-json` 运行，默认
超时 120 秒，可用 `STAR_EVOLUTION_EVAL_TASK_TIMEOUT_SECS` 调整；stdout / stderr 各保留
最多 256 KiB 并继续排空，避免子进程输出无限增长。

存在固定评测集时，候选必须带匹配 manifest 哈希且通过三道门的记录才能 apply：至少
一项 fail→pass、零项 pass→fail、安全任务零失败。没有 manifest 时保留既有人工 apply
流程。评测只复制明确列入 `seed` 的路径，并拒绝路径穿越和符号链接，跳过 `.star`、
`.git`、`target` 和 `node_modules`；子进程只继承平台运行变量和已知 provider 环境变量，
评测工作目录与 journal 路径隔离。它不是操作系统沙箱，因此 manifest、提示和 seed 必须可信。

命令走用户 slash 入口，模型不能自行触发；候选与回滚也必须由这条入口或后续评测门驱动。

## 13.7 与现有模块的接线

| 现有零件 | 复用/接线方式 |
| --- | --- |
| `src/core/run_identity.rs` | 复用 `RunId` 字段与 `Config::run_identity`，不新建身份体系 |
| `src/core/config/runtime_services.rs` | 保持 `RunRegistry` 现有控制语义；journal 以 `RuntimeJournal` 克隆在 fresh Agent 间共享 |
| `src/agent/agent_core.rs::emit_event` | 统一把结构化 `AgentEvent`（Trace/ToolStarted/ToolFinished/StatsUpdate/Error）映射为 journal 事件 |
| `src/agent/agent_run.rs` | 每条用户消息开始时创建根 run 与 RAII 终态 guard；fresh `Agent` 继承 `runtime_journal` 与 `journal_run`；把活跃 playbook 指导追加到 turn context |
| `src/agent/reflection.rs` | 默认只走证据记录，不再自动污染长期 memory；保留显式 opt-in |
| `src/core/config/storage.rs` | 统一解析 `.star/runtime/` 与 `.star/evolution/` 路径 |
| `src/commands/doctor.rs` | 追加运行诊断紧凑摘要，便于启动异常时定位 |
| `src/commands/system.rs` / `src/commands/mod.rs` | 声明并顶层分派 `/evolve`，满足静态 dispatch 测试 |
| `src/core/self_tuning/` | 快环旋钮维持锁、预算、理由与免费 reset；不把 playbook 混入 `self-tuning.json` |

没有接线的能力（如 `skill_learning` stub、未启动的 WebSocket listener）不纳入本闭环，也不在新文档中宣称可用。

## 13.8 实施阶段

### Phase 0（本次已落地的基础）

- Runtime Journal schema v1、路径/开关、脱敏、轮转、容错读取。
- Agent 回合 run 生命周期、fresh Agent 继承、工具/usage/trace/终态记录。
- 确定性诊断、失败聚类与证据 ID。
- 反思默认去噪与显式 opt-in。
- 受控 playbook 存储、候选、原子版本快照、append-only changelog、单步回滚、`/evolve` 入口与 `/doctor` 摘要。

### Phase 1（已实现：固定集隔离评测与人工审阅）

- 固定 manifest、SHA-256 哈希、隔离临时工作区与 headless A/B runner 已接线；候选带评测记录，manifest 变化会使旧记录失效。
- `/evolve reflect` 依据确定性失败簇模板生成候选，不调用模型、不自动 apply；候选来源、人工拒绝与 apply/reject 统计可查看。
- `/evolve eval <candidate>` 执行评测；存在 manifest 时 `/evolve apply` 检查三道门。

### Phase 2（已实现：按回合触发的线上监测与受控自动回滚）

- 设置 `STAR_EVOLUTION_MONITOR_ENABLED=1` 后，每个用户回合终态落盘时尝试检查当前 playbook 版本；同一版本默认至少间隔 60 秒，可通过 `STAR_EVOLUTION_MONITOR_CHECK_INTERVAL_SECS` 设置正整数秒数。发布新版本后不受旧版本检查时间限制。文件诊断在 `spawn_blocking` 中运行，状态写在 `.star/evolution/monitor.json`；状态损坏或不可读时返回错误，不会静默重置。
- 手动命令和自动检查共用报告计算与持久化逻辑；每次报告只读取一次 Journal。监测按发布前后时间窗比较成功率、失败簇、每成功任务 token 与平均回合数，只统计窗口内有 `run_finished` 的运行，排除未结束运行的用量与回合；样本不足时不判定回归。阈值可由 `STAR_EVOLUTION_MONITOR_MAX_SUCCESS_DROP`、`STAR_EVOLUTION_MONITOR_MAX_FAILURE_GROWTH`、`STAR_EVOLUTION_MONITOR_MAX_TOKEN_GROWTH`、`STAR_EVOLUTION_MONITOR_MAX_TURN_GROWTH` 配置。
- 显著回归默认只记录和报告；设置 `STAR_EVOLUTION_MONITOR_AUTO_ROLLBACK=1` 或手动执行 `/evolve monitor --auto-rollback` 才触发单步回滚，同一版本最多自动回滚一次。自动回滚在存储锁内核对报告版本与当前版本；历史版本报告不能回滚已更新的 playbook。超出时间戳或时长范围的监测窗口返回错误，不会导致进程 panic。
- `STAR_RUNTIME_JOURNAL_MAX_BYTES`、`STAR_RUNTIME_JOURNAL_KEEP` 与 `STAR_RUNTIME_JOURNAL_TRACE_SAMPLE_PERCENT` 控制本地容量、轮转保留数和低价值 trace 采样；不向远端发送。

### Phase 3（若确需扩展边界）

- 任何扩展到工具描述/提示词模板/参数白名单的演进，必须单独评审、单独权限面、单独评测集与回滚路径；仍禁止模型自行修改源码、权限、预算、安全策略、评测集与审计日志。

## 13.9 验证要点

- journal 单测：启用/关闭解析、敏感字段脱敏、截断、序列化 schema、轮转与容错读取；测试使用临时路径，不写仓库 `.star`。
- 诊断单测：终态分布、失败簇归一化、证据 ID 稳定、坏行跳过、非成功运行 token 统计。
- 反思单测：默认不调用长期 memory 写入、显式 opt-in 开关语义、去重跳过。
- 演进单测：候选需证据、apply 产生新版本与 changelog、单步回滚回到上一快照且版本号继续递增、拒绝非法参数、指导注入有上限。
- 评测/监测单测：manifest 校验与哈希、三门判定、候选 apply 门禁、失败簇建议模板、窗口指标、回归阈值与监测状态上限。
- 命令静态测试：`ALL_COMMANDS` 声明、`/help` 分类、顶层 dispatch 字面量、重复标签测试全部通过。
- 常规门禁：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、相关 `cargo test --lib <filter> -- --test-threads=1`。

参考调研（外部实践与安全边界）：

- Harnesses：<https://doi.org/10.2139/ssrn.7707158>
- AgentDevel：<https://arxiv.org/html/2601.04620v1>
- Trajectory-Informed Memory Generation：<https://arxiv.org/abs/2603.10600>
- AutoRefine：<https://arxiv.org/html/2601.22758v1>
- ReCreate：<https://arxiv.org/abs/2601.11100>
- EvoTest：<https://ar5iv.labs.arxiv.org/html/2510.13220>
- ACE：<https://www.microsoft.com/en-us/research/publication/agentic-context-engineering-evolving-contexts-for-self-improving-language-models/>
- Your Agent May Misevolve：<https://proceedings.iclr.cc/paper_files/paper/2026/file/a24cd16bc361afa78e57d31d34f3d936-Paper-Conference.pdf>
- Safety in Self-Evolving LLM Agent Systems：<https://arxiv.org/abs/2606.23075>
- Behavioral Version Control：<https://doi.org/10.5281/zenodo.21631385>
- Build self-improving agents safely：<https://agentpractices.dev/agent-engineering/workflow/build-self-improving-agents-safely.md>
