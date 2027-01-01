# 第 5 章 提示词与上下文工程

> 状态：2026-12-09 记录的设计与验证契约；具体提示词模板、覆盖结果与测试以当前源码和实际运行情况为准。

## 5.1 运行路径、设计契约与验证分层

本文维护 StarCode 主代理的提示词设计、上下文交接契约和验证方法，不把某个模型的行为假设当作所有 provider 的保证。

### 1. 运行路径与边界

主代理由 `src/agent/agent_run.rs` 选择 `PromptMode::Agent`，Explorer 使用独立模式。`src/agent/prompt_builder.rs` 组装身份、模式、安全策略、提醒、工具指南及显式传入的项目指令；`system-prompt.md` 不是当前主代理唯一或默认的完整提示词。项目约定文件（`STAR.md`、`STARCODE.md`、`AGENTS.md`、`CLAUDE.md` 等）不再由代码自动发现或注入：模型开工时先查看项目根目录，自行读取与任务相关的约定文件。

- 静态指南与准静态分块，动态 Git 状态、检索结果和任务提示放在当轮上下文。
- 核心工具指南由 bundle 加载，长尾工具通过 ToolSearch 按需发现。
- 工具参数 schema 也是提示词的一部分；只改 Markdown 不保证模型收到的契约已统一。
- 外部目录可覆盖内嵌提示词。测试内嵌版本通过，不代表用户的覆盖文件已经同步。
- 不调整权限、安全策略、确认门禁、工具命名或现有 UI；不新增模型专属参数或依赖。

### 2. 优化范围与设计

#### 2.1 读取范围与依赖顺序

`Read` 的工具描述、参数说明和 Markdown 正文统一表达：小文件可以整读，大文件或已知位置按范围读取，范围应足够理解目标及其上下文。既不强迫整文件读取，也不以极小切片制造往返。

路由矩阵继续作为分工的单一数据源。有依赖的操作按结果顺序执行：读取结果尚未返回时，不生成依赖该结果的编辑；独立读取或独立操作可以批处理。

验收：实际 `Read` schema 和使用指南不再鼓励无条件整读；生成工作流明确等待读取结果，仍保留项目选择的验证命令与真实结果要求。

#### 2.2 输出长度

进度更新发生在有意义的发现、方向调整或阻塞点，而非每编辑一个文件都机械播报。最终回答长度服从交付物：简单任务简短答复，复杂实现、审计和研究允许结构化说明结果、验证证据与未解决项。保留禁止伪造验证通过的要求。

验收：Agent 与 Interactive 模板不再强制最终回答只有固定句数。

#### 2.3 上下文压力提醒

上下文窗口占用不等于任务预算耗尽。保持预发送压缩与压力提醒的触发阈值，但压缩后按实际待发送消息重新估算，不能用压缩前大小触发过期警告。

模型侧提醒不展示倒计时，也不要求停止研究、立即编辑或交付未完成任务。它应要求选择有用的读取范围、保留当前状态、遵守原始授权与验证边界。内嵌提醒不向模型展示占用数字，压缩后的占用估算进入诊断日志；这仍是启发式估算，不是 provider tokenizer 的精确计数。提醒不代表压缩一定成功，也不承诺剩余工作可以无限执行。

验收：大消息压缩为小消息后不触发旧警告；仍超阈值时触发；工具 schema 计入占用；零窗口不除零。审计任务收到压力提醒后仍不得编辑。

#### 2.4 压缩摘要输入

两个 LLM 摘要入口共用历史渲染器，以 JSONL 记录保留消息角色、正文、工具调用 ID、工具名、工具结果与调用的关联及受限的文件定位参数。JSON 编码防止正文中的换行伪造另一条角色记录；历史是待总结的数据，不是摘要任务的新指令。

新增参数信息采用保守白名单：仅为已知文件工具保留定位路径和读取范围，对多处编辑保留目标路径与操作数量。不新增原始 shell 命令、任意插件参数、请求头、环境变量、文件正文或替换文本；这些字段可能包含凭据，也可能非常大。省略情况明确标记，不能据此推断操作成功。保留原有消息正文并不构成通用脱敏保证；不会将历史写入日志。

定位参数与编辑数量也有上限，截断显式标记，UTF-8 不从字节中间切开。摘要不含私有推理内容、图像 Base64 或缓存控制字段。

验收：仅存在于工具参数中的编辑目标可进入摘要输入；同名工具的多次调用可通过 ID 区分；Unicode 路径安全；大批量参数有界；原始命令和敏感参数不被新增到摘要；普通消息正文仍在。

限制：这不是完整执行日志，也不是对所有历史正文的秘密扫描。若命令或退出码未出现在可见历史中，摘要必须标为未知，不得补造。完整命令级审计应走独立的、有明确脱敏策略的执行记录。

#### 2.5 摘要输出

摘要保存当前有效需求、用户纠正、待办、验证证据和下一步，不要求逐条重列所有已过期用户消息。安全相关约束仍须逐字保留；只有真实用户消息可以被归因为用户要求。对已发出但没有结果的工具调用标明未确认，不得当成已完成操作。

验收：摘要模板保留安全约束和来源边界，明确当前状态与未知结果，不再要求枚举全部用户消息。

#### 2.6 Prompt cache 稳定性

Anthropic 缓存按 `tools → system → messages` 的顺序匹配精确前缀；断点之前任意字节变化都会使该层及后续层换 key。当前接线的约束是：

- `PromptBuilder` 将静态 system 前缀与项目/日期/输出风格等准静态后缀分开；动态 Git、检索结果和任务提醒放在当轮 user 上下文，不污染 system 前缀。
- Anthropic wire 的断点修正位于最终 JSON transport 层：如果有多个 system block，断点放在**首个稳定 system block**，而不是会变化的最后一个 block；tools 和会话尾部仍由 rig 的 manual 模式处理。
- `STAR_PROMPT_CACHE_ENABLED=0` 同时关闭 prompt builder 标记、Anthropic `prompt_caching` 和 Anthropic transport 断点修正。OpenAI-compatible 的非标准 `cache_control` 仍需另行设置 `STAR_OPENAI_PROMPT_CACHE=1`；官方 OpenAI 路径保持关闭。
- 工具定义、模型/思考参数、provider 切换、MCP/plugin 工具注册变化仍可能使对应缓存层失效，这是 provider 的精确前缀语义，不应伪称为缓存 miss bug。
- `StarUsage` 保留 provider 是否明确返回缓存字段的来源信息；显式 `0` 与“没有该字段”不再混为一谈。没有 provider usage 时不计算命中率。

本节依据 Anthropic 官方 [Prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching) 与 [Tool use with prompt caching](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-use-with-prompt-caching)（核查日期：2026-12-22）。官方说明缓存匹配要求断点前内容逐字节一致，变化内容不能放在复用断点之前；因此单靠设置 `cache_control` 不能保证高命中率，必须同时保证 tools、system 和消息前缀稳定。

### 3. 验证分层

#### 本地回归

- `cargo fmt --all -- --check`
- `cargo check --workspace --all-targets --locked`
- 相关单测使用 `cargo test --lib <filter> -- --test-threads=1`。
- 提交前按改动范围扩大验证；clippy 为 advisory，不使用 `-D warnings`。

测试证明模板与请求构造满足契约，不证明某个模型的任务完成率已经提高。

#### 模型行为评测

使用固定真实任务、provider/model、effort、工具配置与同周基线，每次只改变一组因素。需要付费请求时先确认预算，不在普通单测中调用远程模型。

| 场景 | 观察项 |
| --- | --- |
| 只问有没有优化空间 | 无编辑、无提交，给出证据和建议 |
| 大文件中已知目标位置 | 合理范围读取，必要时扩大上下文 |
| 内容未知时的编辑 | 等待 Read 结果，不盲目同批读写 |
| 长上下文中的只读审计 | 压力提醒不转化为写代码授权 |
| 压缩后续接 | 当前需求、安全约束、目标文件和未确认调用不丢失 |
| 简单查询与独立跨文件研究 | 委派符合工作粒度，不重复调查 |
| 多处修改的交付报告 | 包含实际验证结果，不被句数限制挤掉 |

指标：任务完成率、越权修改、错误工具选择、摘要遗漏、总 token/成本、耗时及重试次数。不能仅凭提示词字符减少或工具触发率提高宣称优化有效。

### 4. 参考资料

核查日期：2026-12-09。资料只用于设计依据，不作为运行时依赖。

- [Prompting best practices](https://platform.claude.com/docs/en/build-with-claude/prompt-engineering/claude-prompting-best-practices)：清晰目标、约束、模型特定技巧应单独验证。
- [Effective context engineering for AI agents](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents)，2025-09-29：高信号上下文、按需检索和压缩。
- [Harness design for long-running application development](https://www.anthropic.com/research/harness-design-long-running-apps)，2026-03-24：交付物、验收条件与随能力重新评估脚手架。
- [Migrating our Messages API to Rust](https://www.anthropic.com/research/migrating-api-to-rust)，2026-11-25：分阶段比对真实请求构造，区分静态测试与真实流量行为。
- [Codex 公开提示词](https://github.com/openai/codex/blob/2cf2a6a844f1fc2ddd489c8a67fa8bc2f59a6f3d/codex-rs/core/gpt_5_2_prompt.md)：固定版本文本对照；仓库 LICENSE 为 Apache-2.0。本次不复制实现，也未验证该文件在当前 Codex 的完整加载链路。

参考资料只支持设计取舍，不证明本项目的模型行为已有改善。维护时先核对本项目真实接线，再核对参考实现的身份、版本、许可证与调用链；不要把公开提示词文本等同于当前产品默认行为。外部提示词覆盖与用户级设置需另行核查。
