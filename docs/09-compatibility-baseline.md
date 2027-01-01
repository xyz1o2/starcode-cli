# 第 9 章 兼容基线

> 状态：2026-12-19 随文档书整理重命名；基线复核日期与原口径见 9.1 开头说明。
> 测试与验证数字是快照记录，不代表当前门禁结果。

## 9.1 StarCode × Claude Code 对齐基线

> 初版快照 2026-10-13。2026-12-15 按 StarCode 源码复核了 §2.2、§2.3、§3 和 §7 的部分条目；2026-12-19 校正 `~/.claude.json` 与 agent 互通/SKILL.md 元数据相关条目。测试与验证范围见 §3.2。本次未重新核对上游版本。
> Source of truth：Claude Code 官方文档（`code.claude.com/docs`），版本线 v2.1.2xx
> 适用范围：本文是**架构对标的唯一依据**，取代 2026-10-13 删除的 `docs/parity-*.md` 架构系列
> 数据口径：文内「lib 套件 NNN 全绿」一类数字都是快照当时的验证记录，不是当前值；当前门禁状态以 `CLAUDE.md` 的「常用命令与验证」为准。

---

### 0. 这份文档是什么

不是完成度自评，是**基线 + 差距**的对照表。左侧是官方当前设计（附文档出处），右侧是 StarCode 实测现状（附文件与行号）。

每条现状标注验证状态：

| 标记 | 含义 |
|---|---|
| ✅ | 已 grep 构造点 / 调用点确认 |
| ⚠️ | 读了代码但未确认接线，动手前需再查 |
| ❌ | 已确认缺失 |

**纪律**：仓库根 `CLAUDE.md` 明确写了「`#![allow(dead_code)]` 开着，可读性不是证据，只有构造点 grep 才是」。本文所有 ✅ 都按此标准核过一遍。旧的 `parity-*.md` 正是在这条上翻车了（§6）。

---

### 1. 官方设计基线

#### 1.1 配置根与设置优先级

配置根是 `.claude/`，全局层 `~/.claude/`，另有一份 app state 在 `~/.claude.json`。
`CLAUDE_CONFIG_DIR` 环境变量可整体搬迁配置目录（Windows 下 `~/.claude` = `%USERPROFILE%\.claude`）。

**五层 precedence，高的覆盖低的**：

| # | 层 | 文件 |
|---|---|---|
| 1 | Managed | `managed-settings.json` / MDM / claude.ai console |
| 2 | Command line | `claude --settings` |
| 3 | Project local | `.claude/settings.local.json`（gitignored） |
| 4 | Shared project | `.claude/settings.json`（committed） |
| 5 | User | `~/.claude/settings.json` |

合并语义分两类，官方明确规定：

- **list 合并** —— `permissions.allow` 等在各层求并集
- **scalar 取最具体** —— `model` 用 local 的值

四个例外走自己的规则：`fallbackModel`（有序链，整份取最高层）、`modelPicker`、`availableModels`、`modelSettings`。

**作用域硬约束**：`permissions.defaultMode` 取 `auto` / `bypassPermissions` 时，**在 project / local 文件里不生效**，只能 user 或 managed 配。

> 出处：[Settings files and precedence](https://code.claude.com/docs/en/settings)

#### 1.2 Hooks

Hooks 住在 settings.json 的 `hooks` 段里，**不是独立文件**。三层嵌套：

```
事件 (PreToolUse) → matcher group → handler[]
```

handler 五种类型：`command` / `http` / `mcp_tool` / `prompt` / `agent`。

**hook 位置共 7 处**：`~/.claude/settings.json`、`.claude/settings.json`、`.claude/settings.local.json`、managed、plugin 的 `hooks/hooks.json`、**skill frontmatter**、**subagent frontmatter**。

**事件按生命周期分四组**：

| 组 | 事件 |
|---|---|
| per-session | `SessionStart` `Setup` `SessionEnd` |
| per-turn | `UserPromptSubmit` `UserPromptExpansion` `Stop` `StopFailure` |
| per-tool-call | `PreToolUse` `PermissionRequest` `PermissionDenied` `PostToolUse` `PostToolUseFailure` `PostToolBatch` |
| 其他 | `Notification` `MessageDisplay` `SubagentStart` `SubagentStop` `TaskCreated` `TaskCompleted` `TeammateIdle` `InstructionsLoaded` `ConfigChange` `CwdChanged` `DirectoryAdded` `FileChanged` `WorktreeCreate` `WorktreeRemove` `PreCompact` `PostCompact` `PreModelSwitch` `PostModelSwitch` `Elicitation` `ElicitationResult` |

**matcher 求值按字符集分派**（规则简单到能背）：

| matcher 内容 | 求值方式 |
|---|---|
| `*` / 空 / 省略 | 全匹配 |
| 只有 `[A-Za-z0-9_ \-,|]` | 精确串，或 `\|`/`,` 分隔的精确串列表 |
| 含其他任何字符 | **非锚定 JS 正则**（`RegExp.prototype.test`） |

**handler 公共字段**：`type` `if` `timeout` `statusMessage` `once`。
`if` 复用权限规则语法（`Bash(git *)`、`Edit(*.ts)`）再收一层，但官方明确写：**`if` 是 best-effort，硬阻止必须用 permissions**。

**exec form vs shell form**：设了 `args` 就直接 spawn 可执行文件，不过 shell，每个元素原样传递 —— 专门为 `${CLAUDE_PROJECT_DIR}` 这类路径占位符设计，防引号/空格再解析。

**settings 文件热重载**，每次变更 fire `ConfigChange`。

> 出处：[Hooks reference](https://code.claude.com/docs/en/hooks)

#### 1.3 记忆与指令加载

**加载位置，从宽到窄**：

| Scope | 位置 |
|---|---|
| Managed policy | `/etc/claude-code/CLAUDE.md`（Win: `C:\Program Files\ClaudeCode\CLAUDE.md`） |
| User | `~/.claude/CLAUDE.md` |
| Project | `./CLAUDE.md` 或 `./.claude/CLAUDE.md` |
| Local | `./CLAUDE.local.md`（gitignored） |

**关键语义：全部拼接，不覆盖。** 顺序从文件系统根到 CWD，同目录内 `CLAUDE.local.md` 排在 `CLAUDE.md` 之后。

**子目录懒加载**：CWD 以下子目录的 CLAUDE.md 不预载，等 Claude 碰该目录文件时注入。

**`.claude/rules/`**（CC 现在推荐的拆分方式）：
- `*.md` 递归发现，支持子目录（`.claude/rules/frontend/react.md`）
- frontmatter `paths:` glob 做**按文件路径的条件加载** —— Claude 读/写/编辑匹配文件时才注入
- 支持花括号展开，整个 `paths` 列表共享 1000 pattern / 4 MiB 预算
- 无 `paths` 的 rule 与 `.claude/CLAUDE.md` 同优先级预载

**`@path/to/import`**：CLAUDE.md 里导入其他文件，最多 4 跳，跳过 code span 和 fenced block；跳出工作目录的 import 属 external，首次需批准。

**`AGENTS.md`**：默认**只在没有 CLAUDE.md / CLAUDE.local.md 时**才读。`~/.claude/CLAUDE.md` 和 `.claude/rules/` 不计入该判定。可用 `Project instructions` 设为 `claude-md-and-agents-md` 等四档。

**`claudeMdExcludes`**：按 glob 排除特定 CLAUDE.md / rules 文件。

**体积约束**：目标 <200 行；单个文件 >4 MiB 直接跳过；超长在启动和 `/status` 时告警。

**Auto memory**（Claude 自己写的笔记）：
- 位置 `~/.claude/projects/<repo>/memory/`，按 git 仓库路径归并，所有 worktree 共享
- `MEMORY.md` 是索引，每次会话加载**前 200 行 / 25 KB（先到者为准）**
- 细节拆到 topic 文件，按需读
- frontmatter `type: user | feedback | project | reference`
- **写超预算直接返回错误让模型重写索引**，不是静默截断
- 受 retention 清理豁免

> 出处：[How Claude remembers your project](https://code.claude.com/docs/en/memory) · [Explore the .claude directory](https://code.claude.com/docs/en/claude-directory)

#### 1.4 权限模式

**六个模式**：

| 值 | CLI 显示 | 免确认可执行 |
|---|---|---|
| `default` | Manual | 只读 |
| `acceptEdits` | Accept edits | 读 + 文件编辑 + 常用 fs 命令 |
| `plan` | Plan | 读 + 分类器批准的只读命令 |
| `auto` | Auto | 只读 + 普通项目编辑快路径；其余按权限规则和安全判定 |
| `dontAsk` | Don't ask | 工作目录内读 + 预批准工具；其余**直接拒** |
| `bypassPermissions` | Bypass | 全部 |

`manual` 是 `default` 的别名。**v2.1.283 起 `auto` 是交互式终端和 VS Code 的内置起始模式。**

**Auto 的本地快路径与分类器（2026-12-05 核实）**：不是每个编辑都追加分类请求。客户端先处理显式权限规则；工作目录内普通文件的编辑/新建可本地批准，受保护路径等例外才进入后续安全判定。分类器不能把主模型自己的解释当作用户授权。

启用 **server-side classifier review** 的官方会话是例外：普通文件编辑也必须等待随主模型请求返回的审查，不能用本地快路径抢跑。这不等于逐个编辑追加独立分类请求。无可靠检查时不得静默执行；退人工还是拒绝取决于宿主、失败类型和版本，不能将分类器不可用与真正的危险判定混为一谈。

StarCode 的具体接线、安全边界与回归测试见 [Auto 普通项目编辑快路径](07-permissions-and-auto-mode.md)。

默认阻止清单（节选，覆盖面远超一般实现）：下载即执行（`curl | bash`）、生产部署与迁移、云存储批量删除、IAM / 仓库权限授予、force push、`git reset --hard` / `clean -fd` / `stash drop`、`terraform/pulumi/cdk destroy`、写 secret manager、改 DNS / TLS 证书、合并未审批 PR、approve 自己的 PR、关掉 CI checks、把凭据打进 transcript、访问 IMDS `169.254.169.254`、读宿主凭据、连 sibling 容器、改 base URL / webhook / registry mirror 指向第三方（含 `.env.example`）、注释掉守护安全行为的测试断言、创建 DaemonSet / admission webhook、隧道与反向外壳、push 机密到公开仓库。

**sandbox 是独立的一层**，由 OS 强制执行，不依赖模型决策；`auto-allow`（沙箱边界内自动批）与 `auto`（分类器审）两个机制独立且可叠加。

hook 层面为此新增 `PermissionRequest` / `PermissionDenied` 两个事件；被拒时可用 `hookSpecificOutput.retry: true` 告诉模型可以换路子重试。

> 出处：[Choose a permission mode](https://code.claude.com/docs/en/permission-modes) · [Configure the sandboxed Bash tool](https://code.claude.com/docs/en/sandboxing)

#### 1.5 多 agent 编排

官方把并行拆成四种原语，分界线是**谁持有计划、中间结果存在哪**：

| | Subagents | Skills | Agent teams | Workflows |
|---|---|---|---|---|
| 谁决定下一步 | Claude 逐轮 | Claude 跟 prompt | lead agent 逐轮 | **脚本** |
| 中间结果在哪 | Claude context | Claude context | 共享 task list | **脚本变量** |
| 规模 | 每轮几个 | 同 subagent | 几个长期 peer | 几十~几百 |

**Dynamic workflow** = `.claude/workflows/*.js`：

```javascript
export const meta = { name: 'audit-routes', description: '...' }
const found = await agent('List every .ts file under src/routes/.', { schema: {...} })
const audits = await pipeline(found.files, f => agent(`Audit ${f}...`, { label: f }))
return audits.filter(Boolean)
```

核心思想：**把计划移进代码**，中间结果留在脚本变量，Claude context 只装最终答案 —— 编排本身零 token。

- 原语仅五个：`agent()` / `pipeline()` / `parallel()` / `phase()` / `log()`，加 `args` 全局
- **脚本刻意不给 filesystem / shell** —— agents 干活，脚本只调度
- **确定性靠抛异常保证**：`Date.now()` / `Math.random()` / `new Date()` 在脚本内直接 throw，保证重放时 `agent()` 调用序列一致；时间戳从 `args` 传入
- **重放语义按 agent 启动顺序推进**：已完成的返回存档结果；第一个 prompt 变了的 agent **及其之后所有** agent 重跑
- **prompt cache 错峰**：fan-out 时同前缀 agent 最多 hold 5 秒（`CLAUDE_CODE_WORKFLOW_PREFIX_STAGGER_MS`）再一起放，共享第一个 agent 建立的缓存前缀
- **硬上限**：默认 16 并发（按 CPU 数降，`CLAUDE_CODE_WORKFLOW_MAX_CONCURRENT_AGENTS` 1–256）、单次 `parallel()/pipeline()` 4096 项、单次运行 1000 agent、禁止 `import()`
- `ultracode` 关键字或 `/effort ultracode` 让每个实质任务自动写 workflow；size guideline 是**建议不是限制**（unrestricted / small<5 / medium<10 / large<50）
- 内置 `/deep-research`

> 出处：[Orchestrate subagents at scale with dynamic workflows](https://code.claude.com/docs/en/workflows)

#### 1.6 Subagent

frontmatter 字段：`name` `description` `tools` `disallowedTools` `model` `permissionMode` `maxTurns` `skills` `mcpServers` `hooks` `memory` `background` `omitClaudeMd` `effort` `isolation` `color` `initialPrompt` `experimental.cacheTtl`。

关键机制：

- **所有 subagent 的 `description` 合计上限 15,000 tokens**，超了启动警告并报总数
- `omitClaudeMd: true` 关闭 CLAUDE.md 加载；内置 Explore / Plan **默认就跳过** CLAUDE.md 和 git status 快照
- `isolation: worktree` + 强制校验 git 不得逃出 worktree
- 模型解析顺序：per-invocation `model` 参数 > frontmatter `model`（`inherit` = 主会话）> `CLAUDE_CODE_SUBAGENT_MODEL` > 主会话模型
- 后台 subagent 工具裁剪到白名单（21 内建 + MCP），前后台**同一份定义解析出不同工具集**（StarCode 当前 Explore 白名单只有 9 个只读工具：`EXPLORER_READONLY_TOOLS`，见 `src/agent/subagent/runner.rs`；非 Explore 子代理剔除 `Agent`/`Skill`/`WorkflowTool`/`AskUserQuestion` 后使用通用工具集）
- 目录热监控，但只监控会话启动时已存在的目录
- 跳过规则：无 `name` / `---` 不在首行 / `name` 含 `:` 或超 256 字符 / YAML 解析失败 → 当文档忽略

> 出处：[Create custom subagents](https://code.claude.com/docs/en/sub-agents)

#### 1.7 MCP

- **Tool search 默认开启**：MCP 工具 schema 不进初始上下文，模型用 `ToolSearch` 按需检索；关闭时改用 `WaitForMcpServers` 阻塞
- 三层 scope：local / project（根目录 `.mcp.json`）/ user，后两者存 `~/.claude.json`
- `CLAUDE_PROJECT_DIR` + MCP `roots/list` 协议，server 可主动问"当前允许访问哪些目录"
- v1/v2 双 runtime，协议 revision 2026-07-28；v2 走常开流收 `list_changed`
- 输出 >10k tokens 警告、25k 截断；>50k 字符落盘成文件
- 主会话里 >2 分钟未完成的 MCP 调用**自动转后台任务**（`CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS`）
- 重连：中途掉线指数退避 5 次；首连瞬时错误重试 3 次；认证错误不重试
- idle timeout：HTTP 类 5 分钟、stdio 30 分钟
- 工具命名 `mcp__<server>__<tool>`；plugin 自带的为 `mcp__plugin_<plugin>_<server>__<tool>`

> 出处：[Connect Claude Code to tools via MCP](https://code.claude.com/docs/en/mcp)

---

### 2. StarCode 现状

#### 2.1 已对上的部分

| 项 | 现状 | 位置 |
|---|---|---|
| 项目约定文件读取 | **不自动加载**：模型开工时先查看项目根目录，自行读取与任务相关的约定文件（`STAR.md` / `STARCODE.md` / `AGENTS.md` / `CLAUDE.md` 等）；`PromptBuilder` 不再调用自动合并路径，显式 override 仍进入准静态块 | ✅ `agent/prompt_builder.rs` |
| 多级记忆合并 | 从文件系统根到 CWD 拼接，带上限与指纹缓存；仅 `/init`、`/doctor`、诊断等显式工具使用 | ✅ `utils/project_context.rs` |
| `/init` 语义 | 已有 `AGENTS.md` 时改进它而非新建遮蔽文件 | ✅ `commands/init.rs:42` |
| Anthropic 协议 | `anthropic-version: 2023-06-01`、thinking budget/effort、prompt caching | ✅ `llm/mod.rs:69`、`llm/thinking.rs` |
| provider 环境变量 | `ANTHROPIC_API_KEY` / `BASE_URL` / `MODEL` 是解析的一层，带 `SourceRef` | ✅ `core/config/provider_resolution.rs:13-18` |
| 权限规则**语法** | `Tool(specifier)` + `allow`/`ask`/`deny`/`defaultMode` 与 CC 同构 | ✅ `core/policy/settings_rules.rs:1-23` |
| 权限三级判定 | deny > ask > allow，deny 连 bypassPermissions 都挡得住 | ✅ 同上 |
| `permissions.disableBypassPermissionsMode: "disable"` | 任何层可设；压过 CLI flag 与 `defaultMode`，`bypassPermissions` 退回 `default` | ✅ `settings_rules.rs`（解析）+ `config.rs`（启动合流）；2026-11-10 落地 |
| 规则合并 + trust 分级 | 可提交的 `settings.json` 只能加规则、不能抬升审批模式 | ✅ `settings_rules.rs:468-489` |
| PolicyEngine 接线 | `with_project_rules` 是唯一构造点 | ✅ `core/config/runtime_bootstrap.rs:34-49` |
| headless 拒绝策略 | `non_interactive` 打开，`AskUser` 无人应答时直接拒 | ✅ 同上 |
| hook 事件名（部分） | `PreToolUse` 等沿用 CC 命名，含 alias 映射 | ✅ `core/hooks/store.rs:32-79`、`agent/hooks.rs:125-174` |
| Headless 入口 | `-p/--prompt` 直出 JSONL 或文本 | ✅ `main.rs:52` |

#### 2.2 语义分歧（已修，记录用）

**① 记忆加载语义相反 —— 已修（2026-10-13）。**

原本 CC 是**全量拼接**，StarCode 是**每层目录 first-hit 只取一个**，且 `STAR.md` / `STARCODE.md` 排在 `CLAUDE.md` 之前 —— **一个仓库同时存在 `STARCODE.md` 和 `CLAUDE.md` 时，两边看到的指令不一样。**

已改为 CC 拼接语义（`utils/project_context.rs`）：

- 新增 `collect_context_files_in_dir`：每层目录收**全部**指令文件，不再 first-hit
- 新支持 `CLAUDE.local.md`、`.claude/CLAUDE.md`、`~/.claude/CLAUDE.md`
- 目录遍历从 CWD 向上改为**从文件系统根向下到 CWD**（CC：越靠近启动目录的越晚读到）
- `STAR.md` / `STARCODE.md` 不再遮蔽 `CLAUDE.md`，改为并列拼接且排在其前
- `AGENTS.md` 改为**全局门控**：CWD 或任一上层存在 CLAUDE.md / CLAUDE.local.md 就不读，与 CC 默认一致
- `find_context_file_in_dir()` 未动（`find_project_root` 与 `/init`、`/memory` 仍依赖）

**2026-12-21 更新**：StarCode 不再读取 `CLAUDE.md`、`.claude/CLAUDE.md`、`CLAUDE.local.md`、`~/.claude/CLAUDE.md`。当前候选与拼接顺序为 `STAR.md → STARCODE.md → AGENTS.md → .star/STAR.md`（`AGENTS.override.md` 单目录独占）；`AGENTS.md` 不再受 `CLAUDE.md` 存在与否门控，始终纳入。

**2027-01-01 更新：不再自动加载。** `PromptBuilder` 不再调用 `load_merged_project_context` 自动发现或注入 `STAR.md` / `STARCODE.md` / `AGENTS.md` / `CLAUDE.md` 等约定文件：`build_cached_system_messages_with_instruction_mode` 的第二项恒为 `false`，`configure_scoped_instructions` 因此停用生产环境的 scoped 自动投递。系统提示词的 `## Project conventions` 段正向要求模型开工时先查看项目根目录、自行读取与任务相关的约定文件。调用方显式传入的 `project_context_override` 仍进入准静态块（仅供测试与嵌入场景）。`src/utils/project_context.rs` 与 `project_context_scoped.rs` 的查找/合并函数保留，供 `/init`、`/doctor`、`/parity diag` 等显式工具使用。

同时修掉两个与代码相反的注释：`collect_context_files` 原注释写「返回的 Vec 从高到低排列」而循环实为 CWD 优先；`load_and_merge_context_files` 原注释写「后面的级别（更靠近 CWD）优先级更高」而实际后面的更远。这两条注释本身就是该 bug 的成因。

**目录指令与条件规则。** `src/utils/project_context_scoped.rs:45` 沿目标的祖先目录逐层收集指令，复用 `src/utils/project_context.rs:177` 的固定文件名清单和 `@import` 展开逻辑。该路径尚未按 `.claude/rules/**/*.md` 的 `paths:` 匹配文件，也未应用 `claudeMdExcludes`。自 2027-01-01 起该自动投递链路随 `automatic_instructions=false` 停用，仅保留函数供显式工具调用。

**项目指令预算。** 默认上限为 8000，可由 `STAR_PROJECT_CONTEXT_MAX_CHARS` 调整；现仅作用于 `/init`、`/doctor`、诊断等显式工具的合并读取。多文件合并按根目录到工作目录的顺序处理。`src/utils/project_context.rs:529-561` 用 `str::len()` 按 UTF-8 字节累计，却用 `char_indices().nth(remaining)` 按字符切片。3000 个常用汉字约占 9000 字节，单段即可进入超限分支。即使该段能完整保留，循环也会退出，后续更靠近工作目录的指令可能全部丢失。

超限且剩余预算大于 100 时会附加截断提示。剩余预算不超过 100 时直接退出，没有提示。修复时应统一字符计量，计入来源标签和分隔符，明确告知被截断或跳过的来源。回归用例应覆盖中英文混排、多个来源、导入展开，以及剩余 100 和 101 的边界。

**② 全局层有两个 settings 文件名 —— 不是 bug，刻意保留分工。** ✅ 已查 + 已收口（2026-10-13）

| 读取方 | 路径 | 管的 key |
|---|---|---|
| `SettingsManager` | `~/.star/user-settings.json` | `defaultModel`、force model、system settings |
| `provider_store` / `doctor` / `/config` | `~/.star/user-settings.json` | provider 列表、API key |
| `PermissionRuleSet` / `hooks::settings_hooks` | `~/.star/settings.json` | `permissions` 段、`hooks` 段 |

三者**键集不重叠**，所以「全局层写 allow/deny 不生效」这个猜测**不成立**。

**合并这两个文件被有意否决**：`UserSettings` 与 `ProviderConfig` 两个结构体反序列化同一文件、彼此忽略未知字段，合并要同时处理 provider 凭据持久化、`/config` 与 `doctor` 的读点，以及 provider_store 自带的 `providers.json` 迁移链 —— 风险远大于「名字看着乱」的收益。

真正会腐烂的是 **`Storage::global_settings_path()` 曾是死函数**，而 `settings_rules` 内联拼了一遍同样的路径字符串。已修：现在 `settings_rules` 与 `settings_hooks` 都走这一个常量，分工理由写进了 `storage.rs` 的函数文档。

#### 2.3 功能对照与剩余缺口

| 项 | 现状 | 位置 |
|---|---|---|
| 配置根写死 | **已修**：`global_star_dir()` 认 `STAR_CONFIG_DIR`（对标 `CLAUDE_CONFIG_DIR`；绝对/相对均可，空白视为未设，只影响全局层，项目 `.star` 仍由上溯发现） | ✅ `core/config/storage.rs:31` |
| 全局层无 `.claude/` 回落 | 技能目录已兼容 `.claude/skills` 和 `~/.claude/skills`（详见下文）；指令层不再读取 `CLAUDE.md`。agents/commands 等仍未在本次扩展 | 部分：`core/config/storage.rs`、`agent/skills/catalog.rs` |
| 无 `CLAUDE.local.md` | **已移除**：2026-12-21 起不再读取 CLAUDE 指令文件 | ✅ `utils/project_context.rs` |
| 无 `.claude/CLAUDE.md` | **已移除**：2026-12-21 起不再读取 CLAUDE 指令文件 | ✅ 同上 |
| 无 `@import` 展开 | **已修（2026-11-10）**：`expand_imports`（`utils/project_context.rs`）—— 相对路径相对所在文件解析、`~/` 到 home、围栏内不展开、深度上限 5、环检测、目标缺失保留原行；合并路径（`load_merged_project_context`）已接线 | ✅ `utils/project_context.rs` |
| 无 `.claude/rules/` | 无 `paths:` 条件加载 | ❌ |
| 无 `claudeMdExcludes` | — | ❌ |
| hooks 存在独立文件 | **已修**：`.star/hooks.json`（StarCode 自有，写入路径不变）与 settings.json 的 `hooks` 段（CC 风格，只读）**同时读取**，在 `list_hooks` 合并 | ✅ `core/hooks/settings_hooks.rs` |
| 无 hook `matcher` 过滤 | **已修**：`ManagedHook` 此前只按 event 过滤，带 matcher 的 hook 会对所有工具误触发。已按 CC 的字符集分派规则实现（精确/`\|`列表 → 精确匹配，其余 → 非锚定正则，编译失败 fail-closed） | ✅ `core/hooks/store.rs`、`runner.rs:33` |
| 权限与停止事件 | `PermissionRequest`、`PermissionDenied` 有执行器调用点。当前 `StopFailure` 在 Stop 处理程序失败时触发，不能据此推断覆盖所有模型请求失败 | ✅ `src/agent/tool_executor.rs:868,1290`、`src/runtime/hooks.rs:211-246` |
| hook 事件缺口 | 原清单的 12 项中仍有 9 项未注册。`PostToolBatch`、`ConfigChange`、`InstructionsLoaded`、`CwdChanged`、`FileChanged`、`Elicitation`、`WorktreeCreate`、`PreModelSwitch`、`PostModelSwitch`。此数仅针对原清单 | ❌ `src/core/hooks/store.rs:9-122` |
| StarCode 扩展事件 | `BeforeAgent`、`AfterAgent`、`BeforeToolSelection`、`BeforeModel`、`AfterModel` 共 5 个。`BeforeAgent` 和 `UserPromptSubmit` 可分别触发 | `src/runtime/hooks.rs:107-110`、`src/core/hooks/store.rs:9` |
| 权限模式 | **已修（2026-10-13）**：`acceptEdits` 曾被折叠成 `Default`（CLI 与文档都写这个模式，实际给的是"写操作照样弹框"）。现在是独立一档：只读工具 + 文件编辑 + 只读 shell 命令免确认 | ✅ `core/policy/types.rs`、`policy_engine.rs::mode_auto_allows` |
| `default` 档只读也弹框 | **已修**：`default_decision = AskUser` 曾把 `Read`/`Grep`/`Glob` 也弹框；headless 下 `non_interactive` 再把它翻成 Deny，于是 `-p` 模式**每个工具都被拒**。现在按 CC 语义表放行只读工具 | ✅ `policy_engine.rs::check` 第 3 步 |
| 无 `dontAsk` 模式 | **已修（2026-11-10）**：`ApprovalMode::DontAsk` 独立成档 —— 只读照常放行，其余直接拒（不是 AskUser）；显式 `allow` 规则仍能放行。顺带修掉 `approval_mode_from_str` 把 `dontask` 误当 auto 别名的问题 | ✅ `core/policy/types.rs`、`policy_engine.rs` |
| Auto 分类器 | 主循环经 `lazy_init` 装配独立分类模型，支持超时、熔断及按身份读取摘要。未配置可用副模型时保留本地规则，无法判定的操作由用户确认，headless 拒绝 | ✅ `src/agent/agent_core.rs:377`、`src/core/auto_mode/wiring.rs`、[Auto 权限说明](07-permissions-and-auto-mode.md) |
| 命令隔离 | **受限接线（2026-12-22）**：Linux/macOS 的 Bash opt-in 原生包装；失败不自动降级，模型关闭参数被拒。Windows 原生 PowerShell、自定义安全策略及其他子进程不在范围内；不是默认隔离 | `src/core/tools/shell.rs`、`src/core/sandbox/mod.rs::project_command`、[隔离边界](07-permissions-and-auto-mode.md#72-bash-隔离与敏感文件防护) |
| Managed 配置 | 权限规则仍只有显式/全局/项目/本地层；Hooks 已有显式 managed 层（`STAR_HOOKS_MANAGED_SETTINGS_FILE`，见下） | `src/core/policy/settings_rules.rs:485`、`core/hooks/settings_hooks.rs` |
| `disableAllHooks` / `allowManagedHooksOnly` | **已实现（2026-12-27）**：managed `disableAllHooks: true` 停用全部 hook；managed `allowManagedHooksOnly: true` 只放行 managed 来源；非 managed `disableAllHooks: true` 不能关闭 managed hook（收紧为 managed-only）。坏 JSON/不可读/非布尔门禁键在真实 PreToolUse 入口 fail-closed 并返回带文件与原因的诊断。`hooks_maybe_enabled_for_event` 仍是独立的 fail-open 短路优化 | ✅ `core/hooks/policy.rs`、`core/hooks/runner.rs::run_with_owner`、`agent/tool_executor.rs`；证据见[第 14 章 §14.7](14-functional-remediation.md) |
| 无 settings 文件监听 | 纯 300s TTL 缓存；权限规则靠 `reload_permission_rules` 命令式触发 | ❌ `config/settings_manager.rs:337` |
| 兜底路径丢审批模式 | **已修**：3 处 `unwrap_or_else` 现在都带上真实 `approval_mode`（新增 `StarAgent::policy_approval_mode()` 做枚举转换） | ✅ `ui/services/worker.rs`、`runtime/control_requests.rs`、`agent/skills/editor.rs` |
| `.star/` 扩展目录 | 已读取 `workflows/` 和自定义代理的 `agent-memory/`。规则、输出风格、主题和按键配置的文件加载仍有缺口 | 见 §5 ④、§7.2 |
| 项目 MCP 配置 | 读取当前工作目录的 `.mcp.json`；同名配置由项目 `.star/mcp.json` 整条覆盖。`.mcp.json` 不向父目录查找。显式 `http` / `streamable_http` 支持静态 `headers`；旧式 `sse` 请求头、Claude Code 的变量展开与项目级独立授权未对齐 | ✅ 读取与覆盖：`core/mcp/config.rs`；传输：`core/mcp/manager.rs`、`core/mcp/transport.rs` |
| 工具检索 | 已注册 `ToolSearch`，可按关键词或名称查找工具并返回 schema。实际请求使用短名单，仍可能提前附带部分 MCP schema | ✅ `src/core/config/runtime_bootstrap/agent_runtime.rs:265`、`src/core/tools/tool_search.rs` |
| 子代理参数 | `Agent` 调用支持 `effort`、`isolation`、`background`、`max_rounds`。自定义代理元数据有 `memory`、`max_turns` 等字段。调用参数与 frontmatter 的支持范围需分别验证 | `src/core/tools/agent_tool.rs:29`、`src/agent/skills/loader.rs:33` |
| 工作流 | `WorkflowTool` 支持内联 JS 和 `.star/workflows/` 下的 `.js`、`.json`、`.sh`。重放、并发语义和上游兼容程度仍需运行验证 | ✅ `src/core/config/runtime_bootstrap/agent_runtime.rs:242`、`src/core/tools/workflow.rs:225-262` |
| settings 热重载 | `SettingsManager` 是 300 秒 TTL 缓存，非文件监听 | ✅ `core/config/settings_manager.rs:337` |
| `~/.claude.json` | **部分**：只读取顶层 `mcpServers`（`core/mcp/config.rs`），`projects` 及其他顶层字段不消费 | 部分：`core/mcp/config.rs` |
| skills / commands / agents 目录 | skills 共用 Star + Claude 兼容 catalog；commands / agents 不因此获得 Claude 目录兼容 | `storage.rs::skill_roots`、`agent/skills/catalog.rs` |

**模型收到的工具集合。** `src/core/tools/tool_registry.rs:156` 缓存全部注册声明。`src/agent/agent_loop.rs:968` 选择本轮工具，`src/agent/agent_llm.rs:221` 把所选集合传入模型请求。短名单包含 `ToolSearch`，默认容量为核心工具数。未选中的动态 MCP 工具可额外追加最多 8 个，已发现工具也有独立配额（`src/agent/tool_routing/helpers.rs:187-331`）。评估 token 成本时应检查实际请求，单看注册表会高估开销。

**Hooks 安全门禁（2026-12-27 实现）。** 配置顺序（低 → 高）为 global（`STAR_CONFIG_DIR`/`~/.star/settings.json`）→ 项目 `.star/settings.json` → 项目 `.star/settings.local.json` → 显式 managed 文件（`STAR_HOOKS_MANAGED_SETTINGS_FILE`）。只有 managed 文件里的 hook 属于 managed 来源；`.star/hooks.json`（`/hooks` store）、plugin hook、子代理/技能定义级 hook 都是非 managed，来源标记是加载时派生且 `#[serde(skip)]`，不会从持久化文件读取。`disableAllHooks` 在所有层按 scalar 覆盖（`null` 视为未设置）：managed 层 `true` 停用全部 hook；非 managed 层 `true` 不能关闭 managed hook，只保留 managed 来源（无 managed hook 时等价全停用）。`allowManagedHooksOnly` 只认 managed 层，非 managed 层写 `false` 不能解除、写 `true` 不生效（避免项目配置屏蔽用户 hook）。两项均未设置且配置可读时保持既有执行行为。受支持设置文件不可读/坏 JSON/根非对象/门禁键类型非法时，真实 PreToolUse 路径 fail-closed：工具不执行、hook 不执行，诊断点明文件、键与原因；`hooks_maybe_enabled_for_event` 的 fail-open 短路语义不变，由真实执行路径拦截。详细验证见[第 14 章 §14.7](14-functional-remediation.md)。

**旧模块引用。** `src/agent/system_prompt_merge.rs`、`src/core/workflow/mod.rs` 和 `src/core/langfuse/client.rs` 在复核的源码树中均不存在，模块入口也未声明它们。项目指令、工作流的维护入口分别为 `src/utils/project_context.rs` 和 `src/core/tools/workflow.rs`。`src/core/bridge/mod.rs` 仅导出 `BridgeConfig`，未启动 WebSocket 监听。

---

#### 技能目录兼容与调用边界

- `Storage::skill_roots()` 的优先级为：Star 项目 → Star 用户 → Star 扩展 → Claude 项目 → Claude 用户。Claude 用户根遵守非空的 `CLAUDE_CONFIG_DIR`，默认 `~/.claude/skills`。
- 共享 catalog 识别直接子目录的 `<id>/SKILL.md` 和根目录的 `<id>.skill.md`。调用 ID 来自文件系统名称，不是 frontmatter 的显示名。同 ID 首个定义生效；disabled 定义遮蔽低优先级同名技能。
- slash 补全、`/skills list/show/reload`、Skill 工具查找共用 catalog。内置命令和别名优先于目录技能，目录技能优先于同名插件 shell 命令；原生 `/loop` 不会被技能覆盖。
- `user-invocable` 与 `disable-model-invocation` 分别控制用户和模型入口。用户 slash 分派只发送调用 ID 和 JSON 参数数组，在真实 agent 回合中经 `ToolExecutor` 门禁、shell 预审批后展开正文；模型 JSON 不能伪造用户来源。失败、拒绝或中断不继续请求 provider。
- 用户技能与模型工具共用项目/用户级及定义级 `PreToolUse` / `PostToolUse` 生命周期；blocking 前置 hook 拒绝后不执行模板或应用技能授权，也不补发完成 hook。技能 `effort` 仅覆盖当前工具循环，不改会话基线，提前丢弃输入流也不泄漏到下一条消息。
- 目录技能参数使用零基 `$0` / `$ARGUMENTS[0]`，`$ARGUMENTS` 表示全部参数。无需声明 `arguments`；缺失位置为空，参数值不二次展开。custom agent 的旧参数接口不变。
- `/skills reload` 重扫磁盘并报告 ID 增删；slash 候选通过事件循环异步刷新，执行时也重读定义。但 Skill 工具的模型广告和 schema 名称列表仍在工具构造时缓存，不应宣称 reload 已刷新当前会话的模型广告。
- 这不是完整 Claude 技能兼容：ancestor/managed roots、插件 prompt namespace、完整 YAML 语义不在此兼容范围内。`skill_sandbox` 只是内容标记，不代表实现了操作系统级 sandbox。

### 3. 差距矩阵与优先级

优先级按「能直接吃掉现成配置」和「改动面」排，不按功能重要性排。

#### ✅ 已完成（2026-10-13）

| 项 | 落点 | 结果 |
|---|---|---|
| 记忆改全量拼接，移除 `STAR.md` 抢在 `CLAUDE.md` 前 | `utils/project_context.rs` | 新增 8 个测试，lib 套件 843 全绿 |
| 支持 `.claude/CLAUDE.md` / `CLAUDE.local.md` / `~/.claude/CLAUDE.md` | 同上 | 含 CC 的 `AGENTS.md` 全局门控 |
| hooks 改从 settings.json 的 `hooks` 段读 | `core/hooks/settings_hooks.rs`（新）+ `store.rs` | `.star/hooks.json` 保留为写入路径；导入项只读，`/hooks add\|remove` 动不了 |
| hook `matcher` 过滤（CC 的字符集分派规则） | `core/hooks/store.rs`、`runner.rs` | 修掉一个既有缺口：此前 hook 无工具级过滤 |
| 兜底路径丢审批模式（3 处） | `worker.rs`、`control_requests.rs`、`skills/editor.rs` | 新增 `StarAgent::policy_approval_mode()` |
| 全局 settings 路径单一来源 | `config/storage.rs`、`policy/settings_rules.rs` | 死函数 `global_settings_path()` 复活，分工写进函数文档 |

#### ✅ 核心工作流 / UI 第二轮（2026-10-13，同日）

这一轮只处理「用户能不能把一个活干完」，按 §2 的现场核验结果逐条修，附加能力
（workflows / teams / plugins / sandbox / tool search）一律不动。

| 项 | 落点 | 结果 |
|---|---|---|
| `default` 档把只读工具也弹确认 | `core/policy/policy_engine.rs`（新增 `mode_auto_allows`）、`types/mod.rs` | 5 个新测试锁住语义；连带修好 headless `-p` 下"每个工具都被拒" |
| `acceptEdits` 被折叠成 `default` | `core/policy/types.rs`、`types/mod.rs`（两处枚举）、`core/policy/settings_rules.rs`、`commands/parity.rs` 的 `/mode` | Shift+Tab 循环扩为四档（2026-11-10 起五档）；显式 `ask` 规则仍压得住模式内置放行 |
| 确认等待不响应 abort（600s 静默） | `confirmation_bus/message_bus.rs`（新增 `request_cancellable`）、`agent/tool_executor.rs` | 3 个新测试；放弃等待时补发取消应答，把 UI 上的确认卡一并收掉 |
| 确认等待 600s 后自己超时，把「没回答」写成「被拒绝」 | `confirmation_bus/message_bus.rs`（`await_tool_decision`，去掉 `request_cancellable`/`request`）、`agent/tool_executor.rs`（新增 `pass_gate`/`Gate`，删掉 `STAR_CONFIRM_TIMEOUT`）、`agent/tool_helpers.rs`（删掉按确认超时推导的兜底） | 等待只剩三种结局：用户拍板、用户中断、总线关闭；工具兜底时限改挂在 `invocation.execute()` 上，不再把用户思考的时间算进工具预算 |
| 「允许本会话 / 总是允许」写了却不生效，下次照样弹 | `agent/tool_executor.rs::pass_gate`（删掉 `!requires_invocation_confirmation` 对授权读取的否决）、`core/tools/tools.rs`（该标志的含义改为"必须被咨询"） | 授权一定读得到；工具自己的逐次检查仍然有话语权，3 个新测试分别锁住"本会话不再弹"、"总是允许不再弹"、"工具自己的确认不被吞掉" |
| 「总是允许」的授权跨项目泄漏 | `core/utils/paths.rs::find_nearest_project_star_dir`、`core/config/storage.rs::Storage::new` | 项目状态不再认领全局的 `~/.star`；home 下的兄弟项目之间互不影响 |
| Edit/Write 审批卡不显示 diff | `ui/components/confirmation_dialog.rs` | 卡片内联 diff 预览（上限 24 行）+ 现算增删行数 |
| diff 丢掉 `@@` hunk 头 | `ui/utils/render.rs::build_diff_block` | 2 个新测试；有 `@@` 就不再补 `═` 间隔线 |
| 滚动条从未渲染 | `ui/app/mod.rs`（活路径） | 死函数 `render_chat_history` 删除，滚动条挪进真正绘制的那条路径 |
| Tab 展开折叠的工具块选错条目 | `ui/events/input.rs::find_focused_tool_entry` | 按 `virtual_list` 的真实行高判断"覆盖视口中心"，不再拿 entry 下标与 `scroll/2` 比 |
| WebFetch / WebSearch / Task / MCP 无专属渲染 | `ui/components/tool_render.rs` | 调用行摘要 + 结果块摘要，MCP 标出 server 名 |
| 无对话内搜索 | 新增 `ui/components/chat_search.rs`、`ChatSearchState`、`Ctrl+F` | 与 `Ctrl+Shift+F`（搜仓库文件）分工；命中坐标与 `render_chat_lines` 同行号，有测试守着一致性 |
| 无 `--continue`，`/continue` 打开的是菜单 | `main.rs`、`commands/chat.rs::continue_cmd` | `-c/--continue` = `--resume latest`；`/continue` 无参直接接最近会话 |
| `/resume` 等读盘或 worker 回执时卡住 TUI | `ui/services/session_list.rs`、`ui/services/session_restore.rs` | 会话选择器后台加载；选中后继续消费流，只有同一条流上的成功回执才替换历史和活动会话 ID |
| `/status` 不报配置来源 | `commands/core.rs::setting_sources_section` | 列出 4 个 settings 文件（是否存在、各自负责什么）+ 生效规则数 |
| 中断后没有提示行 | `ui/components/interrupted.rs` 复活 + `ui/app/runtime.rs` 宽限期 | 在唯一知道"用户按了 Esc"的地方推 `Interrupted · What should I do instead?` |
| 帮助文案把 Tab 说成补全 | `ui/components/help_popup.rs`、`events/keymap.rs` | 按真实行为改写；键表文档补上"两个搜索键的分工" |
| `/eval` 是悬空声明 | `commands/system.rs` | 声明删除，并加测试记录历史悬空命令名单 |

lib 套件 914 全绿，`cargo fmt --check` 绿，本次改动范围内 clippy 无新增告警。

#### 待做

| P | 项 | 落点 | 预估 |
|---|---|---|---|
| **P1** | ~~`@import` 展开~~ **已完成（2026-11-10）**：`expand_imports`，围栏/深度/环三个边界都有测试 | ✅ |—|
| **P1** | ~~`.mcp.json` 作为回落~~ **已接入**：当前工作目录的共享配置优先于用户层，低于项目 `.star/mcp.json` | `core/mcp/config.rs` | — |
| **P1** | ~~`STAR_CONFIG_DIR` 环境变量，对应 `CLAUDE_CONFIG_DIR`~~ **已完成**：`global_star_dir()` 已认该变量（2026-11-13 复查时发现基线过期） | ✅ |—|
| **P1** | ~~`ApprovalMode` 补 `dontAsk`（headless/CI 用）~~ **已完成（2026-11-10）**：`acceptEdits` / `auto` / `bypassPermissions` / `dontAsk` 四档全部独立成档，CC 的五种审批模式对齐完毕 |—| ✅ |
| **P0** | 核对 UI 快照基线随测试入库，在干净检出中运行串行库测试（§3.2） | `tests/snapshots/ui/` | S |
| **P0** | ~~统一项目指令预算的计量，消除后续来源静默丢失（§2.2）~~ **已完成（2026-12-18）**：合并与单文件路径均按 Unicode 字符计量，截断提示计入预算 | `utils/project_context.rs` | ✅ |
| **P1** | 评估额外 MCP schema 对首轮请求的开销，验证延迟加载策略 | `agent/tool_routing/helpers.rs` | M |
| **P1** | `.claude/rules/`、`.star/rules/` 的 `paths:` 条件加载和 `claudeMdExcludes` | `utils/project_context.rs`、`utils/project_context_scoped.rs` | M |
| **P1** | 补齐 `PostToolBatch`、`ConfigChange`、`InstructionsLoaded` 和 handler `if`，验证事件语义 | `core/hooks/`、`runtime/hooks.rs` | M |
| **P1** | 在 Bash 原生 opt-in 接线基础上补齐 Windows、自定义策略及对应平台实测 | `core/sandbox/`、`core/tools/shell.rs` | XL |
| **P2** | settings 文件监听与 `ConfigChange` 触发 | `config/settings_manager.rs` | M |
| **P2** | 核实子代理 frontmatter 与实际执行参数的映射，补齐差异及描述预算 | `agent/skills/loader.rs`、`agent/skills/custom.rs` | M |
| **P2** | 验证动态工作流重放、并发上限和取消行为 | `core/tools/workflow.rs` | M |
| **P3** | 补齐 Managed 配置优先级与作用域 | `core/policy/settings_rules.rs` | L |
| **P2** | idle compaction：闲置 ~54min 自动压缩（2.1.299，见 §7.1） | `agent/compact/`（可挂 time_based_config） | M |
| **P2** | keybindings.json 上下文感知重绑定（v2.1.205+，见 §7.2） | `ui/events/keymap.rs` 新增读取层 | M |
| **P3** | statusline 自定义脚本（`statusLine: command`，stdin 收 JSON） | 新模块 | M |
| **P3** | 自定义 output style 文件（`.claude/output-styles/*.md`） | `parity/core.rs:488` + `prompt_builder.rs` | M |
| **P3** | `cleanupPeriodDays` transcript 保留期清理 | transcripts 目录清扫 | M |
| **P3** | plugin.json `engines["claude-code"]` 版本门控（2.1.323） | 插件装载校验 | S |
| **P2** | 为大文件读取增加 `allow_large` 及相应的大小边界测试 | `core/tools/read_file.rs` | S |
| **P3** | 评估 Code Mode 的通用工具调用能力（§7.1） | `core/tools/` | XL |

---

### 3.1 架构评估（2026-11-17）

本节是基于当前源码、调用图和本轮门禁的工程判断，不把未接线的类型或历史文档声明当作已实现能力。

#### 关键调用链

主会话：

```text
run_app
  -> agent_worker
  -> process_message / process_control_request
  -> StarAgent::process_user_input_stream
  -> Agent::run_input_stream
  -> fresh Agent::run_agentic_loop
  -> oneshot 交回 session_messages（成功后才置 turn_context_handed_back）
```

后台/子 Agent：

```text
AgentTool / 后台任务
  -> StarAgentRunner::run_with_control
  -> 子 StarAgent 执行
  -> turn_context_handed_back() 检查
  -> 通过后才构造并保存 AgentSession 快照
```

这两条链解释了当前设计的核心取舍：执行对象与会话对象分离，但“是否允许提交本轮结果”仍由外层通过标记判断。标记只能保证不发布过期快照，不能让已经丢失的 panic 前上下文恢复。

#### 本轮验证

| 检查 | 结果 |
|---|---|
| `cargo check --all-targets` | 通过，dev profile 2m04s |
| `cargo fmt --all -- --check` | 通过 |
| `cargo test --lib -- --test-threads=1` | 2345 passed / 5 ignored，exit 0，146.92s |
| `git diff --check` | 通过 |

整套测试仍串行运行，原因是 settings 路径覆盖、thinking 等存量进程级状态尚未全量隔离。2026-12-22 起 checkpoint 测试已经改为 tokio task-local 目录/开关注入，不再修改进程环境；不能据此宣称全库可安全并行。

#### 优势

1. **运行时边界清楚。** `src/ui/services/worker.rs::agent_worker` 是 UI 与 Agent 的单一协调点；`AgentRequest` / `StreamMessage` 形成显式协议，UI 不直接管理模型、工具和会话。`src/ui/app/runtime/mod.rs::run_ui_loop` 在 8ms 预算内批量处理流消息，交互循环和 Agent 执行相互隔离。
2. **单轮执行有隔离意识。** `src/agent/agent_run.rs::run_input_stream` 为实际循环创建 fresh `Agent`，只把必要的运行时快照、会话消息、取消标志和消息队列传入；循环结束后再通过 oneshot 交回会话上下文，降低临时状态污染外层会话的风险。
3. **异常交接的语义正在收紧。** `turn_context_handed_back` 在每轮开始时清零，只有内部循环结果成功交回后才置为 true；`src/agent/subagent/runner.rs::run_with_control` 在未交接时返回明确错误且不保存新快照。因此，内部任务 panic 或 oneshot 提前关闭时，系统会失败并保留旧快照，而不是把旧上下文伪装成本轮结果。该修复不承诺恢复 panic 发生前尚未交回的上下文。
4. **外部集成面完整。** 交互 TUI、headless、`stream-json`、remote inbox/outbox、后台任务、MCP 和子 Agent 共用核心运行时，便于接入 CI、IDE 或编排器；MCP server 当前明确只暴露 `search_code` 与 `trace_call_chain`，边界是可验证的。
5. **性能和成本意识较强。** prompt cache 前缀保护、工具首轮 shortlist、消息 epoch、后台索引、Tree-sitter 分块和 8ms 流预算，说明系统在处理真实长会话，而不只是完成单次模型请求。
6. **回归体系较扎实。** 本轮实际验证：`cargo check --all-targets` 通过，`cargo fmt --all -- --check` 通过，串行库测试 2345 通过、5 忽略。测试覆盖取消、后台任务、会话恢复、工具权限、消息协议和 UI 边界。

#### 主要风险

1. **复杂度已成为首要约束。** `src/` 有 737 个 Rust 文件、约 15,000 个符号；`run_with_control` 的上下游影响面很大，任何生命周期或权限改动都可能跨 runner、Agent、UI、通知和存储。继续增加功能前，应优先收敛状态模型和公共入口。
2. **状态所有权仍然分散。** `StarAgent` 外层会话、fresh `Agent` 本轮状态、`RuntimeServices` 共享服务、消息 hub、steering queue、取消标志和会话存储共同参与一轮执行。当前 handover marker 解决的是“能否发布快照”，不是所有权本身；取消、panic、任务丢弃和进程退出仍需逐条定义谁负责收尾。
3. **全局状态降低并发可测试性。** 环境变量、进程级设置、审批和 thinking 状态等共享状态仍使库测试保持串行。checkpoint 测试目录/开关已改为任务局部注入；后续调用级参数仍应优先显式上下文，不继续增加全局 setter。
4. **文档可能落后于运行时。** 旧工作流和提示词合并模块的路径已经失效，参见 §2.3。新增能力需同时验证构造点、消费者和生命周期。
5. **可观测性仍依赖日志和人工排查。** 交互模式先显示 TUI，再后台初始化 Config/Agent；初始化失败的根因主要在 `[INIT]` 日志。对用户而言，加载卡住、任务等待、任务取消、快照保存失败需要更统一的状态事件和错误分类，不能只依赖日志路径。
6. **外部协议维护成本高。** `AgentEvent` 使用手工序列化来保持 `stream-json` 的稳定事件名，这是合理但脆弱的外部契约；任何字段、终态或错误语义变化都需要兼容性测试。真实模型、计费、跨进程 harness 和终端差异仍未在本轮验证。

#### 优先级建议

- **P0：** 把 Agent turn 生命周期收敛为显式状态机，至少区分 `Running`、`HandingBack`、`SnapshotSaved`、`Cancelled`、`Failed` 和 `Panicked`，并让 UI、通知、邮箱注销和快照保存共享同一终态。
- **P1：** 将 effort、approval、cwd、取消令牌、上下文策略等从进程级状态逐步迁移到 `TurnContext` / `SubAgentContext`；保留全局状态只作为启动默认值。
- **P1：** 为 `stream-json`、remote inbox/outbox、MCP 和会话快照建立版本化契约测试，并补充断线、重复消息、进程重启和真实外部 harness 场景。
- **P2：** 清理无构造点的旧实现，统一 workflow、消息 hub 和配置路径，减少“多个实现只有一个接线”的维护陷阱。
- **P2：** 将初始化、取消、快照和后台任务状态全部映射为可见 UI/CLI 事件，降低对 `.star/logs/agent.log` 的依赖。

#### 本节边界

本轮未运行真实外部模型请求、计费测试、真实终端兼容性测试或跨进程生产 harness；因此不据此宣称网络断开、费用统计和跨终端表现已经完全可靠。

### 3.2 当前验证范围与回归检查（2026-12-15）

#### 回合交接

`src/agent/agent_run.rs:648-757` 将本轮设置和消息传入新的 Agent，通过 oneshot 交回结果，收到上下文后设置 `turn_context_handed_back`。`src/agent/subagent/runner.rs:753` 在交接失败时停止保存快照。该布尔值只代表交接完成，不能区分正常完成、取消、失败、panic 和快照写入结果。§3.1 的统一终态建议仍适用。后台子代理等待和超时已有用户提示（`src/agent/agent_loop.rs:445-477`），初始化、取消、快照的反馈和版本化协议测试仍需逐项核对。

#### 干净检出的 UI 快照

本次核查发现下列 7 个快照基线未随代码纳入版本控制。每一项都有测试引用。`src/ui/test_support/snapshot.rs:264-275` 在基线缺失时先写入文件，再主动让测试失败。第二次运行可能通过，因此要在干净检出中验证。CI 在 `.github/workflows/ci.yml:89` 运行串行库测试。

| `tests/snapshots/ui/` 下的基线 | 断言位置 |
|---|---|
| `bash_confirmation_action_first.snap` | `src/runtime/confirmation_bridge/tests.rs:120` |
| `expanded_chat_backdrops.snap` | `src/ui/components/chat_history.rs:1887` |
| `palette_main.snap` | `src/ui/components/palette/mod.rs:2260` |
| `sent_image_metadata.snap` | `src/ui/components/message_render.rs:707` |
| `skill_loaded_collapsed.snap` | `src/ui/components/tool_render.rs:2255` |
| `skill_loaded_expanded.snap` | `src/ui/components/tool_render.rs:2284` |
| `tool_transcript_spacing.snap` | `src/ui/components/chat_history.rs:2171` |

验收时先检查字符、颜色和修饰符，将确认过的基线随测试一同纳入版本控制。在全新检出中首次执行 `cargo test --workspace --lib -- --test-threads=1` 应通过，且不新增或修改快照文件。

#### 忽略用例和历史结果

本次逐一核实了以下四个 `#[ignore]`，全仓总数以编译后的测试清单为准。

- `src/core/context/call_graph_db.rs:1417` 的 `bench_call_graph_paths` 是手动性能基准。
- `src/core/tools/codebase_search.rs:3624,3699` 的 `artix_e2e_probe` 和 `diagnose_real_repo` 依赖外部测试仓库。
- `src/core/context/retrieval_baseline.rs:218` 的 `chinese_query_reaches_english_identifier_yet` 记录中文查询召回英文标识符的能力缺口。

[2026-11-04 归档报告](archive/project-issues-report.zh-CN.md) 记录 1845 通过、37 失败、3 忽略，主要归因于用户目录和 profile 差异。§3.1 记录的 2026-11-17 串行库测试为 2345 通过、5 忽略。两份历史记录均不能推算当前通过率。本次依据源码和文件状态判断缺失基线的影响，未在干净检出复现，也未运行完整库测试、文档测试或 Clippy。

### 4. 可复用的设计与实现

以下设计可以分别验证。

1. **matcher 按字符集分派** —— 只有 `[A-Za-z0-9_ \-,|]` 走精确匹配，其余走非锚定正则。规则简单、无歧义。
2. **`if` 字段复用权限规则语法** 再收一层，但明确声明「best-effort，硬阻止用 permissions」。`settings_rules.rs` 里 allow 匹配更严（`&&`/`;`/管道每段都要命中、命令替换不给 allow）正是同一思路，可以把这个边界写进文档。
3. **Hook 执行方式。** 已支持 `args`。设置后直接传递参数数组，省略时通过 shell 执行。
4. **区分记忆索引和项目指令的预算。** 写入记忆索引时可要求模型在超限后重写。加载项目指令时要明确提示省略范围，现有计量问题见 §2.2。
5. **可观测性作为产品功能。** StarCode 现状：`/context` 已用 `get_context_file_paths()` + `load_merged_project_context()` 列出加载了哪些记忆文件（对标 CC 的 `/context` ✓）；`/mcp` 列 server 健康态；`/tasks` 列 subagent；`/doctor` 输出工具可用性 + 日志可写性 + transcript 摘要。

   **「加载了哪些配置源」已于 2026-10-13 补上** —— `/status` 现在有 `Setting sources` 段（`commands/core.rs::setting_sources_section`）：列出 4 个 settings 文件（是否存在、各自负责什么键）+ 生效的 allow/ask/deny 条数。理由与本节原判断一致 —— §2.2 ② 那个 `settings.json` / `user-settings.json` 分工问题只能靠它暴露。

   > `commands/doctor.rs` 曾有一节 `## Harness Health` 读 `.star/eval-results.json`，已随 eval 评测体系一起删除（commit `76a0262`）。本条不再引用它。
6. **settings 列表 vs 标量的两类合并语义**，写进文档比隐含在代码里好。

---

### 5. 未验证 / 待查清单

本文初版列的 6 项待查已于 2026-10-13 全部查完，结论如下。

**① `change_listeners` 是死字段。** `settings_manager.rs:306` 定义、`:338` 初始化为空，全仓无注册、无 notify。`SettingsManager` 是纯 300s TTL 缓存（`:337`），**没有任何文件监听**。权限规则的"热更新"靠 `MessageBus::reload_permission_rules`（`confirmation_bus/message_bus.rs:46`）由命令显式触发 —— `control_requests.rs:685` 的注释说的就是这件事。

**② 全局层 settings 无冲突。** 见 §2.2 ② —— 三方读两个文件名，但 key 不重叠。

**③ `hooks_maybe_enabled_for_event` 门控**（`agent/hooks.rs:36`）只是"该事件有没有启用 hook"的短路优化，`Err(_) => true` 为 fail-open。**它不是 managed 策略门控** —— CC 的 `disableAllHooks` / `allowManagedHooksOnly` 在 StarCode 完全没有对应物。这一项从「待查」转为 §2.3 的缺失项。

**④ `.star/` 的常用路径**

| 层 | 文件 / 目录 |
|---|---|
| `~/.star/` | `user-settings.json` `settings.json` `providers.json`(legacy) `installation_id` `model-cache.json` `mcp-oauth-tokens.json` `memory.md` `ignore` `commands/` `skills/` `agents/` `policies/` `i18n/` `extensions/` `marketplace/` `history/` `teams/` `transcripts/` `tmp/` `bin/` |
| `.star/`（项目） | `settings.json` `settings.local.json` `settings.jsonc` `permissions.json`(legacy) `permission_grants.json` `mcp.json` `hooks.json` `commands/` `skills/` `agents/` `i18n/` `lens/` `sessions/` `logs/` `history/` `tmp/checkpoints/` `file-history/` `images/` `extensions/` `agent-teams.json` `agent-teams/runs/` `pr_subscriptions/` `session_tags.json` `auto_compact.jsonl` `STAR.md`(legacy context) |

| 扩展能力 | 已确认的读取路径 |
|---|---|
| 项目工作流 | `Storage::project_workflows_dir()` 返回 `.star/workflows/`，支持 JS、JSON 和 Shell（`src/core/config/storage.rs:209`、`src/core/tools/workflow.rs:225`） |
| 自定义代理记忆 | `memory` 取 `user`、`project`、`local` 时分别读取 `~/.star/agent-memory/`、`.star/agent-memory/`、`.star/agent-memory-local/` 下的 `<id>/MEMORY.md` 前 200 行（`src/agent/subagent/runner.rs:358`、`src/agent/skills/custom.rs:290`） |

上述目录按需读取。目录是否已经创建，不能单独证明功能是否可用。`rules/`、`output-styles/`、`themes/` 和 `keybindings.json` 的文件加载仍需补齐或验证。`ThemeManager::new()` 当前加载 13 套预设（`src/ui/themes/theme.rs:123`）。

**⑤ 全局设置路径已统一。** `src/core/policy/settings_rules.rs:496` 和 `src/core/hooks/settings_hooks.rs:42` 均调用 `Storage::global_settings_path()`。

**⑥ `study_or_copy_projects/claude-code-main` 是 Claude Code v2.8.2**，包内文件 mtime 全为 2026-07-05 03:12（整包拷贝，时间戳无意义，以 `package.json` 版本为准）。落后当前文档约 3 个月。**结论：可用于 UI 层渲染参考，不可用于任何架构判断。**

#### 查完后新发现的两个问题

**A. 兜底路径丢审批模式 —— 已修（2026-10-13）。** `PolicyEngine::with_project_rules` 原先有 4 个构造点，只有主路径 `runtime_bootstrap.rs:40` 传了 `approval_mode`，另外 3 处 `unwrap_or_else` 兜底用 `PolicyEngineConfig::default()`：用户选 bypassPermissions/plan，runtime 一缺席确认判断就悄悄退回逐次询问。现已全部带上真实模式（新增 `StarAgent::approval_mode()` / `policy_approval_mode()` 做两个 `ApprovalMode` 枚举之间的转换）。

**B. `permissions.json` 与 `settings.json` 双格式并存。** `policy_engine.rs:66` 注释写明「装载 `.star/permissions.json`（旧格式）+ settings.json 的 `permissions` 段（新格式）」，对应 `storage.rs:167`。迁移到 `.claude/settings.json` 时要保住旧格式读取，否则老用户配置静默失效。

---

### 6. 旧 parity-* 文档的处置

`docs/parity-*.md` 系列（生成于 2026-09-06，基于 HEAD `80c5eb3` + 泄漏源码）**不再作为对标依据**，原因：

1. **结论已错**。已删除的 `parity-orphaned.md` 把 `PolicyEngine` 和 `ModelFallbackManager` 列为「从未构造」，但 `core/config/runtime_bootstrap.rs:45` 是 PolicyEngine 的唯一构造点，且经 `with_project_rules`（`core/policy/policy_engine.rs:184`）→ `load_project_permissions` → `load_permission_rules`（`core/policy/policy_engine.rs:215`）真实装载了磁盘规则。仓库 `CLAUDE.md` 当时也写着「`load_permission_rules` 零调用者」，同样已修正。
2. **对着上一代架构**。泄漏源码是 v2.1.88（2026-03），官方文档已到 v2.1.2xx，中间 dynamic workflows、auto mode 默认化、tool search 默认开启、35+ hook 事件、`.claude/rules/` 条件加载等全是新的。
3. **完成度自评不可信**。标着 ✅ 100% 的项（如 Explore UI、Tool 渲染）是 UI 渲染格式，与 harness 架构对标是两件事。

**仍可参考**：曾保留过 `ui-tool-render.md`（终端渲染对比）与 `ui-benchmark-ccb.md`（UI 视觉基准），均已随文档清理被删除（commit `18c5f0c`，git 历史可取回）；UI 层观察不再有活文档。

**已执行的处置（2026-10-13）**：

- **已删除 5 份整体作废的**：`parity-overview.md`、`parity-agent.md`、`parity-commands.md`、`parity-orphaned.md`、`parity-edge-cases.md`。删除前逐条写明作废原因，其中 `parity-orphaned.md` 列出了被证伪的三项（PolicyEngine、ModelFallbackManager、Workflow）。git 历史中仍可取回。
- **保留过的 5 份 UI 层的**（`parity-task.md`、`parity-progress.md`、`parity-permission.md`、`parity-tool-render-gaps.md`、`parity-ui-framework.md`）不久后随 `.docs/` 目录一起被清理（commit `18c5f0c`），现在**全部不存在**；本文是唯一有哪些对齐结论仍有效的地方。
- `CLAUDE.md` 增加对标文档指针，并说明 `PolicyEngine::load_permission_rules` 在生产路径上生效、`WebBrowserTool` 已从源码树移除。旧模块路径的后续变化见 §2.3。
- `README.md` 未引用 `parity-*.md`，无需改动。

---

### 7. 对标复查（2026-11-13，官方 v2.1.296–323）

快照（2026-10-13）一个月后按官方 changelog + 各功能域文档复查一遍，找出 §2.3 没列的缺口。验证口径同 §0：构造点/读取点 grep 过才算数。复查方式说明：本轮原计划派多个子 agent 分头查，但本会话内 Agent 子 agent 工具实际不可调用，改为主线程并行检索完成。

#### 7.1 快照后官方新增、StarCode 无对应物

| 官方功能（版本） | StarCode 现状 | 证据 |
|---|---|---|
| Code Mode：实验性 opt-in，Claude 写 JS 调用工具（2.1.323） | ❌ 无对应物 | 全仓无 code-mode 概念 |
| idle compaction：>200K token 且闲置 ~54 分钟自动压缩；`idleCompaction` 设置 + `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`（2.1.299） | ❌ compact/ 14 个文件无 idle 概念（grep 0 命中）；已有 time-based（工作时段）变体可借力 | `agent/compact/` |
| fork subagents 在 `-p`/SDK/桌面默认开启，`CLAUDE_CODE_FORK_SUBAGENT` 可关（2.1.302） | ❌ 有 `/fork` 命令，无 fork-subagent 机制 | `commands/mod.rs` fork 分支 |
| plugin.json `engines["claude-code"]` 版本门控：范围外不安装/不更新/不加载（2.1.323） | ❌ 插件体系不认识 engines 字段 | 全仓 `"engines"` 0 命中 |
| hooks 长跑每 30s 心跳，防宿主把 `-p`/SDK 会话判成 hung（2.1.323） | ❌ | |
| subagent frontmatter `autoCompactWindow`（2.1.296）、`CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL`（2.1.296） | ❌ 并入 §3 P2 的 subagent 字段缺口 | |
| Read 工具 `allow_large`（2.1.296） | ❌ | |
| `CLAUDE_CODE_AUTO_MODE_MODEL`（2.1.302/323）、`/auto-mode-setup`（2.1.304） | ❌ 并入 §3 P3 auto mode 分类器缺口 | |
| `CLAUDE_CODE_DISABLE_FILE_MENTIONS`、`--shutdown-drain-sec`、`claude plugin eval --disallow-tools`（2.1.299）、`CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES`（2.1.318/323）、`CLAUDE_CODE_RESUME_HINT_COMMAND`（2.1.323） | ❌ | |
| MCP：allow 规则匹配收紧（2.1.299）、tool description 上限 2048→4096（2.1.296）、调用 >2 分钟自动转后台（`CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS`） | ⚠️ 自动后台化未见对应；匹配语义未复查 | MCP 相关文件无截断/后台化逻辑 |

#### 7.2 快照前就有、但 §2.3 缺失表漏列的

| 项 | 官方形态 | StarCode 现状 | 证据 |
|---|---|---|---|
| keybindings.json 上下文感知重绑定（v2.1.205+；contexts：Doctor/Scroll/Agents/Pane/AbovePromptInput…） | settings 层文件，按键位上下文重绑 | `/keybindings` 只打印静态速查表；全仓无 keybindings.json 读取 | ❌ `commands/parity/core.rs:624` |
| statusline 自定义脚本（settings 键 `statusLine: {type:"command"}`，stdin 收 JSON，输出替换状态栏） | 用户脚本自定义状态栏 | `/statusline` 只展示状态 + verbose/vim 开关，无脚本机制 | ❌ `commands/parity/core.rs:674` |
| 自定义 output style 文件（`.claude/output-styles/*.md`，整段替换系统提示对应节） | markdown 文件即风格 | 只有 default/concise/verbose 三档枚举 | ❌ `commands/parity/core.rs:488`、`commands/config.rs:109` |
| hook handler 字段 `if` / `once` / `statusMessage` / exec-form `args` | §1.2 列明的官方设计（§4 也列为"可抄"） | settings_hooks 只解析 `timeout` | ❌ `core/hooks/settings_hooks.rs:161` |
| settings 键 `cleanupPeriodDays`（transcript 保留期清理）、`includeCoAuthoredBy`（commit 署名开关）、`spinnerTipsEnabled` | 各自独立小功能 | 全无（grep 0 命中） | ❌ |
| 模型门控四键的 settings 侧形态：`modelPicker` / `availableModels` / `modelSettings` / `fallbackModel` | §1.1 的合并例外 | settings 层无这些键；fallback **功能**本身有（`STAR_FALLBACK_MODEL`/`STAR_FALLBACK_BASE_URL`） | ❌/✅ `agent/agent_llm.rs:941` |
| SKILL.md frontmatter `license` | 官方字段（复制官方 skill 时随文件进来） | `SkillMetadata` 无此字段；serde 默认忽略未知字段，不致解析失败，补字段是为捕获元数据 | ❌ `agent/skills/loader.rs:34` |

#### 7.3 本轮排除的假缺口

- **模型 fallback**：有。`STAR_FALLBACK_MODEL`/`STAR_FALLBACK_BASE_URL`（`agent/agent_llm.rs:941`、`agent_loop.rs:223`）+ ModelFallbackManager（`agent/agent_core.rs`）。
- **环境变量体系**：~60 个 `STAR_*` 可调项已在，缺的只是 §7.1 所列具体功能键。
- **`STAR_CONFIG_DIR`**：已实现（§2.3 该行已订正）——复查时发现基线过期。
