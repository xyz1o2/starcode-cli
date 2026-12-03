# Bash 运行监督第一阶段实施计划

日期：2026-12-03。依据：[调研](2026-12-03-tool-runtime-supervisor-research.zh-CN.md)、反方评估和用户的实施授权。

## 目标与发布边界

第一阶段先交付**真实执行路径上的影子判断闭环**，而不是把未解决的并发风险包装成自动后台能力。独立 judge 对已获准运行的 Bash 给出 `wait` / `background` 建议；建议不改变进程、权限、现有超时和调度。默认关闭，显式 `STAR_RUNTIME_SUPERVISOR=shadow` 才请求现有 provider。`off`、缺失和非法值均关闭；故意暂不接受 `auto`。

这不是最终验收：自动提前后台、全工具适配、智能停止与权限 judge 尚未完成。影子阶段用来验证请求成本、失败回退、短任务无额外等待、任务身份和安全边界，之后才能开放动作。

## 设计与文件

1. `src/core/tools/runtime_supervisor.rs`：provider-neutral 的 typed snapshot、能力、决策与 judge trait；LLM adapter 复用 `StarClient`；单次 2 秒预算、每次 Bash 最多两次判断。只允许等待／后台建议，无权限批准或 kill 类型。
2. `src/core/tools/shell.rs`：在真实 `ToolInvocation::execute`（权限门之后）异步采样。已知构建／测试／安装命令启动后立即判一次，其余命令运行 5 秒后再判；最多再作一次运行中判断。采样阈值不触发控制动作。判断和 stdout/stderr、取消、进程退出并发轮询，不阻塞启动，不等待短任务的 judge 结果，不产生脱离调用生命周期的 judge task。
3. 请求仅含通用工作负载类别、工具家族、经过时间、输出字节计数和能力。**不发送原始命令、目录、stdout/stderr、历史或环境变量**。复用当前调用方客户端，不引入 Jev、独立凭据或跨 provider 模型路由。
4. 工具结果的 `data.runtime_supervisor` 保存模式、尝试次数和已完成判断；文件日志仅写固定枚举和计数，不记录 judge 原始答复。LLM 结果正文不注入主上下文，也不作为授权。
5. `src/core/tools/bash_tasks.rs`：后台交接时就绑定真实 `tool_call_id`，通知继承身份；保留旧 attach API；先发布退出码再发布终态。Shell 的显式后台及既有超时后台都接新接口。
6. `src/core/star_env_registry.rs` / `.star_env_registry.py`：登记可选影子开关与实际消费点。无新增依赖，无配置文件迁移。

## 失败与回退

- 无 client、超时、请求错误、空结果、非法或越界 JSON：保守 `wait`，仅记录机器可读原因；不改变现有 Bash 行为。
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

计划已落盘；实现与实测结果将在完成后补记。未提交、推送或部署。
