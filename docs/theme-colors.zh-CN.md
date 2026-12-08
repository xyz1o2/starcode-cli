# 主题配色与渲染约定

## 目标与范围

应用自身绘制的 TUI 颜色必须来自当前 `Theme`，包括聊天正文、Markdown、代码与 diff 高亮、输入状态、搜索与选区、弹窗、状态信息和通用控件。切换主题后，已完成的历史消息和流式内容必须同时重新着色，不能只更新新内容。

本规范先于实现建立。验收以实际代码和测试为准，不能把搜索命中数或未运行的检查当作完成证据。

## 已确认的问题

- `muted_style` / `muted_dim_style` 仍返回固定深灰；调用这些辅助函数不等于已接主题。
- 搜索、输入边框、帮助和输入弹窗、Marketplace、搜索/历史/快速打开等界面存在固定命名色或 RGB。
- Markdown 标题、链接、引用、列表、内联代码、表格，以及语法高亮和 diff 有独立固定色源；syntect 始终选用暗色方案。
- 文档缓存包含主题名称，但条目行缓存不一定随之清空，因此只重建外层文档不足以保证历史消息换色。
- `ThemeManager::current_theme()` 已有共享快照；深层渲染辅助函数需要一致的主题上下文，不能因另一个状态实例切换主题而串色。

## 语义色映射

| 显示语义 | 主题字段 |
| --- | --- |
| 普通正文 | `foreground`，消息类型可使用 `user_fg` / `assistant_fg` |
| 辅助文字、禁用状态 | `subtle` / `inactive`；更弱提示额外使用 `DIM` |
| 标题、焦点和活动指示 | `primary` / `secondary` / `info` |
| 边框、输入框 | `border` / `input_border` / `input_fg` |
| 成功、警告、错误 | `success` / `warning` / `error` |
| 选中项、文本选区与搜索命中 | `selection_bg` 搭配 `foreground`，不固定黑字或白字 |
| 代码与语法 token | `code_fg` / `code_bg` 和 `keyword` / `string` / `comment` / `function` |
| diff | `diff_added` / `diff_removed` 及对应 dimmed、word 字段 |
| 思考内容与工具输出 | 对应 `thinking_*` / `tool_*` 字段 |
| 链接 | `link_fg` |

状态区分必须保留；不能为消除硬编码把成功、错误、警告全部改成同一个强调色。所有预设及自定义调色板共享这些语义，不新增另一套与主题脱节的色表。

## 主题上下文与缓存

1. 持有 `ChatState` 或 `&Theme` 的代码优先读取该实例的主题。
2. 无状态的深层渲染辅助函数复用 `ThemeManager::current_theme()`；真实绘制及直接条目渲染入口建立作用域主题，退出时恢复，避免多状态或测试互相污染。不得在组件里临时构造 `Theme::default_dark()` 代替当前主题。
3. 次要文字辅助样式读取当前主题的 `subtle`，不再固定 `DarkGray`。
4. 缓存以完整调色板而非仅主题名识别颜色变化；主题变化必须同时刷新文档、条目行、高度与增量渲染缓存。
5. 渲染只允许调整布局记忆和 memoization，不在 render 中推进业务状态或切换主题。

## 合理例外

- `Color::Reset` 表示继承终端默认背景/前景，不是固定 RGB 色；保留透明终端行为。
- 工具或用户提供的原始 ANSI 可以保留，应用自行生成的语法/状态颜色不属于这一例外。
- 主题选择器的预览色块展示候选主题，必须保留候选色；选择器外壳仍使用当前主题。
- 调色板定义、颜色转换/混色算法与测试构造本身可以出现颜色字面量。
- 输入 ghost hint 既有固定中性灰设计先保持兼容，其他应用颜色不得借此例外绕过主题。
- 纯文本/headless CLI 的外部终端协议不纳入 TUI 调色板替换。

## 实施顺序与符号范围

编辑前使用 `Grep` 检查定义及调用；按以下依赖顺序实施：

1. `Theme`、`ThemeManager`、`muted_style`、`muted_dim_style`：统一上下文和语义色源。
2. `render_chat_lines`、`DocumentKey`、`render_entry_lines`、选区与搜索高亮、实际 UI 绘制入口：修复真实调用链和缓存。
3. 组件渲染器与通用控件：移除应用自身固定色，保留主题预览及终端继承。
4. Markdown/表格、syntect、diff 和预览渲染器：使用同一主题语义色。
5. 回归测试与快照：验证深色、浅色及自定义调色板，核对残留固定颜色的用途。

## 验收

必须覆盖以下行为：

- 次要文字和基础控件使用自定义主题色，主题作用域可以嵌套并安全恢复。
- 搜索命中、鼠标选区与输入状态在浅色和深色主题中不再使用固定黑白/ANSI 色组合。
- Markdown 标题、代码、表格、diff 与语法 token 跟随主题语义字段。
- 相同主题名称但调色板不同不能复用旧色缓存；不切主题时继续复用缓存。
- 切换主题时，历史消息、流式消息和已缓存内容重新着色。
- 保留外部 ANSI、终端默认背景和候选主题预览；快照变化仅更新与本次修复有关的基线。

项目命令：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked`、相关 `cargo test --lib <filter> -- --test-threads=1`，条件允许时执行完整 lib 测试。测试必须单线程。构建环境缺失依赖、编译失败或快照差异均需如实记录，不声称未运行的检查已通过。

### 当前验收状态

已按上述顺序完成主题上下文、语义配色、组件与内容渲染、主题切换缓存的修复，并更新受影响的 UI 快照。静态复核在 `src/ui`（排除预设及测试）和 Markdown、表格、语法高亮实现中未再确认新的应用固定色绕过；这不等于已验证所有真实终端下的外观和对比度。

以下命令均在仓库根目录执行：

| 检查 | 实际结果 | 范围与限制 |
| --- | --- | --- |
| `cargo check --workspace --all-targets --locked` | 退出 0 | 全目标编译检查；仍有 `anyhow` 未使用依赖警告 |
| `cargo test --lib theme -- --test-threads=1` | 退出 0，13 项通过 | 不跳过用例的主题专项回归；按名称筛选，不等同于全部 UI 测试 |
| 下方 UI 复验命令（未设置 `UPDATE_SNAPSHOTS`） | 退出 0，933 项通过 | 明确排除下列 5 项非配色失败，不代表整个 UI 套件通过 |
| `cargo test --lib utils::syntax_highlight::tests:: -- --test-threads=1` | 退出 0，6 项通过 | 语法高亮及主题语义色 |
| `cargo test --lib utils::markdown_parser:: -- --test-threads=1` | 退出 0，58 项通过 | Markdown、表格及代码块 |
| `git diff --name-only -z -- '*.rs' \| xargs -0 -r rustfmt --edition 2021 --config skip_children=true --check` | 退出 0 | 仅工作树已修改的受版本控制 Rust 文件，不递归检查未修改子模块 |
| `git diff --check` | 退出 0 | 工作树差异空白检查 |
| `cargo fmt --all -- --check` | 退出 1 | 全仓仍有格式差异，涉及 `src/core/tools/ask_user_question.rs`、`src/entry.rs`、`src/ui/events/clipboard_paste.rs`、`src/ui/events/input/ask_user_question.rs`；未为本任务顺带改写这些非配色文件 |
| 最近一次 `cargo test --workspace --lib -- --test-threads=1` | 退出 101，3361 项通过、11 项失败、8 项忽略 | 全仓验收未通过，失败明细见下文 |

最终 UI 复验命令：

```bash
cargo test --lib ui:: -- --test-threads=1 \
  --skip command_completion_covers_full_input_width \
  --skip command_completion_fits_short_narrow_terminal \
  --skip non_git_directory_uses_the_embedded_search_backend \
  --skip path_truncation_uses_character_boundaries_and_display_width \
  --skip log_selector_ignores_unbound_shortcuts_without_changing_search
```

未排除失败项时，最近一次 UI 测试实际为 933 项通过、5 项失败，退出 101。这 5 项分别是两项命令补全快照的 `▶` / `>` 字符差异、两项搜索路径格式/截断断言，以及一项未绑定快捷键断言；没有通过更新无关快照或放宽断言掩盖它们。

已对照这三处文件的工作树差异：`command_suggestions.rs` 的改动是主题参数传递和主题作用域，`highlight/search.rs` 的改动是预览/命中样式，`bg_agent.rs` 的改动是主题切换统一进入 `state.set_theme()`。本次没有改动上述失败涉及的箭头字符、路径处理或快捷键断言，因此不将它们归入配色修复；但未在干净基线单独复跑这些用例，不能据此声称已证明它们在改动前也失败。

最近一次完整 lib 测试除此之外还失败于核心工具指南长度限制、提示词标识符白名单、两项 i18n 字典一致性、流式会话事件顺序，以及 Unicode 截断断言。以上不作为本次配色修复已通过的检查，也不扩展本任务去修改这些功能。

未进行真实交互终端的逐主题人工截图/对比度验收；本轮未执行 release build、clippy、doc test 或全部 integration targets。
