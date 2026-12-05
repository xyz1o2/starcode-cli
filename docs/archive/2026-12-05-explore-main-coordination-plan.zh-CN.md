# Explore / main 协调修复计划与验收

日期：2026-12-05。性质：一次性修复计划与执行记录，不替代 `docs/claude-code-alignment.md` 架构基线。

## 目标与证据

Explore 已通过 `StarAgentRunner` → `StarAgent::process_user_message_stream` → `Agent::run_input_stream` → `run_agentic_loop` 共用 main 的执行核心。本轮不重写循环，只修调用级策略与生命周期交接。

已核查问题：

1. `agent_tool_process.rs::execute_tool_calls_in_loop` 对所有任务累计只读轮次，默认五轮后注入要求 Edit/Write 的 `agent.exploration.limit`，与 Explore 的只读工具白名单冲突。
2. `agent_core.rs::wait_for_background_subagents` 只等待任务通知、abort 或超时；steering 已入队却不能唤醒 main。`StarAgent::set_steering_signal` 原本仅保存信号，未接到实际循环。
3. `runtime/session.rs` 的 Abort 在流排空前发送 Done；`streaming_session.rs` 随后关闭请求接收，慢清理期间的子任务停止也只能排队。
4. runner 直接终态和 main 消费通知后的终态重复更新 UI：具体失败原因会被通用 Failed 覆盖；增量助手正文和完整 entries 回放会重复追加。

参考来源为 `.study/study_or_copy_projects/claude-code-main/`：README/manifest 标明第三方 CCB 复原工程，package 版本 2.8.2，无可确认 git commit；根许可证不明确，不复制源码。已确认 `packages/builtin-tools/src/tools/AgentTool/runAgent.ts:776` 与 main 共用 query，`AgentTool.tsx:709` 按参数/定义选择后台，`src/utils/messageQueueManager.ts:123` 区分用户输入与任务通知优先级。仅借鉴共享循环、显式取消边界、结果更新幂等的行为，不把此快照视为官方规范。

## 保持的行为和有意差异

- 保留 Explore 默认后台及显式 `background: false`，不在本次修复中改变产品默认值。
- 保留专用搜索 prompt 和工具白名单，不开放 Bash、Edit、Write，不降低权限门禁。
- main 的取消不隐式杀掉独立后台任务；子任务停止仍使用定向 stop。
- Esc 返回详情、取消 main、停止子任务是不同操作；不引入 paused 状态。resume 仍是读取快照、新建运行，不承诺恢复原 HTTP 流。
- steering 仍发给 main，不自动广播给 Explore；唤醒后由 main 决定调度。后台等待不得吞掉用户补充。
- 保持 stream-json 事件名称和 Done 的外部形状，调整的是 Done 发布时间而非协议字段。

## 实施顺序

### A. 分离只读任务的催促策略

提取可测的探索收敛逻辑。Explore 超过只读轮次阈值时只能收到“按已收集证据汇报、明确未知、必要时继续定向检索”的任务适配提醒，不能要求编辑。普通编辑型 main 保留既有策略；文案在两份 i18n 字典维护。测试验证 Explore 不收到 Edit/Write 指令、主编辑策略未退化。

### B. 后台等待接入 steering 唤醒

让实际 Agent 持有并继承 Notify，等待同时检查 steering 队列和通知信号，避免入队先于订阅的丢唤醒与空信号自旋。新增明确的等待结果用于继续下一 provider turn；不在等待层消费用户输入，仍由循环 turn 边界 drain。补测“先入队”和“等待中入队”，不调用真实模型。

### C. 取消与收尾一致

Abort 只请求取消并进入收尾，不提前宣布 Done。流排空/上下文交回后统一结束；清理期间仍允许处理确认、定向停止及其他安全控制请求。新普通输入保持现有排队/steering 语义，不能启动重叠 main turn。补测取消后 Done 时序及收尾期间控制请求。

### D. UI 结果合并幂等

明确进度增量和完整 transcript 快照的区别，通过显式载荷语义或稳定条目标识合并，不按文本内容盲目去重（同文不同事件应保留）。终态重放不得覆盖具体失败原因；只更新缺失统计、耗时或合法结果。补测“增量正文→完整终态快照”、重复快照、相同正文不同条目，以及“具体错误→通知终态”。

## 验收与验证

- 新测试就近放在 src 的 tests 中，lib 测试使用 `--test-threads=1`。
- 覆盖启动、运行中转向、取消收尾、成功/失败的双路终态更新，使用本地状态和模拟流，不发真实计费模型请求。
- 运行定向测试、i18n 四类一致性测试、`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`；条件允许再跑串行完整 lib 测试。
- 不自动接受 UI 快照；无视觉变更不更新 baseline。不提交、推送或运行参考工程脚本。

## 执行记录

- 开工前工作区干净；研究阶段现有 runner 测试 29 passed、agent core 测试 8 passed。这是基线，不代替修复后的验证。
- 本计划在代码修改之前落盘。

### 已落地实现

- A：`agent_tool_process.rs::read_only_turn_nudge` 为 Explore 选择证据收敛文案；跳过与分段阅读冲突的编辑型 repeated-read 催促。普通 main 的原策略保持不变。新增中英词典 key：`agent.exploration.readonly_limit`。
- B：`StarAgent` → inner Agent → fresh loop 逐层传递 steering Notify；等待层优先检查 abort、steering 队列与当前身份邮箱，`GotInput` 返回循环 turn 边界，不提前消费消息或放弃子任务。steering 立即唤醒，邮箱保留 500ms 轮询兜底；空许可不触发空 provider turn。
- D：任务更新新增显式 `sub_entries_is_snapshot`，旧载荷缺省仍为增量。通知中的非空累计 transcript 作为快照替换；同文不同事件不去重；显式空快照可清空，但失败通知无 entries 时保留已有证据。终态重放保留已落定状态、具体失败诊断与累计统计，允许通用 Failed 被实际原因补全。

### 验证进度（完成后汇总最终门禁）

- A/B 定向：agent core 11 passed，Explore 只读策略 1 passed，wrapper signal 接线 1 passed，i18n 一致性 4 passed。
- D 定向：UI stream 85 passed，notification 10 passed，详情 Ctrl+C 定向 stop 1 passed。
- `cargo check --workspace --all-targets --locked` 已执行通过；取消收尾仍在补测，最终修改后会重新验证。
- 全量 fmt 检查发现未修改的既有文件也有格式差异：`src/agent/subagent/progress.rs`、`src/ui/app/logic.rs`、`src/ui/components/status_line/tests.rs`。已用 git diff 确认这三处未修改；不为本次修复批量格式化无关文件。本轮修改文件单独格式化，最终结果另记。
- 首轮新增测试因 `LoopState::new` 的 usize/i32 参数不匹配编译失败，已修正并重跑上述 A/B 测试通过；不将首次失败隐去。
