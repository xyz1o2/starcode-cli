/// Agent 任务渲染组件 — 单 Agent 渐进式折叠展示
///
/// `renderToolUseProgressMessage`，实现三级展示：
/// 1. 精简模式 (Condensed): 一行汇总 "In progress... · N tools · tokens"
/// 2. 分组模式 (Grouped): 最后 N 条进度 + "+N more" 提示
/// 3. Verbose/Transcript: 完整子消息列表
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::types::{AgentTaskStatus, ChatEntry};
use crate::ui::state::ChatState;
use crate::ui::themes::Theme;

/// 分组模式下最多显示的进度消息数（MAX_PROGRESS_MESSAGES_TO_SHOW = 3）
const MAX_PROGRESS_MESSAGES_TO_SHOW: usize = 3;

/// 渲染单个 Agent 任务条目
///
/// 返回多行 `Vec<Vec<Line>>`，每行是一个独立的渲染块：
/// - 头部汇总行（Agent 类型 + 描述 + 状态）
/// - 子消息列表（根据模式折叠/展开）
/// - 尾部提示（"+N more" 或 "Ctrl+O 展开"）
pub fn render_agent_task_entry(
    state: &ChatState,
    entry: &ChatEntry,
    area_width: u16,
    _entry_idx: usize,
) -> Vec<Vec<Line<'static>>> {
    if area_width == 0 {
        return Vec::new();
    }
    // 单张卡片优先从任务表取数，与分组卡片（`agent_group_render` 读任务表）
    // 保持一致；任务表查不到时回退到条目自身字段（会话恢复后仍可显示）。
    let entry = &effective_agent_entry(state, entry);
    let mut blocks = Vec::new();
    let is_transcript = state.is_transcript_mode;
    let theme = state.theme_manager.current();

    let is_bash = entry.agent_type.as_deref() == Some("BashTask");

    // ── 1. 头部汇总行 ──
    let header = render_agent_header(entry, area_width, theme, is_bash, is_transcript);
    blocks.push(header);

    // ── 2. 子消息列表 ──
    let sub_entries = entry.agent_sub_entries.as_deref().unwrap_or(&[]);
    let is_resolved = entry.agent_is_resolved.unwrap_or(false);
    let is_async = entry.agent_is_async.unwrap_or(false);
    if is_transcript {
        // 展开后仍保留终态摘要，空结果也不会使状态行消失。
        if is_resolved {
            blocks.push(render_done_line(state, entry, area_width, is_bash));
        }
        let sub_lines = if is_bash {
            render_bash_results(state, sub_entries, area_width)
        } else {
            render_sub_entries_verbose(state, sub_entries, area_width)
        };
        if !sub_lines.is_empty() {
            blocks.extend(sub_lines);
        }
    } else if is_resolved {
        // 已完成：精简一行 "Done"（含耗时）
        blocks.push(render_done_line(state, entry, area_width, is_bash));
    } else if sub_entries.is_empty() {
        // 初始化中
        blocks.push(wrap_task_spans(
            vec![Span::styled(
                format!(
                    "      {}",
                    entry
                        .agent_last_tool_info
                        .clone()
                        .unwrap_or_else(|| crate::core::i18n::t1("agent.initializing"))
                ),
                theme.subtle_style(),
            )],
            area_width,
        ));
    } else {
        // 分组模式：先把子条目折叠成“工具活动”行，再取尾部 N 条 + "+N more"。
        // 未完成调用保留当前动作；已有结果的调用由结果行承接，避免
        // "+N more" 按 call+result 双倍计数；连续相同的活动合并为 ×N。
        let activities = condense_sub_activities(sub_entries);
        let hidden_count = activities
            .len()
            .saturating_sub(MAX_PROGRESS_MESSAGES_TO_SHOW);
        let start = activities
            .len()
            .saturating_sub(MAX_PROGRESS_MESSAGES_TO_SHOW);

        for item in &activities[start..] {
            blocks.push(render_activity_line(state, item, area_width, is_bash));
        }

        if hidden_count > 0 {
            blocks.push(wrap_task_spans(
                vec![Span::styled(
                    format!(
                        "      +{} more tool {}",
                        hidden_count,
                        if hidden_count == 1 { "use" } else { "uses" }
                    ),
                    Style::default().fg(theme.inactive),
                )],
                area_width,
            ));
        }
    }

    // ── 3. 尾部提示 ──
    if !is_transcript && (!is_async || is_resolved) && has_expandable_entries(sub_entries) {
        // 与工具块的展开提示共用 `common::expand_hint`（样式一处，措辞各自给）。
        // 子代理块用的是 Ctrl+O，与工具块的 Tab 不是同一个按键。
        blocks.push(
            crate::ui::utils::render::wrap_spans_to_width(
                vec![Span::styled(
                    if is_bash {
                        crate::core::i18n::t1("agent.bash.expand")
                    } else {
                        crate::core::i18n::t1("agent.group.expand")
                    },
                    theme.subtle_style(),
                )],
                usize::from(area_width).max(1),
            )
            .into_iter()
            .map(Line::from)
            .collect(),
        );
    }

    blocks
}

/// 判断是否存在可展开的实际内容，避免空卡承诺有结果。
pub(super) fn has_expandable_entries(entries: &[ChatEntry]) -> bool {
    entries.iter().any(|entry| {
        !entry.content.trim().is_empty() || entry.tool_call.is_some() || entry.tool_result.is_some()
    })
}

/// 取渲染单张子代理卡片所用的条目：任务表里有同 ID 的记录时，以任务表为准
/// 覆盖条目字段；否则原样返回条目（会话恢复后任务表为空）。
///
/// 分组卡片一直读 `active_agent_tasks`，单张卡片若只读条目自身字段，升级为
/// 分组前后会显示不一致（展开内容、状态、耗时都不同）。
fn effective_agent_entry<'a>(
    state: &'a ChatState,
    entry: &'a ChatEntry,
) -> std::borrow::Cow<'a, ChatEntry> {
    let Some(task_id) = entry.agent_task_id.as_deref() else {
        return std::borrow::Cow::Borrowed(entry);
    };
    let Some(info) = state.active_agent_tasks.get(task_id) else {
        return std::borrow::Cow::Borrowed(entry);
    };
    let mut merged = entry.clone();
    merged.agent_description = Some(info.description.clone());
    merged.agent_status = Some(info.status.clone());
    merged.agent_tool_use_count = Some(info.tool_use_count);
    merged.agent_tokens = Some(info.tokens);
    merged.agent_is_resolved = Some(info.is_resolved);
    merged.agent_is_error = Some(info.is_error);
    merged.agent_is_async = Some(info.is_async);
    merged.agent_last_tool_info = info.last_tool_info.clone();
    merged.agent_name = info.name.clone();
    merged.agent_task_description = info.task_description.clone();
    merged.agent_sub_entries = Some(info.sub_entries.clone());
    std::borrow::Cow::Owned(merged)
}

/// 只解析后台通知的固定头部；输出里的同名字段不能覆盖真实退出码。
pub(super) fn bash_failure_summary(entries: &[ChatEntry]) -> Option<String> {
    entries.iter().rev().find_map(|entry| {
        let content = entry.content.strip_prefix("Command: ")?;
        let (header, output) = content.split_once("\n--- output tail ---\n")?;
        let (_, code) = header.rsplit_once("\nExit code: ")?;
        let code = code.trim().parse::<i32>().ok()?;
        let exit =
            crate::core::i18n::t1("agent.bash.exit_code").replace("{code}", &code.to_string());
        let clean = crate::ui::utils::render::strip_ansi_codes(output);
        let clean: String = clean
            .chars()
            .filter(|c| !c.is_control() || c.is_whitespace())
            .collect();
        let lines: Vec<_> = clean
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let reason = lines
            .iter()
            .copied()
            .find(|line| {
                let lower = line.to_lowercase();
                lower.starts_with("error")
                    || lower.starts_with("fatal")
                    || lower.contains("panicked at")
                    || lower.starts_with("assertion")
                    || lower.starts_with("test result: failed")
            })
            .or_else(|| lines.last().copied())
            .unwrap_or("(no output)");
        let reason = if reason == "(no output)" {
            crate::core::i18n::t1("agent.bash.no_output")
        } else {
            reason.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        Some(format!("{exit} — {reason}"))
    })
}

/// 原样展示已传入的命令结果尾部；只过滤终端控制字符，不解析 Markdown 或 XML。
pub(super) fn render_bash_results(
    state: &ChatState,
    entries: &[ChatEntry],
    area_width: u16,
) -> Vec<Vec<Line<'static>>> {
    use crate::ui::utils::render::wrap_char_ranges;

    if area_width == 0 {
        return Vec::new();
    }
    let prefix = if area_width >= 8 { "    " } else { "" };
    let width = usize::from(area_width).saturating_sub(prefix.len()).max(1);
    let style = state.theme_manager.current().subtle_style();
    let mut blocks = Vec::new();
    for entry in entries {
        let clean = crate::ui::utils::text::sanitize_agent_transcript_text(&entry.content);
        if clean.trim().is_empty() {
            continue;
        }
        // 按源行分别折行，保留空行以及结果尾部，不再套用普通子消息的行数上限。
        for source_line in clean.split('\n') {
            let chars: Vec<char> = source_line.chars().collect();
            let ranges = if chars.is_empty() {
                vec![(0, 0)]
            } else {
                wrap_char_ranges(&chars, width, width)
            };
            for (start, end) in ranges {
                let text: String = chars[start..end].iter().collect();
                blocks.push(vec![Line::from(Span::styled(
                    format!("{prefix}{text}"),
                    style,
                ))]);
            }
        }
    }
    blocks
}

/// 渲染 Agent 头部汇总行
///
/// 任务描述为主标题，类型与自定义名字退为次级元信息；统计仅在转录中显示。
fn render_agent_header(
    entry: &ChatEntry,
    area_width: u16,
    theme: &Theme,
    flat: bool,
    transcript: bool,
) -> Vec<Line<'static>> {
    let agent_type = entry.agent_type.as_deref().unwrap_or("agent");
    let description = entry.agent_description.as_deref().unwrap_or("");
    let status = entry
        .agent_status
        .as_ref()
        .unwrap_or(&AgentTaskStatus::Running);
    let tool_count = entry.agent_tool_use_count.unwrap_or(0);
    let tokens = entry.agent_tokens.unwrap_or(0);
    if agent_type == "BashTask" {
        return render_bash_task_header(description, status, area_width, transcript, theme);
    }
    let prefix = if flat { "  " } else { "├─ " };
    let mut spans = task_header_spans(
        description,
        entry.agent_name.as_deref(),
        agent_type,
        status,
        prefix,
        theme,
    );

    // 默认卡先回答任务是什么；诊断统计只在完整转录中展开。
    if transcript && (tool_count > 0 || tokens > 0) {
        spans.push(Span::styled(
            " · ".to_string(),
            Style::default().fg(theme.inactive),
        ));
        if tool_count > 0 {
            spans.push(Span::styled(
                format!(
                    "{} tool {}",
                    tool_count,
                    if tool_count == 1 { "use" } else { "uses" }
                ),
                Style::default().fg(theme.inactive),
            ));
        }
        if tokens > 0 {
            if tool_count > 0 {
                spans.push(Span::styled(
                    " · ".to_string(),
                    Style::default().fg(theme.inactive),
                ));
            }
            spans.push(Span::styled(
                format_tokens(tokens),
                Style::default().fg(theme.inactive),
            ));
        }
    }

    wrap_task_spans(spans, area_width)
}

/// 独立卡与组内卡共用任务优先的标题层级，不给统计预留挤占任务的列宽。
pub(super) fn task_header_spans(
    description: &str,
    name: Option<&str>,
    agent_type: &str,
    status: &AgentTaskStatus,
    prefix: &str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let label = crate::ui::utils::format::agent_task_display_name(agent_type);
    let description = if agent_type == "BashTask" {
        // 命令参数中的连续空格可能有语义，不能像普通任务描述那样全部压缩。
        description.lines().collect::<Vec<_>>().join(" ")
    } else {
        description.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    if agent_type == "BashTask" && !description.is_empty() {
        let mut spans = vec![
            Span::styled(prefix.to_string(), theme.subtle_style()),
            Span::styled(
                label.clone(),
                Style::default()
                    .fg(theme.primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("("),
            Span::raw(description),
            Span::raw(")"),
        ];
        if let Some(name) = name
            .map(str::trim)
            .filter(|name| !name.is_empty() && *name != label)
        {
            spans.push(Span::styled(format!(" · {name}"), theme.subtle_style()));
        }
        return spans;
    }
    let title = if description.is_empty() {
        label.clone()
    } else {
        description
    };
    let color = match status {
        AgentTaskStatus::Failed | AgentTaskStatus::Rejected => theme.error,
        AgentTaskStatus::Killed => theme.inactive,
        AgentTaskStatus::Paused => theme.warning,
        _ => theme.foreground,
    };
    let mut spans = vec![
        Span::styled(prefix.to_string(), theme.subtle_style()),
        Span::styled(
            title.clone(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ];
    let mut metadata = Vec::new();
    if label != title {
        metadata.push(label.clone());
    }
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        if name != label && name != title {
            metadata.push(name.to_string());
        }
    }
    if !metadata.is_empty() {
        spans.push(Span::styled(
            format!(" · {}", metadata.join(" · ")),
            theme.subtle_style(),
        ));
    }
    spans
}

/// 后台命令与普通工具头使用同一视觉层级：默认一行摘要，转录保留完整命令。
/// 续行对齐到左括号后的命令正文，不能把长路径重新顶到聊天区左缘。
pub(super) fn render_bash_task_header(
    command: &str,
    status: &AgentTaskStatus,
    width: u16,
    transcript: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let mut spans = task_header_spans(command, None, "BashTask", status, "● ", theme);
    // 后台命令是独立工具块，不能用空白缩进伪装成上一条查询的续行。
    let color = match status {
        AgentTaskStatus::Completed => theme.tool_success,
        AgentTaskStatus::Failed | AgentTaskStatus::Rejected => theme.tool_error,
        AgentTaskStatus::Killed => theme.inactive,
        _ => theme.primary,
    };
    spans[0].style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    if !transcript {
        if crate::ui::utils::render::line_spans_display_width(&spans) > usize::from(width) {
            let suffix = if width >= 8 { "...)" } else { "…" };
            spans = crate::ui::utils::render::truncate_spans_to_width(
                &spans,
                usize::from(width).saturating_sub(crate::ui::utils::render::display_width(suffix)),
            );
            spans.push(Span::raw(suffix));
        }
        return vec![Line::from(spans)];
    }
    // 极窄终端先保证能放下正文；有足够宽度时才使用七列悬挂缩进。
    if width < 12 || spans.len() < 5 {
        return wrap_task_spans(spans, width);
    }
    let body = spans.split_off(3);
    crate::ui::utils::render::wrap_spans_to_width(body, usize::from(width) - 7)
        .into_iter()
        .enumerate()
        .map(|(row, body)| {
            let mut prefix = if row == 0 {
                spans.clone()
            } else {
                vec![Span::raw("       ")]
            };
            prefix.extend(body);
            Line::from(prefix)
        })
        .collect()
}

fn wrap_task_spans(spans: Vec<Span<'static>>, width: u16) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    crate::ui::utils::render::wrap_spans_to_width(spans, usize::from(width))
        .into_iter()
        .map(Line::from)
        .collect()
}

/// 渲染完成行
///
/// Done 格式:
/// `│  ⎿  Done (N tool uses · Nk tokens · Xs)`
fn render_done_line(
    state: &ChatState,
    entry: &ChatEntry,
    area_width: u16,
    flat: bool,
) -> Vec<Line<'static>> {
    let theme = state.theme_manager.current();
    let tool_count = entry.agent_tool_use_count.unwrap_or(0);
    let tokens = entry.agent_tokens.unwrap_or(0);
    let status = entry
        .agent_status
        .as_ref()
        .unwrap_or(&AgentTaskStatus::Completed);

    // 运行时把「部分完成」映射到 Failed，只在摘要里留 PARTIAL COMPLETION 标记；
    // 这里单独显示「部分完成」，与真正的失败区分（失败原因仍留在下方摘要行）。
    let partial = crate::ui::utils::format::is_partial_completion(
        status,
        entry.agent_last_tool_info.as_deref(),
        entry
            .agent_task_id
            .as_deref()
            .and_then(|id| state.active_agent_tasks.get(id))
            .and_then(|info| info.handoff_summary.as_deref()),
    );
    let (icon, color, label) = if partial {
        ("◐", theme.warning, crate::core::i18n::t1("agent.partial"))
    } else {
        match status {
            // 用户拒绝授权（对标 renderToolUseRejectedMessage）
            AgentTaskStatus::Rejected => {
                ("●", theme.error, crate::core::i18n::t1("agent.rejected"))
            }
            AgentTaskStatus::Failed => ("●", theme.error, crate::core::i18n::t1("agent.failed")),
            AgentTaskStatus::Killed => ("●", theme.inactive, crate::core::i18n::t1("agent.killed")),
            AgentTaskStatus::Paused => ("◐", theme.warning, crate::core::i18n::t1("agent.paused")),
            // 后台 agent 已交回控制权，不算"完成"
            AgentTaskStatus::Background => (
                "●",
                theme.inactive,
                crate::core::i18n::t1("agent.background"),
            ),
            _ if entry.agent_is_error.unwrap_or(false) => {
                ("●", theme.error, crate::core::i18n::t1("agent.failed"))
            }
            _ => ("●", theme.success, crate::core::i18n::t1("agent.done")),
        }
    };

    let mut spans = vec![
        // 树形前缀；BashTask 压平成缩进，并去掉 ⎿ 后重复的 ●
        Span::styled(
            if flat { "  " } else { "│  " },
            Style::default().fg(theme.inactive),
        ),
        Span::styled("⎿  ", Style::default().fg(theme.inactive)),
        // 状态图标和标签
        Span::styled(
            if flat {
                String::new()
            } else {
                format!("{} ", icon)
            },
            Style::default().fg(color),
        ),
        Span::styled(label.to_string(), Style::default().fg(color)),
    ];

    // 工具与 token 统计在转录中可查；默认终态只留下状态和耗时。
    let mut stats = Vec::new();
    if state.is_transcript_mode && tool_count > 0 {
        stats.push(format!(
            "{} tool {}",
            tool_count,
            if tool_count == 1 { "use" } else { "uses" }
        ));
    }
    if state.is_transcript_mode && tokens > 0 {
        stats.push(format_tokens(tokens));
    }
    // 耗时取 AgentTaskInfo 的冻结值，完成后不再增长
    if let Some(info) = entry
        .agent_task_id
        .as_ref()
        .and_then(|id| state.active_agent_tasks.get(id))
    {
        let elapsed = info.elapsed();
        if !elapsed.is_zero() {
            stats.push(super::agent_group_render::format_duration(elapsed));
        }
    }
    if !stats.is_empty() {
        spans.push(Span::styled(" (", Style::default().fg(theme.inactive)));
        spans.push(Span::styled(
            stats.join(" · "),
            Style::default().fg(theme.inactive),
        ));
        spans.push(Span::styled(")", Style::default().fg(theme.inactive)));
    }

    let mut lines = wrap_task_spans(spans, area_width);
    if matches!(
        status,
        AgentTaskStatus::Failed | AgentTaskStatus::Rejected | AgentTaskStatus::Paused
    ) {
        let bash_summary = flat
            .then(|| bash_failure_summary(entry.agent_sub_entries.as_deref().unwrap_or(&[])))
            .flatten();
        if let Some(reason) = bash_summary
            .as_deref()
            .or(entry.agent_last_tool_info.as_deref())
            .filter(|s| !s.is_empty())
        {
            let prefix = if area_width >= 10 { "      " } else { "" };
            let width = usize::from(area_width).saturating_sub(prefix.len()).max(1);
            // 「部分完成」已单独显示标签，摘要里的英文标记前缀去掉，原因与缺口说明保留。
            let reason = if partial {
                crate::ui::utils::format::strip_partial_prefix(reason)
            } else {
                reason
            };
            let summary = if state.is_transcript_mode {
                reason.to_string()
            } else {
                crate::ui::utils::text::truncate_display(
                    &reason.split_whitespace().collect::<Vec<_>>().join(" "),
                    width,
                )
            };
            let rows = wrap_task_spans(
                vec![Span::styled(summary, Style::default().fg(color))],
                width as u16,
            );
            for row in rows {
                let mut spans = vec![Span::styled(prefix, theme.subtle_style())];
                spans.extend(row.spans);
                lines.push(Line::from(spans));
            }
        }
    }
    lines
}

/// 折叠后的工具活动行（分组进度条目）
struct SubActivity {
    text: String,
    success: bool,
    is_assistant: bool,
    repeats: usize,
}

/// 把子条目折叠成活动列表（对标参考实现：进度行只描述“做了什么”，不倾倒结果内容）：
/// - ToolCall 只在尚无结果时显示 —— 结果到达后由结果行承接，避免双倍计数
/// - ToolResult → `describe_tool_use` 的动作语义活动文案
/// - Assistant → 首行文本
/// - 连续相同的活动合并为一行，计 `repeats`
fn condense_sub_activities(sub_entries: &[ChatEntry]) -> Vec<SubActivity> {
    use crate::types::ChatEntryType;

    // 尚无结果的调用也展示当前动作；已有结果的调用只算一次活动。
    let finished_ids: std::collections::HashSet<&str> = sub_entries
        .iter()
        .filter(|entry| entry.entry_type == ChatEntryType::ToolResult)
        .filter_map(|entry| entry.tool_call.as_ref().map(|call| call.id.as_str()))
        .filter(|id| !id.is_empty())
        .collect();
    let mut items: Vec<SubActivity> = Vec::new();
    for entry in sub_entries {
        if super::tool_render::is_hidden_task_query(entry) {
            continue;
        }
        if entry.entry_type == ChatEntryType::ToolCall
            && entry
                .tool_call
                .as_ref()
                .is_some_and(|call| finished_ids.contains(call.id.as_str()))
        {
            continue;
        }
        let text: String = match entry.entry_type {
            ChatEntryType::ToolCall | ChatEntryType::ToolResult => entry
                .tool_call
                .as_ref()
                .map(|tc| {
                    crate::agent::subagent::progress::describe_tool_use(
                        &tc.function.name,
                        &tc.function.arguments,
                    )
                })
                .unwrap_or_else(|| first_line_of(&entry.content)),
            ChatEntryType::Assistant => first_line_of(&entry.content),
            _ => continue,
        };
        if text.trim().is_empty() {
            continue;
        }
        let success = entry
            .tool_result
            .as_ref()
            .map(|tr| tr.success)
            .unwrap_or(true);
        let is_assistant = entry.entry_type == ChatEntryType::Assistant;
        // 连续重复的活动（如同一个文件被连续读三次）合并为 "text ×N"
        if let Some(last) = items.last_mut() {
            if last.text == text && last.success == success && last.is_assistant == is_assistant {
                last.repeats += 1;
                continue;
            }
        }
        items.push(SubActivity {
            text,
            success,
            is_assistant,
            repeats: 1,
        });
    }
    items
}

fn first_line_of(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

/// 渲染一条活动行：`│  ⎿  Reading b.txt ×3`
fn render_activity_line(
    state: &ChatState,
    item: &SubActivity,
    area_width: u16,
    flat: bool,
) -> Vec<Line<'static>> {
    let theme = state.theme_manager.current();
    let prefix = if flat { "  ⎿  " } else { "│  ⎿  " };
    let mut prefix_width = 0usize;
    let mut visible_prefix = String::new();
    for ch in prefix.chars() {
        let char_width = crate::ui::utils::render::char_display_width(ch);
        if prefix_width + char_width > area_width as usize {
            break;
        }
        visible_prefix.push(ch);
        prefix_width += char_width;
    }

    let suffix = if item.repeats > 1 {
        format!(" ×{}", item.repeats)
    } else {
        String::new()
    };
    let remaining = (area_width as usize).saturating_sub(prefix_width);
    let suffix_width = crate::ui::utils::render::display_width(&suffix);
    let suffix = if suffix_width <= remaining {
        suffix
    } else {
        String::new()
    };
    let text_budget = remaining.saturating_sub(crate::ui::utils::render::display_width(&suffix));
    let text = if text_budget < 3 {
        String::new()
    } else {
        crate::ui::utils::text::truncate_display(&item.text, text_budget)
    };

    let color = if item.is_assistant {
        theme.foreground
    } else if item.success {
        theme.success
    } else {
        theme.error
    };

    vec![Line::from(vec![
        Span::styled(visible_prefix, Style::default().fg(theme.inactive)),
        Span::styled(format!("{}{}", text, suffix), Style::default().fg(color)),
    ])]
}

/// Transcript 模式下渲染完整子消息列表
///
/// 工具原文按源行折行，助手文本保留 Markdown 样式，不附加预览行数上限。
pub(super) fn render_sub_entries_verbose(
    state: &ChatState,
    sub_entries: &[ChatEntry],
    area_width: u16,
) -> Vec<Vec<Line<'static>>> {
    if area_width == 0 {
        return Vec::new();
    }
    let mut all_blocks = Vec::new();
    let call_ids: std::collections::HashSet<_> = sub_entries
        .iter()
        .filter(|entry| entry.entry_type == crate::types::ChatEntryType::ToolCall)
        .filter_map(|entry| entry.tool_call.as_ref().map(|call| call.id.as_str()))
        .filter(|id| !id.is_empty())
        .collect();

    for sub in sub_entries {
        // 恢复的会话可能只保存了结果，仍可从结果中还原调用标题。
        if sub.entry_type == crate::types::ChatEntryType::ToolResult {
            if let Some(call) = sub
                .tool_call
                .as_ref()
                .filter(|call| !call_ids.contains(call.id.as_str()))
            {
                all_blocks.push(render_transcript_call(state, sub, call, area_width));
            }
        }
        let lines = render_sub_entry_verbose(state, sub, area_width);
        if !lines.is_empty() {
            all_blocks.push(lines);
        }
    }

    all_blocks
}

/// 工具转录只过滤终端控制序列；不解析 Markdown、裁剪参数或限制预览行数。
fn render_transcript_tool_text(
    text: &str,
    style: Style,
    area_width: u16,
    prefix: &str,
) -> Vec<Line<'static>> {
    if area_width == 0 {
        return Vec::new();
    }
    let clean = crate::ui::utils::text::sanitize_agent_transcript_text(text);
    let width = usize::from(area_width).saturating_sub(prefix.len()).max(1);
    crate::ui::utils::text::wrap_detail(&clean, width)
        .into_iter()
        .map(|text| Line::from(Span::styled(format!("{prefix}{text}"), style)))
        .collect()
}

fn render_transcript_call(
    state: &ChatState,
    entry: &ChatEntry,
    call: &crate::types::StarToolCall,
    area_width: u16,
) -> Vec<Line<'static>> {
    let theme = state.theme_manager.current();
    let name = crate::ui::utils::format::tool_display_name(&call.function.name);
    let (marker, color) = super::tool_render::get_tool_status_icon(entry, theme);
    let args = match serde_json::from_str(&call.function.arguments) {
        Ok(serde_json::Value::Object(fields)) => fields
            .into_iter()
            .map(|(key, value)| {
                let value = match value {
                    serde_json::Value::String(text) => text,
                    other => other.to_string(),
                };
                format!("{key}={value}")
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => call.function.arguments.clone(),
    };
    let title = if args.is_empty() {
        format!("{marker} {name}")
    } else {
        format!("{marker} {name}({args})")
    };
    let mut lines = render_transcript_tool_text(
        &title,
        Style::default().fg(theme.foreground),
        area_width,
        "",
    );
    if let Some(first) = lines.first_mut() {
        let text = crate::ui::utils::text::line_plain_text(first);
        if let Some(rest) = text.strip_prefix(marker) {
            first.spans = vec![
                Span::styled(
                    marker,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(rest.to_owned(), Style::default().fg(theme.foreground)),
            ];
        }
    }
    lines
}

/// 工具读取展示结果；普通消息仍复用 Markdown 渲染器。
fn render_sub_entry_verbose(
    state: &ChatState,
    entry: &ChatEntry,
    area_width: u16,
) -> Vec<Line<'static>> {
    if area_width == 0 {
        return Vec::new();
    }

    let theme = state.theme_manager.current();
    let prefix = if area_width >= 8 { "    " } else { "" };
    if entry.entry_type == crate::types::ChatEntryType::ToolCall {
        if let Some(call) = &entry.tool_call {
            return render_transcript_call(state, entry, call, area_width);
        }
    } else if entry.entry_type == crate::types::ChatEntryType::ToolResult {
        let output = entry
            .tool_result
            .as_ref()
            .map(|result| result.display_output());
        let text = output
            .as_deref()
            .filter(|text| !text.is_empty())
            .unwrap_or(&entry.content);
        if text.is_empty() {
            return Vec::new();
        }
        let color = if entry
            .tool_result
            .as_ref()
            .is_some_and(|result| !result.success)
        {
            theme.tool_error
        } else {
            theme.foreground
        };
        return render_transcript_tool_text(text, Style::default().fg(color), area_width, prefix);
    }

    let blocks = if super::tool_render::is_tool_entry(entry) {
        super::tool_render::render_tool_entry_blocks(
            state,
            entry,
            usize::MAX,
            area_width,
            false,
            false,
            false,
        )
    } else {
        super::message_render::render_non_tool_entry_blocks(
            state,
            entry,
            usize::MAX,
            area_width.saturating_sub(2) as usize,
            true,
        )
    };
    // 复用渲染器在极窄窗口可能走不受宽度限制的正文兜底，或追加缩进。
    // 在转录边界再次折行，保留整行样式与内容，避免后续缓冲写入时截尾。
    blocks
        .into_iter()
        .flatten()
        .flat_map(|mut line| {
            if line.width() <= usize::from(area_width) {
                return vec![line];
            }
            wrap_task_spans(std::mem::take(&mut line.spans), area_width)
                .into_iter()
                .map(|mut row| {
                    row.style = line.style;
                    row.alignment = line.alignment;
                    row
                })
                .collect()
        })
        .collect()
}

/// 格式化 token 数量
fn format_tokens(count: u32) -> String {
    let scaled = if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    };
    format!("{} tokens", scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_text(blocks: &[Vec<Line<'static>>]) -> String {
        blocks
            .iter()
            .flatten()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn task_title_is_primary_and_usage_is_available_in_transcript() {
        let mut state = ChatState::test_fixture();
        let mut entry = ChatEntry::agent_task("inspect", "Explore")
            .with_agent_description("Locate input handlers")
            .with_agent_name(Some("ui-review".into()));
        entry.agent_tool_use_count = Some(12);
        entry.agent_tokens = Some(2300);
        let blocks = render_agent_task_entry(&state, &entry, 80, 0);
        let text = rendered_text(&blocks);
        assert!(text.starts_with("├─ Locate input handlers · Explore · ui-review"));
        assert!(!text.contains("tool uses"));
        assert!(!text.contains("tokens"));
        assert!(blocks[0][0].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(!blocks[0][0].spans[2]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        state.is_transcript_mode = true;
        let text = rendered_text(&render_agent_task_entry(&state, &entry, 80, 0));
        assert!(text.contains("12 tool uses"));
        assert!(text.contains("2.3k tokens"));
    }

    #[test]
    fn failed_task_card_keeps_error_compact_but_transcript_preserves_details() {
        let mut state = ChatState::test_fixture();
        let reason = format!(
            "Max turns reached: {} TAIL-SENTINEL",
            "partial result ".repeat(40)
        );
        let mut entry = ChatEntry::agent_task("inspect", "Explore")
            .with_agent_description("Locate input handlers");
        entry.agent_is_resolved = Some(true);
        entry.agent_status = Some(AgentTaskStatus::Failed);
        entry.agent_is_error = Some(true);
        entry.agent_last_tool_info = Some(reason.clone());

        let compact = rendered_text(&render_agent_task_entry(&state, &entry, 80, 0));
        assert!(!compact.contains("TAIL-SENTINEL"));

        state.is_transcript_mode = true;
        let transcript = rendered_text(&render_agent_task_entry(&state, &entry, 80, 0));
        assert!(transcript.contains("TAIL-SENTINEL"));
    }

    #[test]
    fn bash_failure_uses_notification_exit_code_and_diagnostic_not_output_metadata() {
        let state = ChatState::test_fixture();
        let result = ChatEntry::system_message(
            "Command: cargo test\nsecond command line\nExit code: 7\n--- output tail ---\nrunning 1 test\n\u{1b}[31merror: assertion failed\u{1b}[0m\u{7}\nExit code: 0\nFAILURE-TAIL",
        );
        assert_eq!(
            bash_failure_summary(std::slice::from_ref(&result)).as_deref(),
            Some("Exit code: 7 — error: assertion failed"),
        );
        let mut entry =
            ChatEntry::agent_task("test", "BashTask").with_agent_description("cargo test");
        entry.agent_is_resolved = Some(true);
        entry.agent_status = Some(AgentTaskStatus::Failed);
        entry.agent_sub_entries = Some(vec![result]);
        let compact = rendered_text(&render_agent_task_entry(&state, &entry, 120, 0));
        assert!(
            compact.contains("Exit code: 7 — error: assertion failed"),
            "{compact}"
        );
        assert!(!compact.contains("FAILURE-TAIL"));
        assert!(!compact.contains('\u{1b}'));
        assert!(!compact.contains('\u{7}'));
        let empty = ChatEntry::system_message(
            "Command: false\nExit code: 1\n--- output tail ---\n(no output)",
        );
        assert_eq!(
            bash_failure_summary(&[empty]).as_deref(),
            Some("Exit code: 1 — No output")
        );
        assert!(bash_failure_summary(&[ChatEntry::system_message(
            "Exit code: 99\nnot a notification"
        )])
        .is_none());
    }

    #[test]
    fn bash_command_title_is_compact_and_transcript_keeps_indented_command() {
        let mut state = ChatState::test_fixture();
        let command = "bun test '中文  参数' src/features/settings/model-router.test.ts -- --run";
        let mut entry = ChatEntry::agent_task("build", "BashTask").with_agent_description(command);
        entry.agent_is_resolved = Some(true);
        entry.agent_status = Some(AgentTaskStatus::Failed);
        for width in [1, 2, 5, 12, 24, 80] {
            let blocks = render_agent_task_entry(&state, &entry, width, 0);
            assert_eq!(blocks[0].len(), 1, "width={width}");
            assert!(blocks
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
            let title = crate::ui::utils::text::line_plain_text(&blocks[0][0]);
            if width >= 12 {
                assert!(title.starts_with("● Bash("), "{title}");
                assert_eq!(
                    blocks[0][0].spans[0].style.fg,
                    Some(state.theme_manager.current().tool_error)
                );
            }
            if width == 24 {
                assert!(title.ends_with("...)"), "{title}");
            }
        }
        state.is_transcript_mode = true;
        for width in [1, 2, 5, 12, 24, 80] {
            let blocks = render_agent_task_entry(&state, &entry, width, 0);
            assert!(blocks
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
            let indent = if width >= 12 { "       " } else { "" };
            let title: String = blocks[0]
                .iter()
                .enumerate()
                .map(|(row, line)| {
                    let text = crate::ui::utils::text::line_plain_text(line);
                    if row == 0 {
                        text
                    } else {
                        text.strip_prefix(indent).unwrap().to_string()
                    }
                })
                .collect();
            if width >= 12 {
                assert_eq!(title, format!("● Bash({command})"));
                assert!(blocks[0][0]
                    .spans
                    .iter()
                    .any(|span| span.content.starts_with("Bash")
                        && span.style.fg == Some(state.theme_manager.current().primary)));
            }
            assert!(title.contains("Bash"));
            assert!(!title.contains("BashTask"));
        }
        assert!(render_agent_task_entry(&state, &entry, 0, 0).is_empty());
    }

    #[test]
    fn task_first_header_snapshot() {
        let state = ChatState::test_fixture();
        let entry = ChatEntry::agent_task("inspect", "Explore")
            .with_agent_description("Locate input handlers")
            .with_agent_name(Some("ui-review".into()));
        let lines = render_agent_header(&entry, 64, state.theme_manager.current(), false, false);
        crate::ui::test_support::assert_lines_render!(
            "agent_task_task_first_header",
            64,
            2,
            &lines
        );
    }

    #[test]
    fn bash_results_keep_raw_markup_blank_lines_and_long_tail_at_narrow_widths() {
        let state = ChatState::test_fixture();
        let raw = format!(
            "\u{1b}[31mRED\u{1b}[0m\r\n\t<thinking>literal</thinking>\n\n{}\nTAIL-END\u{7}",
            "中文-output-".repeat(2048)
        );
        let entries = vec![ChatEntry::system_message(&raw)];
        assert!(render_bash_results(&state, &entries, 0).is_empty());
        for width in [1, 2, 3, 7, 8, 12, 40, 120] {
            let blocks = render_bash_results(&state, &entries, width);
            let mut joined = String::new();
            let prefix = if width >= 8 { "    " } else { "" };
            let mut blank_lines = 0;
            for line in blocks.iter().flatten() {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                let body = text.strip_prefix(prefix).unwrap();
                if body.is_empty() {
                    blank_lines += 1;
                }
                joined.push_str(body);
                // 一列容不下一个双宽字符，但仍须保留字符且不可死循环。
                let actual = crate::ui::utils::render::line_spans_display_width(&line.spans);
                assert!(actual <= usize::from(width).max(2), "width={width}: {text}");
            }
            assert!(joined.contains("<thinking>literal</thinking>"));
            assert!(joined.ends_with("TAIL-END"));
            assert_eq!(joined.matches("中文-output-").count(), 2048);
            assert!(blank_lines >= 1);
            assert!(!joined.contains('\u{1b}'));
            assert!(!joined.contains('\u{7}'));
        }
    }

    /// 回归：中文描述 + 任意窄宽度都不能 panic（原字节切片实现必崩）
    #[test]
    fn truncate_str_survives_multibyte_at_every_width() {
        let cjk = "研究 src/hooks 目录下的组件实现";
        for width in 0..=cjk.len() + 4 {
            let out = crate::ui::utils::text::truncate_display(cjk, width);
            // 只要不 panic 即通过；顺带确认输出仍是合法 UTF-8 的前缀语义
            assert!(out.chars().count() <= cjk.chars().count() + 3);
        }
        let emoji = "done ";
        for width in 0..=emoji.len() + 4 {
            let _ = crate::ui::utils::text::truncate_display(emoji, width);
        }
    }

    #[test]
    fn truncate_str_keeps_short_input_intact() {
        assert_eq!(crate::ui::utils::text::truncate_display("abc", 10), "abc");
        assert_eq!(crate::ui::utils::text::truncate_display("中文", 10), "中文");
    }

    #[test]
    fn activity_line_respects_terminal_column_width_with_cjk() {
        let state = ChatState::test_fixture();
        let item = SubActivity {
            text: "读取中文配置文件并验证输出".to_string(),
            success: true,
            is_assistant: false,
            repeats: 3,
        };
        for width in 1..=24 {
            let lines = render_activity_line(&state, &item, width, true);
            assert_eq!(lines.len(), 1);
            let actual = crate::ui::utils::render::line_spans_display_width(&lines[0].spans);
            assert!(actual <= width as usize, "width={width}, actual={actual}");
        }

        let normal = render_activity_line(&state, &item, 80, true);
        let normal_text: String = normal[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(normal_text.contains("⎿"), "prefix missing: {normal_text}");
        assert!(
            normal_text.contains("读取中文配置文件"),
            "text missing: {normal_text}"
        );
        assert!(
            normal_text.contains("×3"),
            "repeat count missing: {normal_text}"
        );
    }

    fn progress_tool_call(name: &str, args: &str) -> crate::types::StarToolCall {
        crate::types::StarToolCall {
            id: format!("{name}-1"),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: name.to_string(),
                arguments: args.to_string(),
            },
        }
    }

    /// 同一工具连读三次 → 一行活动 ×3；ToolCall 条目不产生活动行
    #[test]
    fn condense_merges_duplicates_and_skips_tool_calls() {
        crate::core::i18n::reset_for_tests();
        let tc = progress_tool_call("Read", r#"{"file_path":"/a/b.txt"}"#);
        let mut subs = Vec::new();
        subs.push(ChatEntry::tool_call(String::new(), tc.clone()));
        for _ in 0..3 {
            subs.push(ChatEntry::tool_result(
                "import x",
                tc.clone(),
                crate::types::ToolResult {
                    success: true,
                    output: Some("import x".to_string()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ));
        }
        let items = condense_sub_activities(&subs);
        assert_eq!(items.len(), 1, "call 条目被跳过，重复活动合并");
        assert_eq!(items[0].repeats, 3);
        assert!(items[0].text.starts_with("Reading "));
    }

    #[test]
    fn internal_task_queries_do_not_become_progress_activities() {
        for name in ["TaskList", "TaskGet"] {
            let call = progress_tool_call(name, "{}");
            let mut result = ChatEntry::tool_result(
                "3 tasks",
                call.clone(),
                crate::types::ToolResult {
                    success: true,
                    output: Some("3 tasks".into()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            );
            assert!(condense_sub_activities(&[
                ChatEntry::tool_call("", call.clone()),
                result.clone()
            ])
            .is_empty());
            result.tool_result.as_mut().unwrap().success = false;
            let activities = condense_sub_activities(&[ChatEntry::tool_call("", call), result]);
            assert_eq!(activities.len(), 1);
            assert!(!activities[0].success);
        }
    }

    #[test]
    fn unfinished_tool_call_shows_current_action_without_raw_tool_name() {
        crate::core::i18n::reset_for_tests();
        let call = progress_tool_call("Grep", r#"{"pattern":"TODO","dir_path":"src/ui"}"#);
        let items = condense_sub_activities(&[ChatEntry::tool_call(String::new(), call)]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "Searching TODO in src/ui");
    }

    #[test]
    fn transcript_preserves_long_tool_arguments_results_and_assistant_tail() {
        let state = ChatState::test_fixture();
        let args = format!(
            "{{\n{}\n\"tail\":\"ARGUMENT_END\"\n}}",
            "\"key\":123,\n".repeat(5)
        );
        let call = progress_tool_call("Grep", &args);
        let output = format!("{}RESULT_END", "result detail\n".repeat(15));
        let entries = vec![
            ChatEntry::tool_call(String::new(), call.clone()),
            ChatEntry::tool_result(
                &output,
                call,
                crate::types::ToolResult {
                    success: true,
                    output: Some(output.clone()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ),
            ChatEntry::assistant(format!("{}ASSISTANT_END", "paragraph\n\n".repeat(60))),
        ];
        assert!(render_sub_entries_verbose(&state, &entries, 0).is_empty());
        for width in [1, 2, 5, 7, 8, 12, 24, 80] {
            let blocks = render_sub_entries_verbose(&state, &entries, width);
            assert_eq!(blocks.len(), entries.len(), "width={width}");
            assert!(blocks
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
            for (block, tail) in blocks
                .iter()
                .zip(["ARGUMENT_END", "RESULT_END", "ASSISTANT_END"])
            {
                let joined = block
                    .iter()
                    .map(crate::ui::utils::text::line_plain_text)
                    .collect::<String>();
                // 每行缩进可能切开标记，比较时只移除布局空格。
                assert!(
                    joined.replace(' ', "").contains(tail),
                    "width={width}: missing {tail}"
                );
            }
        }
    }

    #[test]
    fn transcript_preserves_query_raw_text_errors_and_restored_result_content() {
        let state = ChatState::test_fixture();
        let args = "{\n  \"query\": \"<thinking>literal</thinking>\",\n  \"limit\": 12\n}";
        let raw = "\u{1b}[13;5u\u{1b}[57442;1:3u\t<thinking>literal</thinking>\r\n\n  中文  e\u{301}  END\u{7}\n";
        let expected = "    <thinking>literal</thinking>\n\n  中文  e\u{301}  END\n";
        for name in ["TaskList", "TaskGet"] {
            let call = progress_tool_call(name, args);
            let mut result = ChatEntry::tool_result(
                "content is not the complete result",
                call.clone(),
                crate::types::ToolResult {
                    success: false,
                    output: Some(raw.into()),
                    error: Some("QUERY_FAILURE".into()),
                    data: None,
                    llm_content: None,
                },
            );
            for width in [2, 5, 7, 8, 12, 80] {
                let blocks = render_sub_entries_verbose(
                    &state,
                    &[ChatEntry::tool_call("", call.clone()), result.clone()],
                    width,
                );
                assert_eq!(blocks.len(), 2);
                assert!(blocks
                    .iter()
                    .flatten()
                    .all(|line| line.width() <= usize::from(width)));
                let text = rendered_text(&blocks);
                assert!(!text.contains('\u{1b}'));
                assert!(!text.contains('\u{7}'));
                let joined = blocks[1]
                    .iter()
                    .map(crate::ui::utils::text::line_plain_text)
                    .collect::<String>()
                    .replace(' ', "");
                assert!(joined.contains("QUERY_FAILURE"));
                assert!(joined.contains("<thinking>literal</thinking>"));
                assert!(joined.ends_with("中文e\u{301}END"));
            }
            let blocks = render_sub_entries_verbose(
                &state,
                &[ChatEntry::tool_call("", call), result.clone()],
                80,
            );
            let arguments = rendered_text(&blocks[..1]);
            assert!(arguments.contains("query=<thinking>literal</thinking>"));
            assert!(arguments.contains("limit=12"));
            assert!(!arguments.contains('{'));
            let output = blocks[1]
                .iter()
                .map(|line| crate::ui::utils::text::line_plain_text(line)[4..].to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(output, format!("QUERY_FAILURE\n{expected}"));

            // 恢复的旧条目可能只有 content，没有 tool_result 结构。
            result.tool_result = None;
            result.content = "RESTORED_RESULT".into();
            assert!(
                rendered_text(&render_sub_entries_verbose(&state, &[result], 80))
                    .contains("RESTORED_RESULT")
            );
        }
    }

    #[test]
    fn anonymous_result_does_not_hide_unfinished_anonymous_call() {
        let mut call = progress_tool_call("Read", r#"{"file_path":"source.rs"}"#);
        call.id.clear();
        let result = ChatEntry::tool_result(
            "out",
            call.clone(),
            crate::types::ToolResult {
                success: true,
                output: Some("out".into()),
                error: None,
                data: None,
                llm_content: None,
            },
        );
        let items = condense_sub_activities(&[result, ChatEntry::tool_call(String::new(), call)]);
        assert_eq!(items.iter().map(|item| item.repeats).sum::<usize>(), 2);
    }

    #[test]
    fn hidden_activity_hint_fits_narrow_widths() {
        let state = ChatState::test_fixture();
        let mut entry = ChatEntry::agent_task("inspect", "Explore");
        entry.agent_sub_entries = Some(
            (0..5)
                .map(|i| ChatEntry::assistant(format!("activity {i}")))
                .collect(),
        );
        for width in [1, 2, 5, 12, 24, 80] {
            let blocks = render_agent_task_entry(&state, &entry, width, 0);
            assert!(blocks
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
            let text = blocks
                .iter()
                .flatten()
                .map(crate::ui::utils::text::line_plain_text)
                .collect::<String>();
            assert!(text.contains("+2 more tool uses"));
        }
    }

    /// 不同活动不合并，失败结果标记 success=false
    #[test]
    fn condense_keeps_distinct_activities() {
        crate::core::i18n::reset_for_tests();
        let mut subs = Vec::new();
        for (name, args, ok) in [
            ("Read", r#"{"file_path":"/a/b.txt"}"#, true),
            ("Bash", r#"{"command":"cargo test"}"#, true),
            ("Bash", r#"{"command":"cargo test"}"#, false),
        ] {
            let tc = progress_tool_call(name, args);
            subs.push(ChatEntry::tool_result(
                "out",
                tc,
                crate::types::ToolResult {
                    success: ok,
                    output: Some("out".to_string()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ));
        }
        let items = condense_sub_activities(&subs);
        assert_eq!(items.len(), 3);
        assert!(items[0].text.starts_with("Reading "));
        assert!(items[1].text.starts_with("Running "));
        assert!(!items[2].success);
    }
}
