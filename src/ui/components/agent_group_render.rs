/// Agent 并发任务组渲染组件
///
/// `renderGroupedAgentToolUse`，实现多 Agent 并发展示：
/// - 头部汇总行：全部完成/异步/运行中
/// - 每个 Agent 两行进度：AgentProgressLine 风格
/// - 嵌套抑制：内部消息不显示展开提示
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::types::{AgentTaskStatus, ChatEntry};
use crate::ui::state::ChatState;
use crate::ui::themes::theme::Theme;

/// 渲染多个 Agent 并发任务组
///
/// 返回格式：
/// ```text
/// Running 3 agents…
/// ├─ AgentType (description) · 12 tool uses · 10k tokens
/// │  ⎿  Initializing…
/// ├─ AgentType (description) · 5 tool uses · 5k tokens
/// │  ⎿  Done
/// └─ AgentType (description) · 8 tool uses · 8k tokens
///    ⎿  Done
/// ```
pub fn render_agent_group(
    state: &ChatState,
    entry: &ChatEntry,
    area_width: u16,
) -> Vec<Vec<Line<'static>>> {
    if area_width == 0 {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let task_ids = entry.agent_task_ids.as_deref().unwrap_or(&[]);

    // 收集所有 Agent 任务的信息
    let agent_stats: Vec<AgentStat> = task_ids
        .iter()
        .filter_map(|id| state.active_agent_tasks.get(id))
        .map(|info| AgentStat::from_info(info, area_width))
        .collect();

    if agent_stats.is_empty() {
        // 没有找到 Agent 信息，显示基础汇总
        blocks.push(wrap_group_spans(
            vec![Span::styled(
                crate::core::i18n::t1("agent.initializing"),
                state.theme_manager.current().subtle_style(),
            )],
            area_width,
        ));
        return blocks;
    }

    // ── 1. 头部汇总行 ──
    let header = render_group_header(&agent_stats, state.theme_manager.current(), area_width);
    blocks.push(header);

    // ── 2. Bash 默认压成状态与命令一行，失败才补充诊断；完整转录保留原文。 ──
    let bash_only = agent_stats.iter().all(|stat| stat.agent_type == "BashTask");
    for (i, stat) in agent_stats.iter().enumerate() {
        if stat.agent_type == "BashTask" && !state.is_transcript_mode {
            blocks.extend(render_compact_bash_progress(state, stat, area_width));
            continue;
        }
        let is_last = i == agent_stats.len() - 1;
        let mut lines = render_agent_progress_lines(state, stat, is_last, area_width);
        if bash_only {
            for group in lines.iter_mut().skip(1) {
                *group = std::mem::take(group)
                    .into_iter()
                    .map(simplify_bash_progress_line)
                    .collect();
            }
        }
        blocks.extend(lines);
        if state.is_transcript_mode {
            if let Some(info) = state.active_agent_tasks.get(&stat.task_id) {
                if stat.agent_type == "BashTask" {
                    blocks.extend(super::agent_task_render::render_bash_results(
                        state,
                        &info.sub_entries,
                        area_width,
                    ));
                } else {
                    blocks.extend(super::agent_task_render::render_sub_entries_verbose(
                        state,
                        &info.sub_entries,
                        area_width,
                    ));
                }
            }
        }
    }

    let has_results = task_ids.iter().any(|id| {
        state
            .active_agent_tasks
            .get(id)
            .is_some_and(|info| super::agent_task_render::has_expandable_entries(&info.sub_entries))
    });
    if !state.is_transcript_mode && (!bash_only || has_results) {
        blocks.push(wrap_group_spans(
            vec![Span::styled(
                if bash_only {
                    crate::core::i18n::t1("agent.bash.group_expand")
                } else {
                    crate::core::i18n::t1("agent.group.expand")
                },
                state.theme_manager.current().subtle_style(),
            )],
            area_width,
        ));
    }
    blocks
}

/// 默认后台命令以统一缩进归入汇总块，成功项不再额外占一行状态。
fn render_compact_bash_progress(
    state: &ChatState,
    stat: &AgentStat,
    area_width: u16,
) -> Vec<Vec<Line<'static>>> {
    let theme = state.theme_manager.current();
    let (label, color) = if stat.partial {
        (crate::core::i18n::t1("agent.partial"), theme.warning)
    } else {
        match stat.status {
            AgentTaskStatus::Completed => (crate::core::i18n::t1("agent.done"), theme.success),
            AgentTaskStatus::Failed => (crate::core::i18n::t1("agent.failed"), theme.error),
            AgentTaskStatus::Rejected => (crate::core::i18n::t1("agent.rejected"), theme.error),
            AgentTaskStatus::Killed => (crate::core::i18n::t1("agent.killed"), theme.inactive),
            _ => (crate::core::i18n::t1("agent.background"), theme.warning),
        }
    };
    let prefix = format!("  {label} · Bash(");
    let width = usize::from(area_width);
    let elapsed = if stat.elapsed.is_zero() {
        ")".to_string()
    } else {
        format!(") · {}", format_duration(stat.elapsed))
    };
    let reserved = crate::ui::utils::render::display_width(&prefix)
        + crate::ui::utils::render::display_width(&elapsed);
    let available = width.saturating_sub(reserved);
    let command = stat.description.as_deref().unwrap_or("");
    let mut spans = vec![Span::styled(prefix, Style::default().fg(color))];
    if available > 0 {
        spans.push(Span::styled(
            crate::ui::utils::text::truncate_display(
                &command.lines().collect::<Vec<_>>().join(" "),
                available.min(80),
            ),
            Style::default().fg(theme.foreground),
        ));
        spans.push(Span::styled(elapsed, theme.subtle_style()));
    }
    let spans = crate::ui::utils::render::truncate_spans_to_width(&spans, width);
    let mut blocks = vec![vec![Line::from(spans)]];
    if matches!(
        stat.status,
        AgentTaskStatus::Failed | AgentTaskStatus::Rejected
    ) {
        let summary = state
            .active_agent_tasks
            .get(&stat.task_id)
            .and_then(|info| super::agent_task_render::bash_failure_summary(&info.sub_entries))
            .or_else(|| stat.last_tool_info.clone());
        if let Some(summary) = summary.filter(|s| !s.trim().is_empty()) {
            let prefix = if area_width >= 8 { "    " } else { "" };
            let summary = crate::ui::utils::text::truncate_display(
                &summary.split_whitespace().collect::<Vec<_>>().join(" "),
                width.saturating_sub(prefix.len()),
            );
            blocks.push(vec![Line::from(Span::styled(
                format!("{prefix}{summary}"),
                theme.subtle_style(),
            ))]);
        }
    }
    blocks
}

/// 把 BashTask 进度行的树形前缀压平，避免与工具结果前缀叠出两层层级。
fn simplify_bash_progress_line(line: Line<'static>) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|span| {
            let mut content = span.content.to_string();
            // 四种前缀互斥，只替换一次，避免先改写再匹配时正文的空格被二次吃掉
            if let Some(rest) = content
                .strip_prefix("├─ ")
                .or_else(|| content.strip_prefix("└─ "))
                .or_else(|| content.strip_prefix("│  "))
                .or_else(|| content.strip_prefix("   "))
            {
                content = format!("  {rest}");
            }
            // `│  ⎿  ● Done` / `   ⎿  ● Done` → `  ⎿  Done`
            content = content.replace("⎿  ● ", "⎿  ");
            if let Some(rest) = content.strip_prefix("● ") {
                content = rest.to_string();
            }
            Span::styled(content, span.style)
        })
        .collect();
    Line::from(spans)
}

/// 渲染组头部汇总行
///
/// 格式取决于 Agent 状态：
/// - 有后台/前台任务未结束：`● Running 2 of 3 agents…`
/// - 全部进入终态：成功用完成标记，失败与停止分别汇总，停止不计作成功。
fn render_group_header(stats: &[AgentStat], theme: &Theme, area_width: u16) -> Vec<Line<'static>> {
    let total = stats.len();
    let running = stats
        .iter()
        .filter(|s| {
            matches!(
                s.status,
                AgentTaskStatus::Running | AgentTaskStatus::Background
            )
        })
        .count();
    let failed = stats
        .iter()
        .filter(|s| {
            matches!(
                s.status,
                AgentTaskStatus::Failed | AgentTaskStatus::Rejected
            ) && !s.partial
        })
        .count();
    // 「部分完成」单独计数：它是运行时单独终态（界面状态仍映射为 Failed），
    // 不能混进「失败」里让用户以为整个组都失败了。
    let partial = stats.iter().filter(|s| s.partial).count();

    let stopped = stats
        .iter()
        .filter(|s| matches!(s.status, AgentTaskStatus::Killed))
        .count();
    let shell_tasks = stats.iter().all(|stat| stat.agent_type == "BashTask");
    let finished_label = if shell_tasks {
        crate::core::i18n::t1("agent.group.tasks_finished")
    } else {
        crate::core::i18n::t1("agent.group.finished")
    };
    let (icon, color, label) = if running > 0 {
        (
            "●",
            theme.warning,
            (if shell_tasks {
                crate::core::i18n::t1("agent.group.tasks_running")
            } else {
                crate::core::i18n::t1("agent.group.running")
            })
            .replace("{running}", &running.to_string())
            .replace("{total}", &total.to_string()),
        )
    } else if failed > 0 {
        (
            "●",
            theme.error,
            finished_label.replace("{total}", &total.to_string()),
        )
    } else if partial > 0 {
        (
            "●",
            theme.warning,
            finished_label.replace("{total}", &total.to_string()),
        )
    } else if stopped == total {
        (
            "●",
            theme.inactive,
            (if shell_tasks {
                crate::core::i18n::t1("agent.group.tasks_stopped")
            } else {
                crate::core::i18n::t1("agent.group.stopped_all")
            })
            .replace("{total}", &total.to_string()),
        )
    } else if stopped > 0 {
        (
            "●",
            theme.inactive,
            finished_label.replace("{total}", &total.to_string()),
        )
    } else {
        (
            "●",
            theme.success,
            (if shell_tasks {
                crate::core::i18n::t1("agent.group.tasks_completed")
            } else {
                crate::core::i18n::t1("agent.group.completed")
            })
            .replace("{total}", &total.to_string()),
        )
    };
    let mut spans = vec![
        Span::styled(format!("{icon} "), Style::default().fg(color)),
        Span::styled(label, Style::default().fg(theme.foreground)),
    ];
    if shell_tasks {
        let completed = stats
            .iter()
            .filter(|s| s.status == AgentTaskStatus::Completed)
            .count();
        let counts = [
            (
                completed,
                crate::core::i18n::t1("agent.group.succeeded"),
                theme.success,
            ),
            (
                failed,
                crate::core::i18n::t1("agent.group.failed"),
                theme.error,
            ),
            (
                partial,
                crate::core::i18n::t1("agent.group.partial"),
                theme.warning,
            ),
            (
                stopped,
                crate::core::i18n::t1("agent.group.stopped"),
                theme.inactive,
            ),
        ];
        for (count, template, color) in counts {
            if count > 0 {
                spans.push(Span::styled(" · ", theme.subtle_style()));
                spans.push(Span::styled(
                    template.replace("{count}", &count.to_string()),
                    Style::default().fg(color),
                ));
            }
        }
    } else if failed > 0 || partial > 0 || (stopped > 0 && stopped < total) {
        spans.push(Span::styled(" (", theme.subtle_style()));
        if failed > 0 {
            spans.push(Span::styled(
                crate::core::i18n::t1("agent.group.failed").replace("{count}", &failed.to_string()),
                Style::default().fg(theme.error),
            ));
        }
        if partial > 0 {
            if failed > 0 {
                spans.push(Span::styled(", ", theme.subtle_style()));
            }
            spans.push(Span::styled(
                crate::core::i18n::t1("agent.group.partial")
                    .replace("{count}", &partial.to_string()),
                Style::default().fg(theme.warning),
            ));
        }
        if stopped > 0 {
            if failed > 0 || partial > 0 {
                spans.push(Span::styled(", ", theme.subtle_style()));
            }
            spans.push(Span::styled(
                crate::core::i18n::t1("agent.group.stopped")
                    .replace("{count}", &stopped.to_string()),
                Style::default().fg(theme.inactive),
            ));
        }
        spans.push(Span::styled(")", theme.subtle_style()));
    }

    crate::ui::utils::render::wrap_spans_to_width(spans, usize::from(area_width).max(1))
        .into_iter()
        .map(Line::from)
        .collect()
}

/// 所有组内行都在进入聊天缓存前完成按列折行。
fn wrap_group_spans(spans: Vec<Span<'static>>, width: u16) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    crate::ui::utils::render::wrap_spans_to_width(spans, usize::from(width))
        .into_iter()
        .map(Line::from)
        .collect()
}

/// 渲染单个 Agent 进度行（两行）
///
/// AgentProgressLine：
/// 第一行: `├─ AgentType (description) · N tool uses · Nk tokens`
/// 第二行: `│  ⎿  Initializing… / LastToolInfo / Done`
fn render_agent_progress_lines(
    state: &ChatState,
    stat: &AgentStat,
    is_last: bool,
    area_width: u16,
) -> Vec<Vec<Line<'static>>> {
    let theme = state.theme_manager.current();
    let tree_char = if is_last { "└─" } else { "├─" };
    // 独立与分组使用同一标题层级；统计在转录模式下提供。
    let mut line1_spans = super::agent_task_render::task_header_spans(
        stat.description.as_deref().unwrap_or(""),
        stat.name.as_deref(),
        &stat.agent_type,
        &stat.status,
        &format!("{tree_char} "),
        theme,
    );
    if state.is_transcript_mode
        && matches!(
            stat.status,
            AgentTaskStatus::Running
                | AgentTaskStatus::Background
                | AgentTaskStatus::Rejected
                | AgentTaskStatus::Paused
        )
    {
        let usage = task_usage(stat);
        if !usage.is_empty() {
            line1_spans.push(Span::styled(
                format!(" · {}", usage.join(" · ")),
                theme.subtle_style(),
            ));
        }
    }

    // ── 第二行：状态信息 ──
    let mut line2_spans = Vec::new();

    // 树形前缀（├─ 变成 │，└─ 变成空格）
    let prefix = if is_last { "   " } else { "│  " };
    line2_spans.push(Span::styled(prefix.to_string(), theme.subtle_style()));
    line2_spans.push(Span::styled("⎿  ".to_string(), theme.subtle_style()));

    // 状态文本
    let (status_text, status_color) = match stat.status {
        AgentTaskStatus::Running => {
            let text = stat
                .last_tool_info
                .clone()
                .unwrap_or_else(|| crate::core::i18n::t1("agent.initializing"));
            (text, theme.warning)
        }
        AgentTaskStatus::Completed => (
            with_elapsed(
                &crate::core::i18n::t1("agent.done"),
                stat,
                state.is_transcript_mode,
            ),
            theme.success,
        ),
        AgentTaskStatus::Failed if stat.partial => {
            // 运行时把「部分完成」映射为 Failed，只在摘要里留 PARTIAL COMPLETION 标记；
            // 这里显示独立标签并去掉英文前缀，与真正的失败区分。
            let status = with_elapsed(
                &crate::core::i18n::t1("agent.partial"),
                stat,
                state.is_transcript_mode,
            );
            let reason = crate::ui::utils::format::strip_partial_prefix(
                stat.last_tool_info.as_deref().unwrap_or(""),
            );
            let text = if reason.is_empty() {
                status
            } else {
                format!("{} — {}", status, reason)
            };
            (text, theme.warning)
        }
        AgentTaskStatus::Failed => {
            let status = with_elapsed(
                &crate::core::i18n::t1("agent.failed"),
                stat,
                state.is_transcript_mode,
            );
            let reason = stat.last_tool_info.as_deref().unwrap_or("");
            let text = if reason.is_empty() {
                status
            } else {
                format!("{} — {}", status, reason)
            };
            (text, theme.error)
        }
        // 用户拒绝授权（对标 renderToolUseRejectedMessage）
        AgentTaskStatus::Rejected => {
            let reason = stat.last_tool_info.as_deref().unwrap_or("");
            let label = crate::core::i18n::t1("agent.rejected");
            let text = if reason.is_empty() {
                label
            } else {
                format!("{label} — {reason}")
            };
            (text, theme.error)
        }
        AgentTaskStatus::Killed => (
            with_elapsed(
                &crate::core::i18n::t1("agent.killed"),
                stat,
                state.is_transcript_mode,
            ),
            theme.inactive,
        ),
        AgentTaskStatus::Paused => {
            let reason = stat.last_tool_info.as_deref().unwrap_or("");
            let label = crate::core::i18n::t1("agent.paused");
            (
                if reason.is_empty() {
                    label
                } else {
                    format!("{label} — {reason}")
                },
                theme.warning,
            )
        }
        AgentTaskStatus::Background => {
            let text = stat
                .last_tool_info
                .clone()
                .or_else(|| stat.task_description.clone())
                .unwrap_or_else(|| crate::core::i18n::t1("agent.background"));
            (text, theme.warning)
        }
    };
    // 失联兜底：终态通知丢失时明确提示「可能已失联」，而不是永久显示运行中。
    let status_text = if matches!(
        stat.status,
        AgentTaskStatus::Running | AgentTaskStatus::Background
    ) && state.stale_subagent_tasks.contains(&stat.task_id)
    {
        format!(
            "{} · {}",
            status_text,
            crate::core::i18n::t1("ui.agent.maybe_disconnected"),
        )
    } else {
        status_text
    };
    // 完整转录保留诊断原文；默认视图最多两行摘要，不重复铺满错误堆栈。
    let width = usize::from(area_width);
    let indent_width = if width >= 10 { 6 } else { 0 };
    if indent_width == 0 {
        line2_spans.clear();
    }
    let available = width.saturating_sub(indent_width).max(1);
    let compact;
    let status_text = if state.is_transcript_mode {
        status_text.as_str()
    } else {
        compact = crate::ui::utils::text::truncate_display(
            &status_text.split_whitespace().collect::<Vec<_>>().join(" "),
            available.saturating_mul(2),
        );
        compact.as_str()
    };
    let mut status_rows = wrap_group_spans(
        vec![Span::styled(
            status_text.to_string(),
            Style::default().fg(status_color),
        )],
        available.min(u16::MAX as usize) as u16,
    );
    if !state.is_transcript_mode && status_rows.len() > 2 {
        status_rows.truncate(2);
        // 以实际折行数限高；极窄屏也不能被三字符省略号挤出第三行。
        let last = &mut status_rows[1];
        last.spans = crate::ui::utils::render::truncate_spans_to_width(
            &last.spans,
            available.saturating_sub(1),
        );
        last.spans
            .push(Span::styled("…", Style::default().fg(status_color)));
    }
    let status_lines = status_rows
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let mut spans = if index == 0 {
                line2_spans.clone()
            } else if indent_width > 0 {
                vec![Span::styled(format!("{prefix}   "), theme.subtle_style())]
            } else {
                Vec::new()
            };
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect();
    let header = if stat.agent_type == "BashTask" {
        super::agent_task_render::render_bash_task_header(
            stat.description.as_deref().unwrap_or(""),
            &stat.status,
            area_width,
            state.is_transcript_mode,
            theme,
        )
    } else {
        wrap_group_spans(line1_spans, area_width)
    };
    vec![header, status_lines]
}

/// Agent 统计信息（从 AgentTaskInfo 提取）
struct AgentStat {
    task_id: String,
    agent_type: String,
    description: Option<String>,
    name: Option<String>,
    task_description: Option<String>,
    status: AgentTaskStatus,
    tool_use_count: u32,
    tokens: Option<u32>,
    last_tool_info: Option<String>,
    elapsed: std::time::Duration,
    /// 是否「部分完成」终态（预算/轮数用尽但有实质中间结果）。
    partial: bool,
}

impl AgentStat {
    fn from_info(info: &crate::ui::state::AgentTaskInfo, _area_width: u16) -> Self {
        Self {
            task_id: info.task_id.clone(),
            agent_type: info.agent_type.clone(),
            description: Some(info.description.clone()),
            name: info.name.clone(),
            task_description: info.task_description.clone(),
            status: info.status.clone(),
            tool_use_count: info.tool_use_count,
            tokens: Some(info.tokens),
            last_tool_info: info.last_tool_info.clone(),
            elapsed: info.elapsed(),
            partial: info.is_partial_completion(),
        }
    }
}

/// `Done (12 tool uses · 10.2k tokens · 8.4s)`（对标参考实现的完成态括号）
fn task_usage(stat: &AgentStat) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if stat.tool_use_count > 0 {
        parts.push(format!(
            "{} tool {}",
            stat.tool_use_count,
            if stat.tool_use_count == 1 {
                "use"
            } else {
                "uses"
            }
        ));
    }
    if let Some(tokens) = stat.tokens.filter(|t| *t > 0) {
        parts.push(format_tokens(tokens));
    }
    parts
}

fn with_elapsed(label: &str, stat: &AgentStat, transcript: bool) -> String {
    let mut parts = if transcript {
        task_usage(stat)
    } else {
        Vec::new()
    };
    if !stat.elapsed.is_zero() {
        parts.push(format_duration(stat.elapsed));
    }
    if parts.is_empty() {
        label.to_string()
    } else {
        format!("{} ({})", label, parts.join(" · "))
    }
}

/// 耗时文案：`820ms` / `8.4s` / `2m5s`
pub(crate) fn format_duration(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 60 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if elapsed.as_millis() >= 1000 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}ms", elapsed.as_millis())
    }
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
    use crate::ui::state::AgentTaskInfo;
    use std::time::Instant;

    fn task(id: &str, status: AgentTaskStatus) -> AgentTaskInfo {
        AgentTaskInfo {
            task_id: id.to_string(),
            agent_type: "Explore".to_string(),
            description: format!("Research {id}"),
            status,
            tool_use_count: 2,
            tokens: 1200,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: Some("Read: source.rs".to_string()),
            name: None,
            task_description: Some("Exploring sources".to_string()),
            started_at: Instant::now(),
            finished_at: None,
            sub_entries: Vec::new(),
            entry_idx: 0,
            handoff_summary: None,
        }
    }

    fn text(blocks: Vec<Vec<Line<'static>>>) -> String {
        blocks
            .iter()
            .flat_map(|block| block.iter())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn background_counts_as_running_and_keeps_usage_in_transcript() {
        crate::core::i18n::reset_for_tests();
        let background = AgentStat::from_info(&task("a", AgentTaskStatus::Background), 80);
        let finished = AgentStat::from_info(&task("b", AgentTaskStatus::Completed), 80);
        let header = text(vec![render_group_header(
            &[background],
            &Theme::default_dark(),
            80,
        )]);
        assert!(header.contains("Running 1 of 1 agents"), "{header}");

        let mut state = ChatState::test_fixture();
        let lines = text(render_agent_progress_lines(&state, &finished, true, 80));
        assert!(lines.contains("Done"), "{lines}");
        assert!(!lines.contains("Exploring sources"), "{lines}");
        let background = AgentStat::from_info(&task("a", AgentTaskStatus::Background), 80);
        let lines = text(render_agent_progress_lines(&state, &background, true, 80));
        assert!(lines.contains("Read: source.rs"), "{lines}");
        assert!(!lines.contains("2 tool uses"), "{lines}");
        assert!(!lines.contains("1.2k tokens"), "{lines}");
        state.is_transcript_mode = true;
        let lines = text(render_agent_progress_lines(&state, &background, true, 80));
        assert!(lines.contains("2 tool uses"), "{lines}");
        assert!(lines.contains("1.2k tokens"), "{lines}");
    }

    #[test]
    fn mixed_and_terminal_groups_report_correct_status() {
        use AgentTaskStatus::*;
        crate::core::i18n::reset_for_tests();
        for theme in [Theme::default_dark(), Theme::default_light()] {
            let cases = [
                (
                    vec![Completed, Completed],
                    "● 2 agents completed",
                    theme.success,
                ),
                (vec![Killed, Killed], "● 2 agents stopped", theme.inactive),
                (
                    vec![Killed, Completed],
                    "● 2 agents finished (1 stopped)",
                    theme.inactive,
                ),
                (
                    vec![Completed, Failed, Rejected],
                    "● 3 agents finished (2 failed)",
                    theme.error,
                ),
                (
                    vec![Failed, Killed, Completed],
                    "● 3 agents finished (1 failed, 1 stopped)",
                    theme.error,
                ),
                (
                    vec![Background, Failed, Killed],
                    "● Running 1 of 3 agents… (1 failed, 1 stopped)",
                    theme.warning,
                ),
            ];
            for (statuses, expected, icon_color) in cases {
                let stats: Vec<_> = statuses
                    .into_iter()
                    .enumerate()
                    .map(|(i, status)| AgentStat::from_info(&task(&i.to_string(), status), 80))
                    .collect();
                let lines = render_group_header(&stats, &theme, 80);
                assert_eq!(text(vec![lines.clone()]), expected);
                assert_eq!(lines[0].spans[0].style.fg, Some(icon_color));
                let wrapped = render_group_header(&stats, &theme, 1);
                assert!(wrapped.iter().all(|line| line.width() <= 1));
                let wrapped = render_group_header(&stats, &theme, 2);
                assert!(wrapped.len() > 1);
                assert!(wrapped.iter().all(|line| line.width() <= 2));
                assert!(wrapped
                    .iter()
                    .flat_map(|line| &line.spans)
                    .all(|span| { span.style.fg.is_some() }));
            }
        }
    }

    #[test]
    fn progress_rows_fit_narrow_cjk_and_keep_full_diagnostics_in_transcript() {
        let mut state = ChatState::test_fixture();
        let mut info = task("a", AgentTaskStatus::Failed);
        info.description = "清点未实现标记及运行时缺口".repeat(3);
        info.last_tool_info = Some(format!(
            "Turn limit reached: {} END_OF_DIAGNOSTIC",
            "detail ".repeat(80)
        ));
        let stat = AgentStat::from_info(&info, 80);
        for width in [1, 2, 5, 9, 10, 24, 80] {
            let blocks = render_agent_progress_lines(&state, &stat, false, width);
            assert!(blocks
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
            assert!(blocks[1].len() <= 2);
        }
        let compact = text(render_agent_progress_lines(&state, &stat, true, 80));
        assert_eq!(compact.matches("2 tool uses").count(), 0);
        assert!(!compact.contains("END_OF_DIAGNOSTIC"));
        state.is_transcript_mode = true;
        let full = text(render_agent_progress_lines(&state, &stat, true, 80));
        assert!(full.contains("END_OF_DIAGNOSTIC"));
    }

    #[test]
    fn grouped_and_standalone_headers_share_task_first_hierarchy() {
        let state = ChatState::test_fixture();
        let mut info = task("inspect", AgentTaskStatus::Running);
        info.description = "Locate input handlers".into();
        info.name = Some("ui-review".into());
        let stat = AgentStat::from_info(&info, 80);
        let entry = ChatEntry::agent_task("inspect", "Explore")
            .with_agent_description(&info.description)
            .with_agent_name(info.name.clone());
        let grouped = render_agent_progress_lines(&state, &stat, false, 80);
        let standalone =
            super::super::agent_task_render::render_agent_task_entry(&state, &entry, 80, 0);
        assert_eq!(grouped[0], standalone[0]);
        let title = text(vec![grouped[0].clone()]);
        assert!(title.starts_with("├─ Locate input handlers · Explore · ui-review"));
        assert!(!title.contains("tool uses"));
        assert!(!title.contains("tokens"));
    }

    #[test]
    fn grouped_transcript_keeps_original_tool_name_and_arguments() {
        crate::core::i18n::reset_for_tests();
        let mut state = ChatState::test_fixture();
        let mut info = task("inspect", AgentTaskStatus::Running);
        let call = crate::types::StarToolCall {
            id: "grep-original".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Grep".into(),
                arguments: r#"{"pattern":"TODO","dir_path":"src/ui"}"#.into(),
            },
        };
        info.last_tool_info = Some(crate::agent::subagent::progress::describe_tool_use(
            &call.function.name,
            &call.function.arguments,
        ));
        info.sub_entries = vec![
            ChatEntry::tool_call(String::new(), call.clone()),
            ChatEntry::tool_result(
                format!("{}GROUP_RESULT_END", "result detail\n".repeat(15)),
                call,
                crate::types::ToolResult {
                    success: true,
                    output: None,
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ),
            ChatEntry::assistant(format!("{}GROUP_ASSISTANT_END", "paragraph\n\n".repeat(60))),
        ];
        state.active_agent_tasks.insert("inspect".into(), info);
        let entry = ChatEntry::agent_group(vec!["inspect".into()]);
        let compact = text(render_agent_group(&state, &entry, 80));
        assert!(compact.contains("Searching TODO in src/ui"));
        assert!(!compact.contains("Grep"));
        state.is_transcript_mode = true;
        let expanded = text(render_agent_group(&state, &entry, 80));
        assert!(expanded.contains("Grep"));
        assert!(expanded.contains("pattern=TODO"));
        assert!(expanded.contains("dir_path=src/ui"));
        assert!(expanded.contains("GROUP_RESULT_END"));
        assert!(expanded.contains("GROUP_ASSISTANT_END"));
        assert!(expanded.contains("2 tool uses"));
        assert!(expanded.contains("1.2k tokens"));
        for width in [1, 2, 5, 8, 24] {
            assert!(render_agent_group(&state, &entry, width)
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
        }
        state.active_agent_tasks.get_mut("inspect").unwrap().status = AgentTaskStatus::Rejected;
        let rejected = text(render_agent_group(&state, &entry, 80));
        assert!(rejected.contains("2 tool uses"));
        assert!(rejected.contains("1.2k tokens"));
    }

    #[test]
    fn grouped_bash_title_matches_standalone_compact_and_transcript_layout() {
        let mut state = ChatState::test_fixture();
        let command = "bun test '中文  参数' src/features/settings/model-router.test.ts -- --run";
        let mut info = task("bash", AgentTaskStatus::Completed);
        info.agent_type = "BashTask".into();
        info.description = command.into();
        state.active_agent_tasks.insert("bash".into(), info);
        let group = ChatEntry::agent_group(vec!["bash".into()]);
        let mut entry = ChatEntry::agent_task("bash", "BashTask").with_agent_description(command);
        entry.agent_status = Some(AgentTaskStatus::Completed);
        for transcript in [false, true] {
            state.is_transcript_mode = transcript;
            for width in [1, 2, 5, 12, 24, 80] {
                let grouped = render_agent_group(&state, &group, width);
                let standalone = super::super::agent_task_render::render_agent_task_entry(
                    &state, &entry, width, 0,
                );
                if transcript {
                    assert_eq!(grouped[1], standalone[0], "width={width}");
                } else {
                    assert_eq!(grouped[1].len(), 1, "width={width}");
                }
                assert!(grouped
                    .iter()
                    .flatten()
                    .all(|line| line.width() <= usize::from(width)));
            }
        }
    }

    #[test]
    fn compact_bash_group_separates_status_command_and_failure_summary() {
        let mut state = ChatState::test_fixture();
        let command = format!(
            "cargo test --lib {} -- --test-threads=1",
            "long_module::".repeat(20)
        );
        for (id, status) in [
            ("ok", AgentTaskStatus::Completed),
            ("fail", AgentTaskStatus::Failed),
        ] {
            let mut info = task(id, status);
            info.agent_type = "BashTask".into();
            info.description = command.clone();
            info.last_tool_info = None;
            info.finished_at = Some(info.started_at + std::time::Duration::from_secs(117));
            info.sub_entries = vec![ChatEntry::system_message(
                "Command: cargo test\nExit code: 7\n--- output tail ---\nrunning 1 test\nerror: assertion failed\nFULL-OUTPUT-END",
            )];
            state.active_agent_tasks.insert(id.into(), info);
        }
        let entry = ChatEntry::agent_group(vec!["ok".into(), "fail".into()]);
        for width in [1, 2, 5, 12, 24, 80, 240] {
            let blocks = render_agent_group(&state, &entry, width);
            assert!(blocks
                .iter()
                .flatten()
                .all(|line| line.width() <= usize::from(width)));
            assert_eq!(blocks[1].len(), 1);
            assert_eq!(blocks[2].len(), 1);
            let body = text(blocks.clone());
            assert!(!body.contains(&command), "{body}");
            assert!(!body.contains("FULL-OUTPUT-END"), "{body}");
            if width >= 80 {
                assert!(body.contains("1 succeeded · 1 failed"), "{body}");
                assert!(
                    body.contains("Exit code: 7 — error: assertion failed"),
                    "{body}"
                );
                assert!(
                    body.contains("ctrl+o for all commands and output"),
                    "{body}"
                );
                let spans = &blocks[2][0].spans;
                assert_eq!(spans[0].style.fg, Some(state.theme_manager.current().error));
                assert_eq!(
                    spans[1].style.fg,
                    Some(state.theme_manager.current().foreground)
                );
                assert!(blocks[2][0].width() <= 110);
            }
        }
        state.is_transcript_mode = true;
        let full = text(render_agent_group(&state, &entry, 240));
        assert!(full.contains("FULL-OUTPUT-END"));
        assert!(full.contains("--test-threads=1"));
    }

    #[test]
    fn compact_failed_bash_without_result_does_not_invent_exit_code() {
        let mut state = ChatState::test_fixture();
        let mut info = task("fail", AgentTaskStatus::Failed);
        info.agent_type = "BashTask".into();
        info.last_tool_info = None;
        state.active_agent_tasks.insert("fail".into(), info);
        let entry = ChatEntry::agent_group(vec!["fail".into()]);
        let body = text(render_agent_group(&state, &entry, 80));
        assert!(body.contains("Failed"));
        assert!(!body.contains("Exit code"));
        assert!(!body.contains("ctrl+o"));
    }

    #[test]
    fn bash_tasks_are_not_labeled_agents() {
        crate::core::i18n::reset_for_tests();
        let mut info = task("bash", AgentTaskStatus::Completed);
        info.agent_type = "BashTask".into();
        let stats = [AgentStat::from_info(&info, 80)];
        let header = text(vec![render_group_header(
            &stats,
            &Theme::default_dark(),
            80,
        )]);
        assert!(header.contains("background tasks completed"), "{header}");
        assert!(!header.contains("agents"));
    }

    #[test]
    fn mixed_group_header_wraps_with_status_colors() {
        let state = ChatState::test_fixture();
        let ids = ["running", "failed", "stopped"];
        let mut state = state;
        for (id, status) in ids.iter().zip([
            AgentTaskStatus::Background,
            AgentTaskStatus::Failed,
            AgentTaskStatus::Killed,
        ]) {
            state
                .active_agent_tasks
                .insert((*id).to_string(), task(id, status));
        }
        let entry = ChatEntry::agent_group(ids.into_iter().map(str::to_string).collect());
        let blocks = render_agent_group(&state, &entry, 24);
        crate::ui::test_support::assert_lines_render!(
            "agent_group_mixed_header",
            24,
            3,
            &blocks[0]
        );
    }

    /// 「部分完成」终态：分组卡片的状态行显示「部分完成」，不计入失败。
    #[test]
    fn group_card_shows_partial_completion_distinct_from_failure() {
        let state = ChatState::test_fixture();
        let mut info = task("partial-group", AgentTaskStatus::Failed);
        info.last_tool_info = Some(
            "PARTIAL COMPLETION (incomplete — do not report as done): budget exhausted | partial: x"
                .to_string(),
        );
        let stat = AgentStat::from_info(&info, 80);
        assert!(stat.partial, "应识别为部分完成");
        let blocks = render_agent_progress_lines(&state, &stat, true, 120);
        let text: String = blocks
            .iter()
            .flatten()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains(&crate::core::i18n::t1("agent.partial")),
            "{text}"
        );
        assert!(
            !text.contains(&crate::core::i18n::t1("agent.failed")),
            "{text}"
        );
        assert!(!text.contains("PARTIAL COMPLETION"), "{text}");
        // 组头部汇总：部分完成不计入 failed 计数。
        let header = render_group_header(&[stat], state.theme_manager.current(), 120);
        let header_text: String = header
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            header_text
                .contains(&crate::core::i18n::t1("agent.group.partial").replace("{count}", "1")),
            "{header_text}"
        );
        assert!(
            !header_text
                .contains(&crate::core::i18n::t1("agent.group.failed").replace("{count}", "1")),
            "{header_text}"
        );
    }
}
