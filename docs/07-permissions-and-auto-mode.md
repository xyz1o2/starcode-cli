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

## 7.2 Bash 隔离与敏感文件防护

### 原生沙箱（2026-12-22 接线）

- 默认不启用；通过 `/sandbox on` 或用户/项目 settings 的 `"sandbox": {"enabled": true}` 请求，项目层覆盖用户层。`/sandbox off` 是显式用户操作，不是工具参数或模型输出。
- `Config::session_sandbox` 是会话级共享句柄。worker 经 `StreamMessage::SandboxSession` 交给 UI；新 Bash invocation 读取同一开关。运行中的进程不会因切换开关被重新启动或追溯隔离。
- `ShellToolInvocation::execute_with_supervisor` → `SandboxManager::project_command` → 原生后端 `build_command` → 原有 spawn/流式输出/取消/后台任务管理。原生包装不另建一套输出和超时生命周期。
- Linux 使用 bubblewrap：项目可写、必要系统目录只读，隔离用户/PID/IPC/UTS/网络命名空间并清除 capabilities；macOS 使用 Seatbelt：默认拒绝、按路径子树授权项目写入与必要系统读取、禁止网络。工作目录先 canonicalize，再按路径组件检查是否在项目内。
- 缺少后端、namespace 创建失败、策略阻止或进程失败都保持失败，**不自动改为无沙箱执行**。`dangerously_disable_sandbox=true` 被结构化拒绝，包括后台执行。旧容器配置及自定义 network/filesystem/OpenSandbox 规则不被静默忽略，当前原生路径明确报错。
- 原生 Windows PowerShell 暂不支持；安装 WSL/bwrap 不能改变这一事实。`/sandbox on` 不再假报成功，也不在状态栏绘制过程中探测/启动 WSL。

**范围与限制：**只覆盖 Bash 工具，不覆盖 hooks、`!` 命令、MCP 服务、Skill 动态脚本或所有代理子进程。不是默认全局隔离；不支持联网白名单、额外可写目录、资源限额或完整跨平台隔离。项目内部文件仍可读取，敏感访问的逐次确认是独立的一层；启用沙箱不等于项目密钥不可读。必要系统只读路径内的数据也在可读范围内。Linux/macOS 的真实隔离效果需在对应平台验证，Windows 编译/拒绝测试不能代替该验证。

### 敏感路径逐次确认

公共执行器在策略判断后调用 `agent::sensitive_paths::guard_hit`；命中会覆盖普通 allow 和会话/持久授权，仍走原确认总线。Bash 扫描现在覆盖赋值/选项值（`VAR=.env`、`--config=.env`）、相邻引号拼接（`.e""nv`）与 POSIX 转义；变量和命令替换等无法可靠静态解析的展开保守要求确认，而不是执行命令去推测路径。`cat $(echo .env)` 本来就命中字面 `.env`，不是绕过样例。

这仍是**启发式扫描，不是运行时文件访问监控**。编码路径、外部脚本、解释器、间接 glob 或未知 schema 的 MCP 调用仍可隐藏真实访问；动态展开的保守确认也可能增加误报。模板文件豁免、只读结果缓存及 `STAR_SENSITIVE_FILE_ASK=0` 的既有边界保持不变，不宣称完全消除敏感文件绕过。

## 7.3 Hook 覆盖范围的证据

未编译且无调用方的 `core/hooks/events/` 参考实现已移除，避免把参考枚举误当运行时审计能力。真实注册表是 `core/hooks/store.rs::ManagedHookEvent`；事件还必须具备实际触发点：会话/停止在 `runtime/hooks.rs`，模型与工具在 `agent/hooks.rs`、`agent_loop.rs`、`agent_llm.rs`，子代理在 `agent/subagent/runner.rs`，压缩在 `agent/hooks.rs`。

`types.rs` 及其辅助模块中的参考类型不作为覆盖证据。`ConfigChange`、`InstructionsLoaded`、`CwdChanged`、`FileChanged`、`Elicitation` 等未注册事件仍是缺口，见[未实现项分板](10-implementation-gaps.md)；移除死代码不等于补齐这些事件。

### 参考与验证口径

本地 OpenClaude `@twigpine/openclaude` 0.33.0 快照的 `src/utils/sandbox/sandbox-adapter.ts` 与 `src/tools/BashTool/shouldUseSandbox.ts` 用于核对“配置、真实包装和用户授权逃逸分别验证”的行为。该快照 LICENSE 明确包含专有派生代码，未复制源码；版本来自 package.json，无可核实 commit。本次原生包装依据 StarCode 现有后端独立实现。

回归覆盖共享开关、启动设置拒绝未知规则、模型关闭沙箱被拒、Windows 无后端不启动进程、命令包装策略、敏感赋值/拼接/动态展开，以及 checkpoint 同 session 不同任务上下文的并发隔离。实际检查结果以本次运行输出为准，不沿用历史全绿记录。

2026-12-22 Windows 本地验证：locked all-targets check、fmt 与 diff 检查通过；沙箱 9、敏感路径 7、checkpoint 10、路径边界 1、执行器敏感间接访问拒绝 1、i18n 4 项定向测试通过；doc test 为 0 失败、3 忽略。完整库测试首次运行是 3421 通过、7 失败、7 忽略：未修改的提示词预算与 Windows 搜索路径断言各失败一项，另有 5 项现有 UI 测试缺少 baseline；本轮生成的无关 baseline 已清理，没有放宽断言或批量接受快照。该结果不是全库全绿，也未替代 Linux/macOS 真机隔离验收。
