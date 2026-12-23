# MCP 远端工具结果预算与读取凭据

## 作用域与接线

本层只处理 MCP **远端工具调用**的返回，不改变工具名称、远端参数、权限规则或请求取消协议。

- 已注册入口：`Agent::refresh_mcp_tools` 注册 `McpToolWrapper`；执行器在门禁之后用 `set_agent_parent_config` 注入当前调用方 Storage，wrapper 返回前调用 `core::mcp::result_output::prepare_result`。
- 动态入口：`ToolExecutor::execute_mcp_dynamic_tool` 使用执行器当前 Config，而不是共享注册表保存的旧父配置；请求返回并清理运行身份后，由 `finish_mcp_result` 调用同一个准备函数。请求建立阶段的错误也经过结果预算。
- 权限检查始终发生在远端执行之前。结果凭据不是 Read 授权；读取结果文件仍经过正常 Read 权限链。

`McpGetPrompt`、资源管理、工具目录描述等 MCP 管理命令不在本层范围内。

## 小结果与超限判断

内联字符上限复用 `result_budget::default_max_result_size`，默认是 30,000 个 Unicode 字符；已有 `tools.max_result_chars` self-tuning/env 优先级仍生效。本层不新增配置键。

原显示文本与完整结果 JSON 的字符数都不超过上限时，保持原行为：

- 注册 wrapper 返回原文本，`data` 不新增内容。
- 动态工具返回原 JSON，`data` 保留原结果。
- 业务错误仍按 `isError` 处理；协议/传输错误保持失败，不为取回结果而重发远端操作。

任一表示超限时，模型/事件不再携带原始大结果树，只带有界预览与读取凭据。上限包含提示与路径；提示放在正文之前，避免后续 provider 消息级行数预算裁掉末尾文件路径。

## 保存与可读视图

完整原结果或错误诊断保存到当前调用方的 `Storage::tool_outputs_dir()`，即项目/独立工作树自己的 `.star/tool-outputs/`。文件名只含本地 UUID，不含远端名称或参数。该目录作为派生私有材料被 Git 忽略。

- `.json` 是原始结构化数据的权威副本。可用时保留 JSON-RPC 错误的 code、message 和 data。
- `.txt` 是便于 Read 按行取回的视图。普通文本结果解码 `content[].text`；非文本结构化结果/错误诊断使用可读 JSON 视图。已知 image/audio 载荷只保留 JSON，不复制为文本视图。
- 文本副本会清理 NUL，并对超过 1000 字节的行在 UTF-8 边界插入换行，避免 Read 的单行限制使已保存内容不可取回。相关变化由凭据标记；**不得把可读视图当作必须可重新解析的原始 JSON**。
- 原始 JSON 不做这两种文本修改。需要字节/结构准确性时使用 JSON 副本。

内联路径来自已发布的真实文件；未初始化或被覆盖的词典不能抹掉路径。成功正文首先保留至少一条完整地址（有 TXT 时优先 TXT）。显式预算连单个完整地址都容纳不了时，返回 `mcp_output_budget_error`，而不是成功；完整落盘凭据仍保留在 data，可供调用方取回。本层既不默默扩大配置预算，也不靠 data 自动进入模型消息的假设宣称可恢复。小结果不需要读取凭据，仍保持原行为。

## 凭据与错误语义

超限时 `ToolResult.data.mcp_output` 提供：

| 字段 | 含义 |
|---|---|
| `truncated` | 内联原结果被替换为预览 |
| `file_path` | 原始 JSON 路径；未成功完成保存则为 null |
| `text_file_path` | 可读文本路径；没有文本视图或保存失败则为 null |
| `text_view_kind` | decoded_text、json_view、opaque_json 或 unavailable |
| `text_sanitized` / `text_wrapped` | 可读副本是否清理 NUL / 插入长行换行 |
| `inline_limit_chars` | 本次实际内联预算 |
| `text_chars` / `json_chars` / `json_bytes` | 原显示文本与完整 JSON 的尺寸 |
| `remote_result_received` | 是否获得了 MCP 工具结果；false 不表示服务端没有收到或执行请求 |
| `remote_is_error` | 已获得工具结果时的失败状态；未获得结果时为 null |
| `output_error` | 保存不可用、取消、失败或读取地址预算不足的诊断，仅在对应情况下出现 |
| `reference_chars_required` | 地址放不下时所需的最小字符数；用于说明配置预算不足 |

保存失败不回退到大结果内联，也不返回不存在的路径。消息明确说明调用已经返回而完整输出未能保存，不能据此误判为远端没有执行。取消保存同样不等于远端操作停止。

## 原子发布与取消

磁盘操作在 blocking worker 中进行，不跨 await 持同步锁。数据分块写入，文件同步并关闭后才以硬链接创建完整目标；已有文件不能被覆盖。两份文件都完成后才返回凭据。第二份发布失败时，只清理本次成功创建的链接；已存在文件不参与回滚。

外部取消以及等待 future 被丢弃会取消本次子 token，worker 在分块与发布边界协作停止。已成功提交的完整文件可能保留；不会把半写入的文件当作可读结果公开。临时文件清理失败只记录日志，不把已完成发布误报为失败。

新建 Unix 输出目录与文件使用私有权限。已存在的状态/输出目录链接会被拒绝，但本层不是 OS 沙箱，不承诺同权限恶意进程主动更换目录时的隔离。

## 验证入口与剩余边界

`result_output.rs` 的单测覆盖字符/字节、阈值、长行、NUL、并发、旧文件不覆盖、回滚、取消及保存失败。`result_output/tests/live_pipeline.rs` 通过显式子模块接入同一 lib 测试模块，同时被 cargo fmt 遍历：本地回环 MCP HTTP → 真实 Agent → 两种工具执行路径 → JSON/文本落盘 → 正常 Read 回读，同时检查参数、错误状态、事件没有原始大数据，以及读取凭据不能越过 deny。

验证使用独立临时目录与用户配置，lib 测试继续单线程；不调用真实付费模型，也不修改 UI 快照。模型消息断言使用真实的 `llm_facing_content` 取值函数，只通过 cfg(test) 重导出，不扩大生产可见性。32 字符预算在独立子进程启动时设置，不污染测试进程环境。

2026-12-23 实际复验：Windows 21 个 MCP 新测试通过；Linux 另外覆盖目录链接/私有权限与非 UTF-8 路径错误。完整 lib 为 Windows 3369 通过 / 7 忽略、Linux 3454 通过 / 7 忽略，两边 18 个既有集成测试均通过；locked check、6 类 Clippy 门禁、doctest 通过，37 份快照哈希不变。Clippy 仍有既有债务（Windows 283 / 去重 173，Linux 274 / 去重 168）。Windows release、version/help、格式与主机 diff-check 通过；Linux release 和 macOS 未执行。当前 Windows worktree 的 Git 指针不适用于 Linux Git，diff-check 由主机 Git 完成，未改写 Git 元数据。

剩余边界：

- 接收层仍先解析完整 MCP 响应，本层不保证网络解析期间的内存峰值上限。
- 尚无项目输出文件 retention/磁盘配额；不复用旧全局目录清理器。
- 文件系统必须支持硬链接；不支持时明确保存失败，不以覆盖式 rename 降级。
- image/audio 的直接多模态呈现、管理命令输出预算与 MCP 目录 description 限制另行处理。
- 可读视图只解决单行可读性；Read 自身的整体输出限制、offset/limit 和权限仍然有效。
