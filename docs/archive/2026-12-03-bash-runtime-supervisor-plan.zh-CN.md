# Bash 运行监督第一阶段实施计划

日期：2026-12-03。依据：[调研](2026-12-03-tool-runtime-supervisor-research.zh-CN.md)、反方评估和用户的实施授权。

## 目标与发布边界

第一阶段先交付**真实执行路径上的影子判断闭环**，而不是把未解决的并发风险包装成自动后台能力。独立 judge 对已获准运行的 Bash 给出 `wait` / `background` 建议；建议不改变进程、权限、现有超时和调度。默认关闭，显式 `STAR_RUNTIME_SUPERVISOR=shadow` 才请求现有 provider。`off`、缺失和非法值均关闭；故意暂不接受 `auto`。

这不是最终验收：自动提前后台、全工具适配、智能停止与权限 judge 尚未完成。影子阶段用来验证请求成本、失败回退、短任务无额外等待、任务身份和安全边界，之后才能开放动作。

## 设计与文件

1. `src/core/tools/runtime_supervisor.rs`：provider-neutral 的 typed snapshot、能力、决策与 judge trait；LLM adapter 复用 `StarClient`；单次 2 秒预算、每次 Bash 最多两次判断。只允许等待／后台建议，无权限批准或 kill 类型。
2. `src/core/tools/shell.rs`：在真实 `ToolInvocation::execute`（权限门之后）异步采样。已知构建／测试／安装命令启动后立即判一次，其余命令运行 5 秒后再判；最多再作一次运行中判断。采样阈值不触发控制动作。判断和 stdout/stderr、取消、进程退出并发轮询，不阻塞启动，不等待短任务的 judge 结果，不产生脱离调用生命周期的 judge task。
3. 请求仅含 `phase`、`workload`、`capabilities`、`elapsed_ms`、`idle_ms` 和 `output_bytes` 六个字段；能力限定为可否后台及是否可能有副作用，字节数在 stdout/stderr 解码前累计。**不发送原始命令、目录、stdout/stderr 正文、历史或环境变量**。复用当前调用方客户端，不引入 Jev、独立凭据或跨 provider 模型路由。
4. 工具结果的 `data.runtime_supervisor` 保存模式、尝试次数和已完成判断；文件日志仅写固定枚举和计数，不记录 judge 原始答复。LLM 结果正文不注入主上下文，也不作为授权。
5. `src/core/tools/bash_tasks.rs`：后台交接时就绑定真实 `tool_call_id`，通知继承身份；保留旧 attach API；先发布退出码再发布终态。Shell 的显式后台及既有超时后台都接新接口。
6. `src/core/star_env_registry.rs` / `.star_env_registry.py`：登记可选影子开关与实际消费点。无新增依赖，无配置文件迁移。

## 失败与回退

- 无 client 时不发请求、不生成判断，metadata 记录 `available=false`、`attempts=0`。超时、请求错误、空结果、非法或越界 JSON、后台能力不支持时，回退 `wait`，仅记录固定失败枚举，并停止本次调用的后续采样；不改变现有 Bash 行为。
- 显式后台不再启动额外 judge；取消／完成丢弃未完成 judge future。丢弃本地 future 不宣称服务端请求已取消。
- 原有总时长后台与 inactivity 行为保持不变；尤其不把“安静”当成新 AI kill 依据。现有 inactivity kill 本身不在本阶段重构范围。
- 关闭开关即可退回原执行路径，不留新的后台 supervisor task。

## 后续动作阶段（本阶段不开放）

启用实际 `background` 动作前，必须补齐跨后台生命周期的有副作用工具互斥、依赖结果等待、owner/session 隔离和终态唤醒验证。当前写串行只持续到 invocation 返回，不能证明后台进程与下一次 Edit/Bash 没有冲突。不得用模型的“安全”判断替代这些确定性约束。

MCP adapter 要先具备真实请求身份／取消能力；Skill 应跟随其派生工具或 fork Agent，而不是把加载文本当长期任务。它们不依赖 Bash 命令识别，未来通过 snapshot/judge 契约扩展。权限 judge、自动 kill、历史 ETA、外部 Jev、UI 新控件均为后续独立工作。

## 验证

- 纯 mock：严格 JSON、未知动作拒绝、超时／错误回退、能力拒绝、最大请求数、关闭无请求、短任务不等待、数据最小化。
- 本地 fixture：真实 Bash execute 可到达影子 session；原有输出／退出码保留；显式后台及完成通知身份配对。
- 不发真实收费模型请求，不操作用户项目文件，不通过测试改变进程环境。
- 运行 `cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、单线程相关 lib 测试、环境变量对账测试；有失败则记录原始诊断，不称全绿。

## 实施记录

### 已写入并完成验证

- 已新增 supervisor 契约、严格响应解析、复用 `StarClient` 的 adapter 和调用内 `ShadowSession`，并接入 Bash 执行循环；模式仅接受小写 `shadow`，结果始终标记 `applied=false`。
- 已新增独立 prompt，并在两份环境变量清单登记开关。judge 请求单独指定 `ThinkingEffort::Off`，不修改主请求的全局 effort；这不保证所有兼容 provider 都在服务端关闭思考。
- 已为后台 handle 增加调用来源，在注册／启动 watcher 前绑定；显式后台、既有总时长后台和完成通知已接线。旧 attach API 保留。
- 已写入 supervisor mock 单测，覆盖严格 JSON、预算、采样上限、能力与失败回退、关闭无请求和短调用生命周期。已补充 256／257 字节响应边界、Unknown 工作负载的 4999／5000 ms 运行采样边界，以及 pending 启动判断不被替换、不提前消耗运行采样额度、重复 Started 不重复请求的断言；这些测试均已通过。256 字节仅为本地响应解析上限，不是 provider 输出 token 上限。
- 已写入 adapter 记录替身测试，覆盖真实请求的 snapshot-only 数据边界、无工具／主历史、主请求 Max → judge Off → 主请求 Max 的 effort 隔离、错误脱敏、无 client 与关闭模式。替身截断 provider 调用，不访问网络。
- 已写入五个 Unix Bash helper 回归：后台建议不执行且保留 stdout/stderr/非零退出；短命令丢弃挂起 judge；关闭及无 client 正文保持；取消不被 judge 阻塞；显式后台跳过 judge 并保持 origin → handle → 完成通知身份。短 fixture 通过预置 snapshot 检查执行循环生命周期，**尚不证明真实命令分类到启动采样、5 秒运行中采样或字节统计的完整端到端路径**。
- 已写入后台 attach／通知测试，覆盖新旧入口和退出码发布顺序。通知入队不等于空闲主 Agent 已被唤醒；既有 KillShell 与后代持有输出管道等边界未重构。

### 验证结果（2026-12-03 补跑）

此前受阻的命令已重新执行：

- `cargo check --workspace --all-targets --locked`：通过。
- `cargo test --lib runtime_supervisor --locked -- --test-threads=1`：14 项通过。
- `cargo test --lib shell --locked -- --test-threads=1`：19 项通过。
- `cargo test --lib bash_tasks --locked -- --test-threads=1`：6 项通过；另有一项 UI 测试 `bash_tasks_are_not_labeled_agents` 因未重置 i18n 而失败，已在测试中补 `reset_for_tests()` 修复。
- `rustfmt --edition 2021` 已对 `runtime_supervisor.rs`、`shell.rs`、`bash_tasks.rs` 执行；`cargo fmt --all -- --check` 仍因仓库既存格式漂移未全绿。

已静态核对 `StarClient::chat` → `chat_with_options` → `chat_completion_with_options`：显式调用级 effort 会在请求入口冻结并向内层 client 传递；当前 adapter 不传 model override，并仅构造独立 system prompt 与 snapshot 消息。替身测试已验证 Max → Off → Max 的请求级隔离，但这仍不替代多 provider 运行验证。

当前结论：第一阶段代码已写入并通过编译与专项测试，没有真实模型成本／效果测量。未改变权限配置或绕过分类服务。

自动提前后台、MCP／Skill adapter、AI kill、权限 judge 和跨后台生命周期协调仍未交付。本轮格式化和测试修复未提交；未推送或部署。

### 本轮续作（待最终测试结果确认）

- 已补统一运行身份地基 `src/core/run_identity.rs`：区分停止请求、已发信号、确认退出与远端未知，声明能力由 adapter 提供而非模型自称；`RuntimeServices` 与 `Config` 暴露共享 `RunRegistry`。
- 已把 Bash 后台任务接入 owner-scoped 运行身份：显式后台与超时转后台都绑定发起工具调用 id，`KillShell` 通过共享 helper 请求停止并保留终态通知；前台取消改为复用进程组清理。
- 已把 `TaskStop`、UI Ctrl+C 与运行时停止入口接成同一控制语义：Bash 与 SubAgent 仍用各自注册表，但都先校验 owner，且只返回“已请求停止”，不把信号当终态。
- 已把 `TaskNotification.tool_use_id/run_id` 贯通到 `AgentTaskUpdatePayload` 和 UI 工具记录回绑；BashTask 完成通知可绑定回原 Bash 调用，不再只认名为 `Agent` 的工具。
- 已补调度策略抽象（`provider`/`rule`/`mock`）与两个环境变量登记；仍为 shadow-only，结果保持 `applied=false`，回退 `Wait`。
- 已补权限分类器按调用身份隔离 transcript、MCP stdio 控制发送不等待响应锁的收尾；两者均不改变原有 Allow/Deny/Ask 语义。
