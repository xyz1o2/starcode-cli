//! 后台代理选择器 —— background agent selector。
//!
//! 输入框上方一块可上下移动的列表，第一行是主会话，其余每行一个后台任务，
//! `Enter` 在「看主会话」与「看某个代理的输出」之间切换。
//!
//! ```text
//!     ○ Main conversation                  ↑/↓ select · Enter view
//!     ● Research src/hooks · Explore       23s · ↓ 10.9k tokens
//!   › ● Research src/components · Explore · viewing
//! ```
//!
//! 数据来源单一：[`ChatState::background_agent_rows`]。本模块只负责把它画出来，
//! 不持有任何状态。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::types::AgentTaskStatus;
use crate::ui::state::ChatState;
use crate::ui::themes::Theme;
use crate::ui::utils::render::{display_width, line_spans_display_width, truncate_spans_to_width};

/// 有后台代理时常驻显示 main 行 + 每个代理一行。
///
/// `bg_agent_selection` 只表示键盘焦点，不决定是否渲染：焦点在输入框时
/// 仍然必须让用户看见 Explore 的实时状态；否则选择器高度为 0，整个窗口
/// 会被布局直接裁掉，用户只能在底部任务计数里看到一个模糊的 "tasks"。
pub fn selector_height(state: &ChatState) -> u16 {
    let rows = state.background_agent_rows().len();
    if rows == 0 {
        return 0;
    }
    (rows + 1) as u16
}

/// Todo 面板优先占位；终端高度不足时压缩后台代理选择器，不挤掉输入区。
pub fn selector_height_with_limit(state: &ChatState, max_height: u16) -> u16 {
    selector_height(state).min(max_height)
}

/// 渲染选择器的全部行。调用方保证高度与 [`selector_height`] 一致。
pub fn render_selector(state: &ChatState, area_width: u16) -> Vec<Line<'static>> {
    render_selector_with_limit(state, area_width, u16::MAX)
}

/// 绘制和鼠标命中共用窗口起点，焦点离开后仍保持正在查看的代理可见。
pub(crate) fn selector_window_start(state: &ChatState, max_height: u16) -> usize {
    let rows = state.background_agent_rows();
    let anchor = state.bg_agent_selection.or_else(|| {
        state.viewing_agent_task_id.as_ref().and_then(|id| {
            rows.iter()
                .position(|info| &info.task_id == id)
                .map(|index| index + 1)
        })
    });
    anchor
        .unwrap_or(0)
        .saturating_sub(max_height.saturating_sub(1) as usize)
}

/// 渲染受高度限制的选择器，固定 main 行并跟随当前焦点。
pub fn render_selector_with_limit(
    state: &ChatState,
    area_width: u16,
    max_height: u16,
) -> Vec<Line<'static>> {
    let theme = state.theme_manager.current();
    let selected = state.bg_agent_selection;
    let all_rows = state.background_agent_rows();
    if max_height == 0 {
        return Vec::new();
    }
    // 仅剩一行时优先保留焦点／正在查看的代理，不能只画没有焦点的 main。
    if max_height == 1 && selector_window_start(state, 1) > 0 {
        return render_selector_with_limit(state, area_width, 2)
            .into_iter()
            .skip(1)
            .collect();
    }
    let visible_count = max_height.saturating_sub(1) as usize;
    let start = selector_window_start(state, max_height);
    let rows = all_rows
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_count)
        .collect::<Vec<_>>();

    let mut lines = Vec::with_capacity(rows.len() + 1);

    // ── main 行（索引 0）──
    // 「当前在看主会话」= 没有 viewing_agent_task_id；圆点反映的是这个，而不是光标位置。
    let main_focused = selected == Some(0);
    let main_active = state.viewing_agent_task_id.is_none();
    let main_dot = if main_active {
        theme.success
    } else {
        theme.inactive
    };
    let main_fg = if main_focused || main_active {
        theme.foreground
    } else {
        theme.subtle
    };
    let main_mod = if main_focused {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let viewing_label = crate::core::i18n::t1("ui.agent.viewing");
    let mut main_spans = vec![Span::styled(
        crate::core::i18n::t1("ui.agent.main_conversation"),
        Style::default().fg(main_fg).add_modifier(main_mod),
    )];
    if main_active {
        main_spans.push(Span::styled(
            format!(" · {viewing_label}"),
            theme.subtle_style(),
        ));
    }
    // 导航提示留在会话切换区；选择器持有焦点时 Esc 只退出选择，不能提示返回主会话。
    // 操作提示和统计一样只使用剩余空间，窄窗口先保留名称。
    let hint = if !main_active && selected.is_none() {
        crate::core::i18n::t1("ui.agent.return_hint")
    } else {
        crate::core::i18n::t1("ui.agent.selector_hint")
    };
    lines.push(selector_row(
        main_focused,
        Span::styled(
            if main_active { "● " } else { "○ " },
            Style::default().fg(main_dot),
        ),
        main_spans,
        &hint,
        area_width,
        theme,
    ));

    // ── 各后台代理行 ──
    for (row_index, info) in rows {
        let idx = row_index + 1;
        let focused = selected == Some(idx);
        let viewing = state.viewing_agent_task_id.as_deref() == Some(info.task_id.as_str());

        let stats = if matches!(
            info.status,
            AgentTaskStatus::Failed | AgentTaskStatus::Paused
        ) {
            // 受限结果直接露出查看/续派/关闭入口，不要求手抄 ID；运行项保持原统计。
            crate::core::i18n::t1("ui.agent.handoff_actions")
        } else if state.stale_subagent_tasks.contains(&info.task_id) {
            // 终态通知可能丢失；长时间无进度时明确提示，而不是永久显示运行中。
            format!(
                "{} · {}",
                super::agent_group_render::format_duration(info.elapsed()),
                crate::core::i18n::t1("ui.agent.maybe_disconnected"),
            )
        } else {
            format!(
                "{} · ↓ {}",
                super::agent_group_render::format_duration(info.elapsed()),
                format_tokens(info.tokens),
            )
        };
        let desc = if info.description.trim().is_empty() {
            info.task_description.as_deref().unwrap_or("")
        } else {
            info.description.as_str()
        };

        // 状态标记必须反映任务状态，而不是当前查看对象：之前用
        // `viewing_agent_task_id` 决定 ●/○，导致所有未打开详情的运行中
        // Explore 都显示成空心圆，看起来像没启动。查看状态改用行高亮表达。
        // 「部分完成」是运行时单独的终态（界面状态仍映射为 Failed），
        // 用 ◐ 与警告色与真正的失败区分，与卡片、详情页保持一致。
        let partial = info.is_partial_completion();
        let (status_mark, status_color) = if partial {
            ("◐", theme.warning)
        } else {
            match info.status {
                AgentTaskStatus::Running => ("●", theme.success),
                AgentTaskStatus::Completed => ("", theme.success),
                AgentTaskStatus::Failed | AgentTaskStatus::Rejected => ("×", theme.error),
                AgentTaskStatus::Background => ("·", theme.info),
                AgentTaskStatus::Killed => ("⊘", theme.inactive),
                AgentTaskStatus::Paused => ("◐", theme.warning),
            }
        };

        // 与聊天区任务卡共用命名：任务标题在前，类型和自定义名字是次级信息。
        let mut spans = super::agent_task_render::task_header_spans(
            desc,
            info.name.as_deref(),
            &info.agent_type,
            &info.status,
            "",
            theme,
        );
        if !focused {
            for span in &mut spans {
                span.style = span.style.remove_modifier(Modifier::BOLD);
            }
        }
        // 「部分完成」在标题后给独立标签，与卡片、详情页用同一个词。
        if partial {
            spans.push(Span::styled(
                format!(" · {}", crate::core::i18n::t1("agent.partial")),
                Style::default().fg(theme.warning),
            ));
        }
        if viewing {
            spans.push(Span::styled(
                format!(" · {viewing_label}"),
                theme.subtle_style(),
            ));
        }
        // 完成后不画图标，但仍保留两列状态位，名称不能因此左跳。
        let status_prefix = if status_mark.is_empty() {
            "  ".to_string()
        } else {
            format!("{status_mark} ")
        };
        lines.push(selector_row(
            focused,
            Span::styled(status_prefix, Style::default().fg(status_color)),
            spans,
            &stats,
            area_width,
            theme,
        ));
    }

    lines
}

/// 固定两列焦点位和两列状态位；信息不足时隐藏右侧辅助内容，优先保留任务名。
fn selector_row(
    focused: bool,
    status: Span<'static>,
    title: Vec<Span<'static>>,
    detail: &str,
    width: u16,
    theme: &Theme,
) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            if focused { "› " } else { "  " },
            Style::default().fg(theme.suggestion),
        ),
        status,
    ];
    let available = usize::from(width).saturating_sub(1);
    let content_width = available.saturating_sub(line_spans_display_width(&spans));
    let detail_width = display_width(detail);
    let title_width = line_spans_display_width(&title);
    // 至少保留 24 列标题空间（短标题只留实际宽度），不能让统计挤掉任务名。
    let show_detail = !detail.is_empty() && content_width >= title_width.min(24) + detail_width + 2;
    let title_budget = if show_detail {
        content_width - detail_width - 2
    } else {
        content_width
    };
    spans.extend(truncate_spans_to_width(&title, title_budget));
    if show_detail {
        let pad = available.saturating_sub(line_spans_display_width(&spans) + detail_width);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(detail.to_string(), theme.subtle_style()));
    }
    Line::from(truncate_spans_to_width(&spans, usize::from(width)))
}

/// `10.9k tokens` / `1.2M tokens` 风格的 token 计数（与 agent_task_render 一致）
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
    use crate::ui::state::store::AgentTaskInfo;

    fn bg_task(id: &str, desc: &str) -> AgentTaskInfo {
        AgentTaskInfo {
            task_id: id.to_string(),
            agent_type: "Explore".to_string(),
            description: desc.to_string(),
            status: AgentTaskStatus::Running,
            tool_use_count: 4,
            tokens: 10_900,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at: std::time::Instant::now(),
            finished_at: None,
            sub_entries: Vec::new(),
            entry_idx: 0,
            handoff_summary: None,
        }
    }

    fn state_with(n: usize, desc: &str) -> ChatState {
        let mut state = ChatState::test_fixture();
        for i in 0..n {
            let id = format!("t{i}");
            state
                .active_agent_tasks
                .insert(id.clone(), bg_task(&id, desc));
        }
        state
    }

    /// 有后台代理时即使焦点在输入框也必须显示；没有代理才隐藏。
    #[test]
    fn selector_stays_visible_while_input_has_focus() {
        let mut state = state_with(2, "research");
        assert_eq!(selector_height(&state), 3, "main 行 + 2 个代理");

        state.bg_agent_selection = Some(0);
        assert_eq!(
            selector_height(&state),
            3,
            "focus only changes highlighting"
        );

        state.active_agent_tasks.clear();
        assert_eq!(selector_height(&state), 0, "no rows → hidden");
    }

    /// 高度与实际渲染行数必须一致，否则面板会被裁掉或留空行
    #[test]
    fn height_matches_rendered_line_count() {
        for n in 1..=3 {
            let mut state = state_with(n, "research src/hooks");
            state.bg_agent_selection = Some(0);
            assert_eq!(
                selector_height(&state) as usize,
                render_selector(&state, 80).len(),
                "n = {n}"
            );
        }
    }

    /// 短终端同时存在 Todo 和代理任务时，代理列表收缩但 main 行保留。
    #[test]
    fn selector_respects_available_height() {
        let mut state = state_with(3, "研究任务");
        assert_eq!(selector_height_with_limit(&state, 2), 2);
        assert_eq!(render_selector_with_limit(&state, 80, 2).len(), 2);
        state.bg_agent_selection = Some(3);
        let lines = render_selector_with_limit(&state, 80, 2);
        let rendered: String = lines[1]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            rendered.starts_with("› ● 研究任务"),
            "selected row must remain visible and aligned: {rendered}"
        );
        assert_eq!(selector_height_with_limit(&state, 0), 0);
        assert!(render_selector_with_limit(&state, 80, 0).is_empty());
    }

    #[test]
    fn single_row_keeps_agent_focus_visible_without_mutating_state() {
        let mut state = state_with(3, "研究任务");
        for selected in 1..=3 {
            state.bg_agent_selection = Some(selected);
            let lines = render_selector_with_limit(&state, 80, 1);
            assert_eq!(lines.len(), 1);
            assert!(crate::ui::utils::text::line_plain_text(&lines[0]).starts_with("› ● 研究任务"));
            assert_eq!(state.bg_agent_selection, Some(selected));
        }
        state.bg_agent_selection = Some(0);
        let lines = render_selector_with_limit(&state, 80, 1);
        assert!(crate::ui::utils::text::line_plain_text(&lines[0])
            .contains(&crate::core::i18n::t1("ui.agent.main_conversation")));
    }

    /// 回归：中文描述 + 任意窄宽度都不能 panic（字节切片实现在这里必崩）
    #[test]
    fn render_survives_cjk_description_at_every_width() {
        let mut state = state_with(2, "研究 src/hooks 目录下的组件实现 ");
        state.bg_agent_selection = Some(1);
        state.viewing_agent_task_id = Some("t0".to_string());
        for width in 0..=120u16 {
            let lines = render_selector(&state, width);
            assert_eq!(lines.len(), 3, "width = {width}");
            assert!(
                lines.iter().all(|line| line.width() <= usize::from(width)),
                "rows must not overflow at width = {width}: {lines:?}"
            );
        }
    }

    #[test]
    fn task_title_precedes_type_name_and_viewing_hint() {
        let mut state = state_with(1, "统一 Bash 验证指引");
        let info = state.active_agent_tasks.get_mut("t0").unwrap();
        info.agent_type = "Edit".into();
        info.name = Some("docs-editor".into());
        info.task_description = Some("后台执行中".into());
        state.viewing_agent_task_id = Some("t0".into());
        let lines = render_selector(&state, 100);
        let text = crate::ui::utils::text::line_plain_text(&lines[1]);
        let viewing = crate::core::i18n::t1("ui.agent.viewing");
        assert!(
            text.starts_with("  ● 统一 Bash 验证指引 · Edit · docs-editor"),
            "{text}"
        );
        assert!(text.contains(&format!(" · {viewing}")), "{text}");
        assert!(!text.contains('['));
        assert!(!text.contains("后台执行中"));
        assert!(lines[1].spans.iter().all(|span| !span
            .style
            .add_modifier
            .intersects(Modifier::BOLD | Modifier::UNDERLINED)));
        assert!(crate::ui::utils::text::line_plain_text(&lines[0])
            .contains(&crate::core::i18n::t1("ui.agent.main_conversation")));
    }

    #[test]
    fn focus_keeps_active_rows_aligned_and_completed_tasks_leave_selector() {
        let mut state = state_with(1, "检查工具依赖");
        let info = state.active_agent_tasks.get_mut("t0").unwrap();
        info.finished_at = Some(info.started_at + std::time::Duration::from_secs(3));
        for status in [AgentTaskStatus::Running, AgentTaskStatus::Background] {
            state.active_agent_tasks.get_mut("t0").unwrap().status = status;
            for focus in [None, Some(0), Some(1)] {
                state.bg_agent_selection = focus;
                let lines = render_selector(&state, 100);
                let text = crate::ui::utils::text::line_plain_text(&lines[1]);
                let title_start = text.find("检查工具依赖").unwrap();
                assert_eq!(display_width(&text[..title_start]), 4, "{text}");
                assert_eq!(lines[1].width(), 99, "{text}");
                assert_eq!(text.starts_with("› "), focus == Some(1));
                assert!(text.ends_with("3.0s · ↓ 10.9k tokens"), "{text}");
            }
        }
        state.active_agent_tasks.get_mut("t0").unwrap().status = AgentTaskStatus::Completed;
        assert!(state.background_agent_rows().is_empty());
        assert_eq!(selector_height(&state), 0);
        assert!(state.active_agent_tasks.contains_key("t0"));
    }

    #[test]
    fn narrow_rows_preserve_task_title_before_statistics() {
        let state = state_with(1, "检查工具依赖");
        let lines = render_selector(&state, 24);
        let text = crate::ui::utils::text::line_plain_text(&lines[1]);
        assert!(text.starts_with("  ● 检查工具依赖"), "{text}");
        assert!(!text.contains("tokens"), "{text}");
    }

    #[test]
    fn viewed_agent_is_labeled_after_keyboard_focus_returns_to_input() {
        let mut state = state_with(3, "检查组件");
        state.viewing_agent_task_id = Some("t2".into());
        state.bg_agent_selection = None;
        assert_eq!(selector_window_start(&state, 2), 2);
        let lines = render_selector_with_limit(&state, 100, 2);
        let main = crate::ui::utils::text::line_plain_text(&lines[0]);
        let agent = crate::ui::utils::text::line_plain_text(&lines[1]);
        let label = crate::core::i18n::t1("ui.agent.viewing");
        assert!(!main.contains(&label));
        assert!(
            main.contains(&crate::core::i18n::t1("ui.agent.return_hint")),
            "{main}"
        );
        assert!(
            !main.contains(&crate::core::i18n::t1("ui.agent.selector_hint")),
            "{main}"
        );
        assert!(agent.contains(&label), "{agent}");
        assert!(
            agent.contains("●"),
            "running status remains independent: {agent}"
        );
        let info = state.active_agent_tasks.get_mut("t2").unwrap();
        info.finished_at = Some(info.started_at + std::time::Duration::from_secs(3));
        let lines = render_selector_with_limit(&state, 100, 2);
        crate::ui::test_support::assert_lines_render!("agent_selector_viewing", 100, 2, &lines);

        state.bg_agent_selection = Some(3);
        let lines = render_selector_with_limit(&state, 100, 2);
        let main = crate::ui::utils::text::line_plain_text(&lines[0]);
        assert!(
            main.contains(&crate::core::i18n::t1("ui.agent.selector_hint")),
            "{main}"
        );
        assert!(
            !main.contains(&crate::core::i18n::t1("ui.agent.return_hint")),
            "{main}"
        );

        state.bg_agent_selection = None;
        state.viewing_agent_task_id = None;
        let lines = render_selector_with_limit(&state, 100, 2);
        assert_eq!(selector_window_start(&state, 2), 0);
        let main = crate::ui::utils::text::line_plain_text(&lines[0]);
        assert!(main.contains(&label));
        assert!(
            main.contains(&crate::core::i18n::t1("ui.agent.selector_hint")),
            "{main}"
        );
        assert!(
            !main.contains(&crate::core::i18n::t1("ui.agent.return_hint")),
            "{main}"
        );
        assert!(!crate::ui::utils::text::line_plain_text(&lines[1]).contains(&label));
    }

    #[test]
    fn running_state_mark_is_visible_without_opening_agent() {
        let state = state_with(1, "research");
        let lines = render_selector(&state, 80);
        let rendered: String = lines[1]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            rendered.contains("●"),
            "running agents must look active: {rendered}"
        );
        assert!(
            !rendered.contains("○"),
            "viewing must not control running marker"
        );
    }

    /// 「部分完成」终态：选择器显示独立标签和 ◐ 标记，与失败区分。
    #[test]
    fn partial_completion_row_shows_partial_label_and_mark() {
        let mut state = state_with(1, "扫描仓库");
        let info = state.active_agent_tasks.get_mut("t0").unwrap();
        info.status = AgentTaskStatus::Failed;
        info.last_tool_info = Some(
            "PARTIAL COMPLETION (incomplete — do not report as done): budget exhausted | partial: x"
                .to_string(),
        );
        // 选择器只收「Failed 且有交接报告」的终态（见 background_agent_rows）。
        info.handoff_summary = Some("**Status**: `partial`".to_string());
        let lines = render_selector(&state, 120);
        let text = crate::ui::utils::text::line_plain_text(&lines[1]);
        assert!(
            text.contains(&crate::core::i18n::t1("agent.partial")),
            "{text}"
        );
        assert!(text.contains('◐'), "{text}");
        assert!(
            !text.contains(&crate::core::i18n::t1("agent.failed")),
            "{text}"
        );
    }
}
