# 第 1 章 项目概览与阅读指南

> 状态：2026-12-19 文档书重整。目录结构、章节声明与命令以仓库当前内容和 `book.toml` 为准。

本目录是 StarCode CLI 的 mdBook 文档书源目录（`book.toml` 中 `src = "docs"`）。全书按“总览 → 使用配置 → 架构设计 → 开发规范 → 兼容差距 → 验证记录 → 运行自省与受控进化”组织为 16 章，每章对应一个主题文件；已结案的调查、事故记录与一次性计划保留在 `docs/archive/`。

## 1.1 项目概览

StarCode 是 Rust TUI coding agent，使用 ratatui 0.30、crossterm、tokio，兼容 OpenAI-style 与 Anthropic-style provider。一个 crate：`src/lib.rs` + `src/main.rs`。仓库级开发约束以根目录 `CLAUDE.md` 为准；本书补充使用、架构设计、兼容基线与验证记录。

文档范围分为两类：

- **活文档**：`docs/NN-*.md`（第 1 章为 `docs/README.md`），描述当前有效的设计、使用、规范与基线，随代码与测试更新。
- **历史归档**：`docs/archive/`，保留当次调查、事故、计划与验证快照；不代表当前实现状态。

## 1.2 按角色选择阅读路线

| 我想了解 | 建议阅读顺序 |
| --- | --- |
| 首次了解 StarCode | [第 1 章 项目概览与阅读指南](README.md) → [第 9 章 兼容基线](09-compatibility-baseline.md) → [第 10 章 未实现项分板](10-implementation-gaps.md) |
| 使用与配置 | [第 2 章 配置、多模态与视觉](02-configuration-and-multimodal.md)（另见英文专章 [第 15 章 Shortcut Conflict Resolution](15-keybinding-conflicts.md)） → [第 7 章 权限与 Auto 模式](07-permissions-and-auto-mode.md) → [第 12 章 验证记录与需求清单](12-validation-and-requirements.md) |
| 架构与核心实现 | [第 3 章 Agent 间消息互通](03-agent-messaging.md) → [第 4 章 工具编排与子代理委派](04-tool-orchestration-and-delegation.md) → [第 5 章 提示词与上下文工程](05-prompt-and-context.md) → [第 6 章 Thinking 块与 TUI 呈现](06-thinking-and-tui.md) → [第 7 章 权限与 Auto 模式](07-permissions-and-auto-mode.md) |
| 参与 Rust 开发 / 对齐参考实现 | [第 8 章 开发规范与参考适配](08-development-standards.md) → [第 9 章 兼容基线](09-compatibility-baseline.md) → [第 10 章 未实现项分板](10-implementation-gaps.md) |
| 运行自省与受控进化 | [第 13 章 运行自省与受控自我进化](13-runtime-self-evolution.md) → [第 8 章 开发规范与参考适配](08-development-standards.md) → [第 10 章 未实现项分板](10-implementation-gaps.md) |
| 需求背景与验证证据 | [第 12 章 验证记录与需求清单](12-validation-and-requirements.md) → [第 11 章 CCB 细节对标快照](11-ccb-snapshot.md) → [第 10 章 未实现项分板](10-implementation-gaps.md) → [历史归档](archive/README.md) |

## 1.3 全书章节索引

| 部分 | 章节 | 主题 |
| --- | --- | --- |
| 总览 | [第 1 章 项目概览与阅读指南](README.md) | 项目定位、阅读路线、章节索引、文档约定与构建方式 |
| 使用与配置 | [第 2 章 配置、多模态与视觉](02-configuration-and-multimodal.md)（另见英文专章 [第 15 章 Shortcut Conflict Resolution](15-keybinding-conflicts.md)） | 模型配置与外部配置复用、图片附件、原生/纯文本视觉、流式空闲超时 |
| 架构与设计 | [第 3 章 Agent 间消息互通](03-agent-messaging.md) | hub、邮箱、局域网互通、输入子代理、幂等/唤醒边界 |
| 架构与设计 | [第 4 章 工具编排与子代理委派](04-tool-orchestration-and-delegation.md) | Workflow 工具桥与结果隔离、子代理范围、单问题派单与证据交接 |
| 架构与设计 | [第 5 章 提示词与上下文工程](05-prompt-and-context.md) | 提示词分层、Read/输出/压缩契约与验证方法 |
| 架构与设计 | [第 6 章 Thinking 块与 TUI 呈现](06-thinking-and-tui.md) | Thinking 状态机与附录（工具名、展示名、闪屏、Bash 权限、CodebaseSearch 检索）、主题配色与渲染约定 |
| 架构与设计 | [第 7 章 权限与 Auto 模式](07-permissions-and-auto-mode.md) | Auto 普通项目编辑快路径、接线位置与验证要求 |
| 开发规范 | [第 8 章 开发规范与参考适配](08-development-standards.md) | Rust 编码规范、参考源码定位/核查/转换/汇报流程 |
| 兼容与差距 | [第 9 章 兼容基线](09-compatibility-baseline.md) | Claude Code 官方设计基线、StarCode 现状、差距矩阵与验证范围 |
| 兼容与差距 | [第 10 章 未实现项分板](10-implementation-gaps.md) | P0–P3 未实现/未接线/受限能力清单与处理顺序 |
| 兼容与差距 | [第 11 章 CCB 细节对标快照](11-ccb-snapshot.md) | 多 Agent 等专项差距、修复记录与验证工具面 |
| 验证与记录 | [第 12 章 验证记录与需求清单](12-validation-and-requirements.md) | macOS Keychain 验证门与验收边界、功能与修复需求清单 |
| 运行自省与受控进化 | [第 13 章 运行自省与受控自我进化](13-runtime-self-evolution.md) | Runtime Journal、确定性诊断、反思去噪、受控 playbook 与 `/evolve` 入口 |
| 验证与记录 | [第 14 章 功能审查与修复验收](14-functional-remediation.md) | 六项 P1 当前行为与入口证据、六项 P2 待办及能力边界 |
| 使用与配置 | [第 15 章 Shortcut Conflict Resolution and Keymap Configuration](15-keybinding-conflicts.md) | Shortcut conflict layers, Ctrl+X leader chords, user keymap overrides, terminal release config, diagnostics (English chapter by explicit request) |
| 架构与设计 | [第 16 章 Bash Execution](16-bash-environment-and-cwd.md) | Shell environment snapshot, Bash-only CWD persistence via `pwd` writeback, `STAR_ENV_FILE` hook env persistence (English chapter by explicit request) |
| 附录 | [历史归档说明](archive/README.md) | 已结案调查、事故记录、一次性计划与历史验证快照（附 20 篇归档索引） |

当前功能审查与六项 P1 修复状态见[第 14 章 功能审查与修复验收](14-functional-remediation.md)；原始发现独立归档，避免混淆初始基线与修复后状态。

## 1.4 章节与文件命名

- 第 2–16 章文件统一命名为 `docs/NN-<主题>.md`；第 1 章使用 `docs/README.md` 作为 mdBook 首页。
- 章节标题为 `# 第 N 章 …`，章内小节按 `## N.M` 编号；合并自多篇文档时保留原小节标题、内部编号（便于对应源码注释中的 `§` 引用）与历史证据，并在章首说明状态口径。
- 章节分组与顺序由 `docs/SUMMARY.md` 定义（Part / 章两级目录）。新增、合并、移动或重命名章节文件时，先更新 `SUMMARY.md` 与本页索引。
- 源码注释引用活文档时使用新章节文件名（如 `docs/03-agent-messaging.md`），不再使用已合并的旧文件名。

## 1.5 文档约定

- **活文档**放在 `docs/` 根目录；结案报告、事故记录和一次性计划移入 `docs/archive/`，保留历史，不在正文中当作当前能力依据。
- **状态声明必须可核查**：写清日期、范围与验证命令；历史测试数字只代表当次记录，当前门禁以 `CLAUDE.md` 和实际运行结果为准。
- **移动或重命名文档**前先搜索 `src/`、`CLAUDE.md`、`Cargo.toml` 与其他文档中的引用；移动时使用 `git mv`，并同步更新链接、`SUMMARY.md` 与本页索引。
- **新增文档**后同步更新 `docs/SUMMARY.md` 和本页章节索引；正文默认使用中文（第 15、16 章 `15-keybinding-conflicts.md`、`16-bash-environment-and-cwd.md` 按用户明确要求使用英文），保留真实的代码路径、环境变量、模型名与 URL。
- **归档文档**保持原样作为证据，不更新其中的当前状态；若活文档迁移导致归档中的 Markdown 链接失效，只做最小链接目标修正，不改写历史内容。

## 1.6 构建文档书

仓库根目录的 `book.toml` 将 `docs/` 设为 mdBook 源目录，构建输出写入被忽略的 `target/mdbook/`：

```bash
mdbook serve   # 本地预览
mdbook build   # 输出静态站点到 target/mdbook
```

修改 Markdown 后至少检查以下事项：

- `docs/SUMMARY.md` 中列出的文件全部存在；
- 文档间相对链接与站内锚点可解析；
- 新增或改名的章节已同步到 `docs/SUMMARY.md`、本页索引及源码/`CLAUDE.md` 中的引用。
