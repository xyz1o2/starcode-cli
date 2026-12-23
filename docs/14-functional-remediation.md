# 第 14 章 功能审查与修复验收

## 14.1 初始基线与范围

2026-12-23 在现有工作区审查 sc-dev-m，冻结 HEAD 为 479d23e31720c106fcb125594203d64c6371e130，开始和结束工作区干净。完整的十二项初始发现、精确源码行号、调用链、复现、验收点和未覆盖范围保留在[原始审查记录](archive/2026-12-23-functional-audit.zh-CN.md)，归档不随后续修复改写。本文跟踪当前修复状态，不能把初始发现直接当作修复后的现状。

本轮先修 F1–F6 六项 P1；F7–F12 六项 P2 保持待办。直接在 sc-dev-m 本地实施，不提交、推送或调用真实外部模型/MCP 业务写入。验证使用本地 mock、独立进程和 TEMP 配置，保护用户真实配置。

## 14.2 修复与验收台账

| ID | 级别 | 初始缺口与影响 | 本轮状态 | 必须验收 |
|---|---|---|---|---|
| F1 | P1 | TUI 恢复无租约，多窗口完整快照互相覆盖 | 待修 | CLI/TUI 统一所有权、切换失败回退、第二持有者不能写回、释放后重开 |
| F2 | P1 | 注册 MCP 包装器忽略取消，远端执行占全局锁 | 待修 | 初始化→注册→执行器的慢调用取消/stop、另一服务可操作、竞态清理、整体预算 |
| F3 | P1 | MCP refresh 不撤销 disabled/删除项及旧 schema | 待修 | manager/registry/ToolSearch/schema/执行一致，刷新失败与 in-flight 策略 |
| F4 | P1 | STAR_CONFIG_DIR 仍混入默认用户插件和设置 | 待修 | 默认根坏 fixture、新根有效，不串读写，不吞安全配置错误 |
| F5 | P1 | -d 被早期 MCP/Git/Doctor 分发忽略，操作错项目 | 待修 | 真实 binary A/B 项目、无 -d、相对/无效目录、安全 Git 命令 |
| F6 | P1 | headless 保存错误丢弃、秒级 ID 可覆盖、模式不一致 | 待修 | 唯一 ID/租约、确定性写失败、并发、取消与各输出模式终态 |
| F7 | P2 | SelfConfig 工具结果预算声明与实际处理未接通 | 待办 | 真实消息链改值生效、完整结果可找回、Unicode 和最近结果保护 |
| F8 | P2 | MCP 大结果缺接收界限、保留清理和磁盘配额 | 待办 | 有界接收、峰值内存、配额/过期/写失败 |
| F9 | P2 | MCP 图片/音频/资源/structuredContent 在包装器丢失 | 待办 | 多类型结果保真、UI/模型输入、不静默空成功 |
| F10 | P2 | 早期 CLI 未初始化 i18n，列表显示 key 丢服务器名 | 待办 | 独立进程英文/中文 list/status/错误消息 |
| F11 | P2 | MCP 子命令失败仍退出 0 | 待办 | 真进程错误与成功退出码，不能只看 stderr |
| F12 | P2 | hook disable/managed-only/if 限制未消费 | 待办 | 来源/条件门控、坏值反馈、保留 once/args |

## 14.3 能力边界

- 主模型路径为 OpenAI Chat Completions 与 Anthropic；Responses、Zen Gemini 原生与 SystemOne 未接入。模块存在不代表主对话支持，SystemOne 是否适合聊天另行决定。
- 内建 /chrome 仅连接 CDP 和列 targets；导航、截图等后端占位不算完成。自配 DevTools MCP 是可选外部能力。
- Bash 原生沙箱默认关闭、opt-in；Windows 原生 PowerShell 不支持，WSL 可用不等于已隔离。自定义规则当前明确拒绝；hooks、!、MCP 不属于统一 OS 隔离范围。
- memory 200 行/25 KiB、最近工具结果保护和 ToolSearch 正文、调用边歧义 UI 提示已有实现与初始定向证据，不重复报旧问题。ProjectMap 已递归检查 freshness，但大仓库成本未量化。

## 14.4 本轮验证

实施前：当前库测试/binary 离线构建成功，16 项定向测试通过，1 项因默认用户扩展清单坏 JSON 在断言前阻断，1 个 Unix-only 筛选在 Windows 为 0 项，详见原始记录。修复后的实际命令、退出码、数量、剩余限制将在完成六项实现后写入本节；此处不预先宣称通过。
