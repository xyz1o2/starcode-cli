# 历史归档

- [2026-12-23 sc-dev-m 功能审查原始记录](2026-12-23-functional-audit.zh-CN.md)，修复后状态见[第 14 章](../14-functional-remediation.md)。

本目录保存已结案或过时的一次性调查、实施计划、事故记录与历史验证快照。它们保留当时的证据、推断和验证结果，**不代表当前代码状态或当前门禁结论**。

- 需要了解当前行为时，先读 `docs/` 根目录的活文档，并用源码与测试重新核实。
- 归档文档中的旧文件路径、测试数量和引用链接只按历史语境阅读；不要据此修改当前实现。
- 新归档文件使用日期前缀（`YYYY-MM-DD-<主题>.md` 或 `.zh-CN.md`），移动时使用 `git mv`，并在 `docs/SUMMARY.md` 追加条目。

## 归档索引

- [2027-01-01 硬编码与架构耦合审计（分批）](2027-01-01-hardcoded-audit.zh-CN.md)
- [2026-11-16 `.code` 多 Agent、Explore 与 `/poor` 源码考察](2026-11-16-reference-agent-explore-poor.md)
- [2026-11-17 CCB 问题清单核查](2026-11-17-ccb-issue-verification.md)
- [2026-11-21 MCP 与命令补全离线验收](2026-11-21-mcp-completion-offline-validation.md)
- [2026-11-22 历史搜索原文恢复调查](2026-11-22-history-search-full-text-validation.md)
- [2026-11-22 快速打开输入同步调查](2026-11-22-quick-open-input-validation.md)
- [2026-11-22 会话浏览器 j/k 搜索回归](2026-11-22-session-browser-search-validation.md)
- [2026-12-03 Bash 运行监督第一阶段实施计划](2026-12-03-bash-runtime-supervisor-plan.zh-CN.md)
- [2026-12-03 全工具智能运行监督与权限 Judge 调研](2026-12-03-tool-runtime-supervisor-research.zh-CN.md)
- [2026-12-05 Explore / main 协调修复计划与验收](2026-12-05-explore-main-coordination-plan.zh-CN.md)
- [2026-12-05 Tabby 偶发花屏调查结论](2026-12-05-tabby-rendering-corruption.zh-CN.md)
- [2026-12-10 非合并优化提交审计与修复记录](2026-12-10-optimization-audit.md)
- [CallGraph SQLite 持久化设计](callgraph-persistence-design.zh-CN.md)
- [CodebaseSearch 索引建不出来与无限重试](codebase-search-index-incident.zh-CN.md)
- [Extension Marketplace 官方索引排查](extension-marketplace-official-index.zh-CN.md)
- [MCP 插件生态 / Skill 路由问题分析](mcp-plugin-skill-line-issues.zh-CN.md)
- [StarCode 项目问题分析报告](project-issues-report.zh-CN.md)
- [去掉源码级内置 skills，保留用户配置](remove-builtin-skills.keep-user-config.zh-CN.md)
- [用户 SKILL.md frontmatter 语义实现说明](skill-frontmatter-implementation.zh-CN.md)
- [用户 SKILL.md frontmatter 语义实现方案](skill-frontmatter-plan.zh-CN.md)
- [任务面板接入 goal 进度条](task-panel-goal-progress.zh-CN.md)
