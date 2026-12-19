# 第 7 章 权限与 Auto 模式

> 状态：2026-12-19 复核。行为约束按当前源码接线维护；分类器不可用时保留本地规则并回退人工确认，headless 拒绝。

## 7.1 Auto 普通项目编辑快路径

### 行为约束

Auto 不等于 bypass，也不要求每次普通源码编辑追加一次分类器请求。普通工作目录内的编辑可本地批准；无法确认安全边界的调用仍交给分类器，分类器不可用时沿用人工确认或 headless 拒绝，绝不静默放行。

本地批准必须满足：
- 工具是 Edit、Write、SmartEdit、NotebookEdit 或 MultiEdit；路径有效。MultiEdit 的每个目标都必须通过检查。
- 当前代理的实际工作目录已知，目标及解析后的已有祖先都位于该目录内。父目录穿越、符号链接越界、悬空链接和解析失败不走快路径。
- 不写受保护控制目录（如 `.git`、`.claude`、`.star`、`.cargo`）或 shell/包管理配置、密钥文件；系统路径硬拒绝保持不变。
- 显式 ask/deny、本轮工具禁用等仍先于模式放行；批次任一目标命中路径 ask/deny 就生效。

现有 folder_trust 和敏感文件逐次确认仍有独立效力，Auto 快路径不关闭这些门闸。`.star` 和密钥文件的保守排除是 StarCode 的有意收紧，不声称与官方 protected-path 清单逐项相同。

### 实现与接线

`ToolExecutor::pass_gate` / `pass_gate_registryless` 将配置中的 agent_working_dir 经 MessageBus 传给 PolicyEngine；目录不从模型参数读取。隔离 worktree 使用自己的目录，不借用主代理根目录。直接调用策略引擎时，仅使用规则加载时记录的项目目录；没有可信目录就不启用快路径。

`core::policy::project_edit` 负责目标提取、现有祖先解析、边界和受保护路径判断。PolicyEngine 在显式规则之后消费本地批准，剩余动作沿用原分类器链路。settings 路径规则匹配 MultiEdit 时，ask/deny 覆盖任一目标即生效，路径 allow 必须覆盖整个批次。

### 验证要求

回归覆盖普通新文件、绝对/相对路径、多文件混合批次、显式 ask/deny、分类器未安装及 headless、隔离工作目录、受保护路径、目录前缀碰撞、悬空/越界符号链接。执行器测试必须证明真实 Read → Edit 可以无确认执行，不能只验证 helper 返回值。

### 官方与本地参考

核实日期：2026-12-05。官方行为依据：
- https://code.claude.com/docs/en/permission-modes#how-auto-mode-evaluates-actions
- https://code.claude.com/docs/en/permission-modes#protected-paths
- https://www.anthropic.com/research/claude-code-auto-mode （2026-03-25）

官方启用 server-side classifier review 的会话仍需等待服务端审查，且不能把“未收到审查结论”视为允许；StarCode 当前未接入该协议，只对齐客户端快路径，不声称复刻服务端机制。

本地 CCB 快照 `claude-code-best` 2.8.2 在参考副本 `.claude/claude-code-main/src/utils/permissions/permissions.ts` 的分类器入口前复查 acceptEdits 判定，允许则跳过分类请求。它是第三方复原工程，无可核实快照 commit，根目录未确认可自由复用的源码许可证；只研究行为，不复制源码。StarCode 当前 AcceptEdits 是工具名级白名单，不能直接搬作 Auto 的路径授权。
