use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};

use crate::core::i18n;
use crate::ui::events::key_context::KeyContext;
use crate::ui::state::{ChatState, PasteKind};

const MAX_RENDER_LINES: usize = 100;
const FOLDED_PREVIEW_MAX_CHARS: usize = 72;

/// 输入边框优先显示任务名，不让完整 UUID 挤掉恢复快捷键。
fn subagent_target_label(state: &ChatState, task_id: &str) -> String {
    let task = state.active_agent_tasks.get(task_id);
    let title = task
        .and_then(|task| {
            [
                Some(task.description.as_str()),
                task.name.as_deref(),
                task.task_description.as_deref(),
            ]
            .into_iter()
            .flatten()
            .find(|label| !label.trim().is_empty())
        })
        .map(|label| label.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|| {
            task_id
                .strip_prefix("agent-")
                .unwrap_or(task_id)
                .chars()
                .take(8)
                .collect()
        });
    crate::ui::utils::render::truncate_to_display_width(&title, 24)
}

/// 详情仅支持仍在运行的后台任务；终态或失联记录不能承诺 Enter 可发送。
fn viewed_subagent_placeholder_key(state: &ChatState) -> &'static str {
    let Some(id) = state.viewing_agent_task_id.as_ref() else {
        return "ui.agent.input.read_only_placeholder";
    };
    if state.closed_subagent_tasks.contains(id) {
        return "ui.agent.input.read_only_placeholder";
    }
    let Some(task) = state.active_agent_tasks.get(id) else {
        return "ui.agent.input.read_only_placeholder";
    };
    if task.agent_type == "BashTask" || id.starts_with("bash-") {
        return "ui.agent.input.read_only_placeholder";
    }
    match task.status {
        crate::types::AgentTaskStatus::Running | crate::types::AgentTaskStatus::Background
            if task.is_async =>
        {
            "ui.agent.input.placeholder"
        }
        crate::types::AgentTaskStatus::Paused => "ui.agent.input.paused_placeholder",
        crate::types::AgentTaskStatus::Completed
        | crate::types::AgentTaskStatus::Failed
        | crate::types::AgentTaskStatus::Killed => "ui.agent.input.resume_placeholder",
        _ => "ui.agent.input.read_only_placeholder",
    }
}

fn truncate_for_preview(value: &str, max_chars: usize) -> String {
    if value.is_empty() {
        return i18n::t1("ui.input.empty");
    }
    let mut out = String::new();
    let mut count = 0usize;
    for ch in value.chars() {
        if count >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
        count += 1;
    }
    if out.is_empty() {
        i18n::t1("ui.input.empty")
    } else {
        out
    }
}

/// Calculate border color based on approval mode and input prefix
pub fn resolve_border_color(state: &ChatState) -> Color {
    let theme = state.theme_manager.current();
    let first_line = state
        .textarea
        .lines()
        .first()
        .map(|s| s.trim())
        .unwrap_or("");
    let base_color = match state.approval_mode {
        crate::types::ApprovalMode::Default => theme.input_border,
        crate::types::ApprovalMode::AcceptEdits => theme.success,
        crate::types::ApprovalMode::Plan => theme.info,
        crate::types::ApprovalMode::BypassPermissions => theme.error,
        // 与 bypass 同属「注意：会被拒」的警示色，但深一档 —— 不是"全部放行"
        // 而是"其余一律拒"。
        crate::types::ApprovalMode::DontAsk => theme.warning,
        crate::types::ApprovalMode::Auto => theme.success,
    };
    // Send animation: brief cyan flash when message is sent
    if let Some(since) = state.send_animation_since {
        if since.elapsed() < std::time::Duration::from_millis(300) {
            return theme.primary;
        }
    }
    // Vim mode override: green border in Normal mode
    if state.vim_enabled && state.vim_state.is_normal_mode() {
        return theme.success;
    }
    if state.input_intent == crate::types::InputIntent::Literal
        || state.viewing_agent_task_id.is_some()
    {
        return base_color;
    }
    if first_line.starts_with('!') {
        if state.approval_mode == crate::types::ApprovalMode::Plan {
            base_color // Plan mode keeps cyan even with !
        } else {
            theme.secondary
        }
    } else if first_line.starts_with('/') {
        theme.primary
    } else {
        base_color
    }
}

/// 粘贴记录保留供撤销恢复；只有正文里仍存在完整引用时才禁用旧式整框折叠。
fn has_active_paste_blocks(state: &ChatState) -> bool {
    state.paste_segments.iter().any(|segment| {
        let reference = match &segment.kind {
            PasteKind::Text => {
                crate::ui::state::format_text_paste_ref(segment.id, segment.line_count)
            }
            PasteKind::Image { .. } | PasteKind::AttachedImage(_) => {
                crate::ui::state::format_image_paste_ref(segment.id)
            }
            PasteKind::Files(_) => crate::ui::state::format_files_paste_ref(segment.id),
        };
        state
            .textarea
            .lines()
            .iter()
            .any(|line| line.contains(&reference))
    })
}

/// 按当前宽度测量视觉行，软换行不修改实际提交的正文。
pub fn calc_input_height(state: &mut ChatState, width: u16) -> u16 {
    let total_lines = state.input_line_count;
    let has_paste_blocks = has_active_paste_blocks(state);
    let can_fold = total_lines >= crate::ui::state::INPUT_FOLD_MIN_LINES;
    let is_folded = can_fold && state.input_folded && !has_paste_blocks;

    let content_lines = if is_folded {
        2
    } else if total_lines > MAX_RENDER_LINES {
        MAX_RENDER_LINES
    } else {
        usize::from(state.textarea.measure(width).content_rows).clamp(1, MAX_RENDER_LINES)
    };

    // Block with TOP + BOTTOM borders adds 2 lines
    (content_lines as u16) + 2
}

/// Render the input box with proper Block borders.
/// Uses textarea widget for proper cursor handling.
pub fn render_input(f: &mut Frame<'_>, state: &ChatState, area: Rect) {
    let _theme_scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    // Clear the area first, then overwrite with terminal's default background
    f.render_widget(Clear, area);
    // Use a block with no background to let terminal's own color show through
    f.render_widget(
        Block::default().style(Style::default().bg(Color::Reset)),
        area,
    );

    let border_color = resolve_border_color(state);

    let total_lines = state.input_line_count;
    let has_paste_blocks = has_active_paste_blocks(state);
    let can_fold = total_lines >= crate::ui::state::INPUT_FOLD_MIN_LINES;
    let is_folded = can_fold && state.input_folded && !has_paste_blocks;

    // Block with cursor position in top-right corner
    let (cursor_row, cursor_col) = state.textarea.cursor();
    let count_label = format!("{}:{}", cursor_row + 1, cursor_col + 1);
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(border_color))
        .title_top(
            Line::from(Span::styled(
                format!(" {} ", count_label),
                crate::ui::themes::theme::muted_style(),
            ))
            .alignment(ratatui::layout::Alignment::Right),
        );

    // 边框只显示需要处理的输入状态；常驻导航提示归会话选择器，不混入输入区。
    let input_notice = if state.pending_subagent_input.is_some() {
        Some(i18n::t1("ui.agent.input.pending"))
    } else {
        state
            .subagent_input_target
            .as_ref()
            .filter(|task_id| state.viewing_agent_task_id.as_ref() != Some(*task_id))
            .map(|task_id| {
                let target = subagent_target_label(state, task_id);
                i18n::t1("ui.agent.input.target_changed").replace("{task_id}", &target)
            })
    };
    let block = if let Some(label) = input_notice {
        block.title_bottom(Line::from(Span::styled(
            format!(" {label} "),
            crate::ui::themes::theme::muted_style(),
        )))
    } else {
        block
    };
    let inner_area = block.inner(area);
    f.render_widget(block, area);

    // 补全和常驻任务面板仍接收正文输入，其余独占上下文不显示主输入光标。
    let context = KeyContext::of(state);
    let show_cursor = !context.is_exclusive()
        || context == KeyContext::SuggestionOverlay
        || state.subagent_input_focused();

    // 行内粘贴引用与普通文字共用 textarea 的软换行、滚动和光标布局。
    if is_folded {
        let lines = build_folded_lines(state, total_lines);
        let para = Paragraph::new(lines).wrap(Wrap { trim: false });
        f.render_widget(para, inner_area);
        if show_cursor && inner_area.width > 0 && inner_area.height > 0 {
            f.set_cursor_position((inner_area.x, inner_area.y));
        }
    } else {
        f.render_widget(&state.textarea, inner_area);
        // 空输入时覆盖主会话 placeholder，不重建 textarea 或改变输入/撤销历史。
        if state.viewing_agent_task_id.is_some()
            && state.textarea.lines().iter().all(String::is_empty)
        {
            let placeholder = match viewed_subagent_placeholder_key(state) {
                "ui.agent.input.placeholder" => i18n::t1("ui.agent.input.placeholder"),
                "ui.agent.input.paused_placeholder" => {
                    i18n::t1("ui.agent.input.paused_placeholder")
                }
                "ui.agent.input.resume_placeholder" => {
                    i18n::t1("ui.agent.input.resume_placeholder")
                }
                _ => i18n::t1("ui.agent.input.read_only_placeholder"),
            };
            f.render_widget(Clear, inner_area);
            f.render_widget(
                Paragraph::new(placeholder).style(ghost_hint_style()),
                inner_area,
            );
        }
        // 输入库已算好含宽字符和滚动的屏幕坐标，交给终端绘制原生光标。
        // 不向差分缓冲写反色光标块，避免快速删除时在部分终端留下色块。
        if let Some(position) = state.textarea.rendered_cursor_position() {
            if show_cursor && inner_area.contains(position) {
                f.set_cursor_position(position);
            }
        }
        render_input_ghost_hint(f, state, inner_area);
    }
}

/// 输入框内的灰色提示：命令名敲完整后，把还没输入的参数占位接在光标后面。
///
/// 只在「候选浮层已收起 + 单行 + 光标在行尾」时绘制：浮层开着时提示与候选列表
/// 重复，光标不在行尾时会盖住右侧已输入的文字。提示是纯视觉的，不进 textarea，
/// 因此不改变提交内容、软换行和光标布局。
fn render_input_ghost_hint(f: &mut Frame<'_>, state: &ChatState, inner_area: Rect) {
    if state.viewing_agent_task_id.is_some()
        || state.subagent_input_target.is_some()
        || !state.command_hints.is_empty()
        || inner_area.width < 8
        || inner_area.height == 0
    {
        return;
    }
    let lines = state.textarea.lines();
    let [line] = lines else {
        return;
    };
    let typed = line.trim_end();
    if !typed.starts_with('/') {
        return;
    }
    // 光标必须落在行尾，否则提示会覆盖光标右侧的文字。
    let (row, col) = state.textarea.cursor();
    if row != 0 || col != line.chars().count() {
        return;
    }
    let Some(usage) = crate::commands::system::command_usage(typed) else {
        return;
    };
    // 只补「还没输入的那一截」。已输入参数时 typed 不再是 usage 的前缀，
    // 这时再把整条用法接上去会重复成 `/resume sess /resume [session]`；
    // 命令名大小写折叠后仍算前缀（`/RESUME` 也要给提示）。
    let ghost = usage
        .get(..typed.len())
        .filter(|head| head.eq_ignore_ascii_case(typed))
        .and_then(|_| usage.get(typed.len()..))
        .unwrap_or("")
        .trim_start();
    if ghost.is_empty() {
        return;
    }
    let Some(cursor) = state.textarea.rendered_cursor_position() else {
        return;
    };
    if cursor.y != inner_area.y || !inner_area.contains(cursor) {
        return;
    }
    // 让开光标所在格：终端原生光标画在最上面，提示从下一格起。
    let x = cursor.x.saturating_add(1);
    let width = (inner_area.x + inner_area.width).saturating_sub(x);
    if width < 4 {
        return;
    }
    let area = Rect::new(x, cursor.y, width, 1);
    let hint = crate::ui::utils::text::truncate_display(ghost, width as usize);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, ghost_hint_style()))),
        area,
    );
}

/// 内联提示固定用中性灰 #888888，**不跟随主题**。
///
/// `muted_style()`（`Color::DarkGray`）和 `theme.subtle` 都可能被终端调色板或
/// 主题映射成彩色（实测 `DarkGray` 在部分终端渲染成橙色），而"提示文字是灰的"
/// 是用户明确要的语义，所以这里写死 RGB 灰，不再走 ANSI 索引色。
fn ghost_hint_style() -> Style {
    Style::default().fg(Color::Rgb(136, 136, 136))
}

fn build_folded_lines(state: &ChatState, total_lines: usize) -> Vec<Line<'static>> {
    let all_lines = state.textarea.lines();
    let first_non_empty = all_lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.as_str())
        .unwrap_or("");
    let preview = truncate_for_preview(first_non_empty, FOLDED_PREVIEW_MAX_CHARS);
    vec![
        Line::from(vec![
            Span::styled(
                i18n::t1("ui.input.paste_folded")
                    .replace("{lines}", &total_lines.saturating_sub(1).to_string()),
                Style::default().fg(state.theme_manager.current().warning),
            ),
            Span::styled(
                " (Alt+P 展开)".to_string(),
                crate::ui::themes::theme::muted_style(),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "预览: ".to_string(),
                crate::ui::themes::theme::muted_style(),
            ),
            Span::raw(preview),
        ]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ApprovalMode;
    use crate::ui::state::ChatState;
    use crate::ui::test_support::assert_render;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::Terminal;

    fn make_state(mode: ApprovalMode, input: &str) -> ChatState {
        // test_fixture 而非 new()：new() 会读 ~/.star/history.json 和环境变量，
        // 同一份断言在不同机器上结果可能不同。
        let mut state = ChatState::test_fixture();
        state.approval_mode = mode;
        state.textarea.insert_str(input);
        state.input_line_count = state.textarea.lines().len();
        state
    }

    #[test]
    fn subagent_detail_keeps_border_clean_and_prefix_literal() {
        let mut state = ChatState::test_fixture();
        state.set_input_text("/model");
        state.enter_teammate_view("viewed-task");
        let before = state.prepared_input().unwrap();
        let mut terminal = Terminal::new(TestBackend::new(120, 3)).unwrap();
        terminal
            .draw(|f| render_input(f, &state, f.area()))
            .unwrap();
        let drawn = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!((0..120).all(|x| terminal.backend().buffer()[(x, 2)].symbol() == "─"));
        assert!(!drawn.contains("viewed-t"));
        assert_eq!(state.prepared_input().unwrap(), before);
        assert_eq!(
            resolve_border_color(&state),
            state.theme_manager.current().input_border
        );
        assert!(state.pending_subagent_input.is_none());
        assert!(terminal.backend().cursor_visible());
    }

    #[test]
    fn subagent_detail_uses_contextual_placeholders_without_border_help() {
        use crate::types::AgentTaskStatus;
        use crate::ui::state::store::AgentTaskInfo;

        for (status, is_async, _can_send, placeholder_text) in [
            (
                AgentTaskStatus::Running,
                true,
                true,
                i18n::t1("ui.agent.input.placeholder"),
            ),
            (
                AgentTaskStatus::Background,
                true,
                true,
                i18n::t1("ui.agent.input.placeholder"),
            ),
            (
                AgentTaskStatus::Paused,
                true,
                false,
                i18n::t1("ui.agent.input.paused_placeholder"),
            ),
            (
                AgentTaskStatus::Completed,
                true,
                false,
                i18n::t1("ui.agent.input.resume_placeholder"),
            ),
            (
                AgentTaskStatus::Failed,
                true,
                false,
                i18n::t1("ui.agent.input.resume_placeholder"),
            ),
            (
                AgentTaskStatus::Killed,
                true,
                false,
                i18n::t1("ui.agent.input.resume_placeholder"),
            ),
            (
                AgentTaskStatus::Rejected,
                true,
                false,
                i18n::t1("ui.agent.input.read_only_placeholder"),
            ),
            (
                AgentTaskStatus::Running,
                false,
                false,
                i18n::t1("ui.agent.input.read_only_placeholder"),
            ),
        ] {
            let mut state = ChatState::test_fixture();
            state.active_agent_tasks.insert(
                "child".into(),
                AgentTaskInfo {
                    task_id: "child".into(),
                    agent_type: "Explore".into(),
                    description: "A very long repeated subagent title that belongs in the header"
                        .into(),
                    status,
                    tool_use_count: 0,
                    tokens: 0,
                    is_async,
                    is_resolved: false,
                    is_error: false,
                    last_tool_info: None,
                    name: None,
                    task_description: None,
                    started_at: std::time::Instant::now(),
                    finished_at: None,
                    sub_entries: Vec::new(),
                    entry_idx: 0,
                    handoff_summary: None,
                },
            );
            state.enter_teammate_view("child");
            let placeholder = placeholder_text;
            let before = state.prepared_input().unwrap();
            for width in [48, 120] {
                let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
                terminal
                    .draw(|f| render_input(f, &state, f.area()))
                    .unwrap();
                let drawn: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(drawn.contains(&placeholder), "{drawn}");
                assert!(
                    (0..width).all(|x| terminal.backend().buffer()[(x, 2)].symbol() == "─"),
                    "input border must not contain navigation help: {drawn}"
                );
                assert!(!drawn.contains("A very long"));
                assert!(!drawn.contains(&i18n::t1("ui.input.placeholder")));
                assert_eq!(state.prepared_input().unwrap(), before);
            }
            state.exit_teammate_view();
            let mut terminal = Terminal::new(TestBackend::new(160, 3)).unwrap();
            terminal
                .draw(|f| render_input(f, &state, f.area()))
                .unwrap();
            let drawn: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(drawn.contains(&i18n::t1("ui.input.placeholder")), "{drawn}");
        }
    }

    #[test]
    fn subagent_pending_ack_keeps_draft_and_clears_notice_after_ack() {
        let mut state = ChatState::test_fixture();
        state.set_input_text("draft awaiting acknowledgement");
        state.enter_teammate_view("child");
        let before = state.prepared_input().unwrap();
        let (_sender, receiver) = tokio::sync::mpsc::channel(1);
        state.pending_subagent_input = Some(crate::ui::state::store::PendingSubagentInput {
            task_id: "child".into(),
            input: before.clone(),
            response: receiver,
        });
        let mut terminal = Terminal::new(TestBackend::new(120, 3)).unwrap();
        terminal
            .draw(|f| render_input(f, &state, f.area()))
            .unwrap();
        let drawn: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(drawn.contains(&i18n::t1("ui.agent.input.pending")));
        assert!(drawn.contains("draft awaiting acknowledgement"));
        assert_eq!(state.prepared_input().unwrap(), before);
        assert!(state.pending_subagent_input.is_some());

        state.pending_subagent_input = None;
        terminal
            .draw(|f| render_input(f, &state, f.area()))
            .unwrap();
        assert!((0..120).all(|x| terminal.backend().buffer()[(x, 2)].symbol() == "─"));
        assert_eq!(state.prepared_input().unwrap(), before);
    }

    #[test]
    fn orphan_draft_shows_recovery_before_a_compact_task_id() {
        let mut state = ChatState::test_fixture();
        state.set_input_text("kept draft");
        let id = "agent-45c6d5ab-d493-46bf-b951-6699ec426b3e";
        state.subagent_input_target = Some(id.into());
        assert_eq!(subagent_target_label(&state, id), "45c6d5ab");
        let mut terminal = Terminal::new(TestBackend::new(60, 3)).unwrap();
        terminal
            .draw(|f| render_input(f, &state, f.area()))
            .unwrap();
        let drawn: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(drawn.contains("Ctrl+G"), "{drawn}");
        assert!(!drawn.contains(id));
        assert_eq!(state.subagent_input_target.as_deref(), Some(id));
        assert_eq!(state.input, "kept draft");
    }

    #[test]
    fn test_height_empty() {
        let mut state = make_state(ApprovalMode::Default, "");
        assert_eq!(calc_input_height(&mut state, 60), 3);
    }

    #[test]
    fn test_height_single() {
        let mut state = make_state(ApprovalMode::Default, "hello");
        assert_eq!(calc_input_height(&mut state, 60), 3);
    }

    #[test]
    fn test_height_multi() {
        let mut state = make_state(ApprovalMode::Default, "a\nb\nc");
        assert_eq!(calc_input_height(&mut state, 60), 5);
    }

    /// 测量、绘制和光标共用输入库的软换行布局；缩放不能往正文插入换行。
    #[test]
    fn long_input_wraps_and_resizes_without_changing_text() {
        use ratatui::backend::Backend;

        for text in [
            "abcdefghijklmnopqrstuvwx",
            "中文输入中文输入中文输入",
            "ＡＡＡＡＡＡＡＡ",
        ] {
            let mut state = make_state(ApprovalMode::Default, text);
            let narrow_height = calc_input_height(&mut state, 12);
            assert!(narrow_height > 3, "text={text:?}, height={narrow_height}");
            let mut terminal = Terminal::new(TestBackend::new(12, narrow_height)).unwrap();
            terminal
                .draw(|f| render_input(f, &state, f.area()))
                .unwrap();
            let cursor = terminal.backend_mut().get_cursor_position().unwrap();
            assert!(cursor.y > 1 && cursor.y < narrow_height - 1);
            assert!(terminal.backend().cursor_visible());
            let drawn: String = (1..narrow_height - 1)
                .flat_map(|y| (0..12).map(move |x| (x, y)))
                .filter_map(|pos| terminal.backend().buffer().cell(pos))
                .map(|cell| cell.symbol())
                .collect::<String>()
                .replace(' ', "");
            assert_eq!(drawn, text);
            assert_eq!(state.textarea.lines(), [text]);
            assert_eq!(calc_input_height(&mut state, 100), 3);
            assert_eq!(calc_input_height(&mut state, 12), narrow_height);
            state.set_input_text("");
            assert_eq!(calc_input_height(&mut state, 12), 3);
        }
    }

    #[test]
    fn inline_paste_references_keep_text_wrapping_and_cursor_visible() {
        use crate::ui::events::clipboard_paste::{
            insert_image_paste_block, insert_paste_block, sync_input_from_textarea,
        };
        use ratatui::backend::Backend;

        for prefix in ["", "前文"] {
            let mut state = make_state(ApprovalMode::Default, prefix);
            insert_paste_block(&mut state, "段落正文\n".repeat(60));
            insert_image_paste_block(&mut state, "/tmp/render-only.png".into(), 1, 1);
            state.textarea.insert_str("后续说明abc");
            sync_input_from_textarea(&mut state);
            let raw = state.input.clone();
            for width in [120, 12, 40] {
                let height = calc_input_height(&mut state, width);
                assert_eq!(height, state.textarea.measure(width).content_rows + 2);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|f| render_input(f, &state, f.area()))
                    .unwrap();
                let drawn: String = (1..height - 1)
                    .flat_map(|y| (0..width).map(move |x| (x, y)))
                    .filter_map(|pos| terminal.backend().buffer().cell(pos))
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .replace(' ', "");
                assert_eq!(drawn, raw.replace(' ', ""), "width={width}");
                assert!(terminal.backend().cursor_visible());
                let cursor = terminal.backend_mut().get_cursor_position().unwrap();
                assert_eq!(Some(cursor), state.textarea.rendered_cursor_position());
                assert!(cursor.y >= 1 && cursor.y < height - 1);
                assert_eq!(state.textarea.lines().join("\n"), raw);
            }
            let mut terminal = Terminal::new(TestBackend::new(12, 4)).unwrap();
            terminal
                .draw(|f| render_input(f, &state, f.area()))
                .unwrap();
            let cursor = terminal.backend_mut().get_cursor_position().unwrap();
            assert!(terminal.backend().cursor_visible());
            assert!(cursor.y >= 1 && cursor.y < 3);
        }
    }

    #[test]
    fn expanded_input_over_one_hundred_lines_keeps_the_cursor_visible() {
        use ratatui::backend::Backend;

        let text = (0..120)
            .map(|i| format!("line-{i:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = make_state(ApprovalMode::Default, &text);
        state.input_folded = false;
        assert_eq!(calc_input_height(&mut state, 40), 102);
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|f| render_input(f, &state, f.area()))
            .unwrap();
        let drawn = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(drawn.contains("line-119"));
        assert!(!drawn.contains("line-000"));
        let cursor = terminal.backend_mut().get_cursor_position().unwrap();
        assert!(cursor.y >= 1 && cursor.y < 7);
        assert!(terminal.backend().cursor_visible());
        assert_eq!(state.textarea.lines().join("\n"), text);
    }

    #[test]
    fn test_border_color_default() {
        let state = make_state(ApprovalMode::Default, "");
        // Default 模式的边框色来自主题（theme.input_border），硬编码具体色值
        // 会在换主题时再次失效，所以直接对当前主题断言。
        assert_eq!(
            resolve_border_color(&state),
            state.theme_manager.current().input_border
        );
    }

    #[test]
    fn test_border_color_plan() {
        let state = make_state(ApprovalMode::Plan, "");
        assert_eq!(
            resolve_border_color(&state),
            state.theme_manager.current().info
        );
    }

    #[test]
    fn test_border_color_bypass_permissions() {
        let state = make_state(ApprovalMode::BypassPermissions, "");
        assert_eq!(
            resolve_border_color(&state),
            state.theme_manager.current().error
        );
    }

    #[test]
    fn test_border_color_bash() {
        let state = make_state(ApprovalMode::Default, "!ls");
        assert_eq!(
            resolve_border_color(&state),
            state.theme_manager.current().secondary
        );
    }

    #[test]
    fn markdown_hash_keeps_the_normal_input_border() {
        for mode in [ApprovalMode::Default, ApprovalMode::Plan] {
            let normal = make_state(mode.clone(), "ordinary message");
            let markdown = make_state(mode, "# Markdown heading");
            assert_eq!(
                resolve_border_color(&markdown),
                resolve_border_color(&normal)
            );
        }
    }

    #[test]
    fn test_border_color_command() {
        let state = make_state(ApprovalMode::Default, "/help");
        assert_eq!(
            resolve_border_color(&state),
            state.theme_manager.current().primary
        );
    }

    #[test]
    fn input_modes_follow_custom_semantic_colors() {
        let mut state = make_state(ApprovalMode::Default, "");
        let theme = state.theme_manager.current_mut();
        theme.input_border = Color::Indexed(120);
        theme.success = Color::Indexed(121);
        theme.info = Color::Indexed(122);
        theme.error = Color::Indexed(123);
        theme.warning = Color::Indexed(124);
        theme.secondary = Color::Indexed(125);
        theme.primary = Color::Indexed(126);
        let theme = theme.clone();
        for (mode, color) in [
            (ApprovalMode::Default, theme.input_border),
            (ApprovalMode::AcceptEdits, theme.success),
            (ApprovalMode::Plan, theme.info),
            (ApprovalMode::BypassPermissions, theme.error),
            (ApprovalMode::DontAsk, theme.warning),
            (ApprovalMode::Auto, theme.success),
        ] {
            state.approval_mode = mode;
            assert_eq!(resolve_border_color(&state), color);
        }
        state.approval_mode = ApprovalMode::Default;
        state.set_input_text("!command");
        assert_eq!(resolve_border_color(&state), theme.secondary);
        state.set_input_text("/help");
        assert_eq!(resolve_border_color(&state), theme.primary);
        state.send_animation_since = Some(std::time::Instant::now());
        assert_eq!(resolve_border_color(&state), theme.primary);
    }

    #[test]
    fn test_render_shows_content() {
        let state = make_state(ApprovalMode::Default, "hello world");
        let backend = TestBackend::new(60, 5);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let area = Rect::new(0, 0, 60, 5);
                render_input(f, &state, area);
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        // Check that "hello" text appears in the buffer
        let mut found_hello = false;
        for y in 0..5 {
            let mut line = String::new();
            for x in 0..60 {
                line.push_str(buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            if line.contains("hello") {
                found_hello = true;
                break;
            }
        }
        assert!(found_hello, "Text 'hello' should appear in rendered output");
    }

    /// 连续删除必须清掉旧字符与光标样式，不能只验证一张空输入快照。
    #[test]
    fn deleting_wide_input_clears_previous_frames() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = make_state(
            ApprovalMode::Default,
            "中文删除abc 全角ＡＢＣ ".repeat(12).as_str(),
        );
        let mut terminal = Terminal::new(TestBackend::new(180, 5)).unwrap();
        loop {
            state.input_line_count = state.textarea.lines().len();
            terminal
                .draw(|f| render_input(f, &state, f.area()))
                .unwrap();
            assert!(terminal
                .backend()
                .buffer()
                .content
                .iter()
                .all(|cell| { !cell.modifier.contains(Modifier::REVERSED) }));
            assert!(terminal.backend().cursor_visible());
            use ratatui::backend::Backend;
            assert_eq!(
                terminal.backend_mut().get_cursor_position().unwrap(),
                state.textarea.rendered_cursor_position().unwrap(),
            );
            if state.textarea.lines() == [""] {
                break;
            }
            assert!(state
                .textarea
                .input(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)));
        }
        let expected = make_state(ApprovalMode::Default, "");
        let mut clean_terminal = Terminal::new(TestBackend::new(180, 5)).unwrap();
        clean_terminal
            .draw(|f| render_input(f, &expected, f.area()))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer(),
            clean_terminal.backend().buffer()
        );
    }

    /// 独占确认或弹窗接管键盘时，普通与折叠输入都必须交还原生光标。
    #[test]
    fn native_cursor_follows_input_focus() {
        use crate::ui::state::modal::Modal;

        let cases: &[(fn(&mut ChatState), bool)] = &[
            (|_| {}, true),
            (|s| s.show_command_hints = true, true),
            (|s| s.task_panel.is_visible = true, true),
            (|s| s.vim_enabled = true, true),
            (|s| s.is_awaiting_confirmation = true, false),
            (|s| s.show_clear_confirmation = true, false),
            (|s| s.pending_model_confirmation = true, false),
            (|s| s.bg_agent_selection = Some(0), false),
            (|s| s.show_help = true, false),
            (|s| s.push_modal(Modal::Palette), false),
            (|s| s.push_modal(Modal::InputModal), false),
        ];
        for folded in [false, true] {
            let mut terminal = Terminal::new(TestBackend::new(60, 5)).unwrap();
            for (configure, visible) in cases {
                let mut focused_state = make_state(
                    ApprovalMode::Default,
                    if folded {
                        "a\nb\nc\nd\ne\nf\ng\nh"
                    } else {
                        "中文"
                    },
                );
                focused_state.input_folded = folded;
                configure(&mut focused_state);
                terminal
                    .draw(|f| render_input(f, &focused_state, f.area()))
                    .unwrap();
                assert_eq!(
                    terminal.backend().cursor_visible(),
                    *visible,
                    "context={:?}, folded={folded}",
                    KeyContext::of(&focused_state),
                );
            }
        }
    }

    /// 输入框内的灰色提示：命令名完整后把参数占位接在光标后，不占新行、不改正文。
    #[test]
    fn ghost_hint_shows_remaining_arguments_after_cursor() {
        use ratatui::backend::Backend;

        let state = make_state(ApprovalMode::Default, "/loop");
        let mut terminal = Terminal::new(TestBackend::new(60, 5)).unwrap();
        terminal
            .draw(|f| render_input(f, &state, f.area()))
            .unwrap();
        let row: String = (0..60)
            .filter_map(|x| terminal.backend().buffer().cell((x, 1)))
            .map(|cell| cell.symbol())
            .collect();
        assert!(row.contains("/loop"), "{row}");
        assert!(
            row.contains("[<interval>]"),
            "参数占位应出现在输入框内: {row}"
        );
        // 提示必须是中性灰：主题/终端可能把 DarkGray 渲染成彩色，写死 RGB 才稳。
        let hint_cell = (0..60)
            .filter_map(|x| terminal.backend().buffer().cell((x, 1)))
            .find(|cell| cell.symbol() == "[")
            .expect("提示起始格应存在");
        assert_eq!(hint_cell.fg, Color::Rgb(136, 136, 136));
        // 提示不得改动提交内容与光标布局。
        assert_eq!(state.textarea.lines(), ["/loop"]);
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            state.textarea.rendered_cursor_position().unwrap()
        );
    }

    /// 光标不在行尾、候选浮层打开或非命令输入时都不画提示，避免覆盖已有文字。
    #[test]
    fn ghost_hint_skips_when_it_would_overwrite_text() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        fn drawn_row(state: &ChatState) -> String {
            let mut terminal = Terminal::new(TestBackend::new(60, 5)).unwrap();
            terminal.draw(|f| render_input(f, state, f.area())).unwrap();
            (0..60)
                .filter_map(|x| terminal.backend().buffer().cell((x, 1)))
                .map(|cell| cell.symbol())
                .collect()
        }

        // 光标回到行首：右侧还有已输入文字，不画。
        let mut mid = make_state(ApprovalMode::Default, "/loop");
        mid.textarea
            .input(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        let row = drawn_row(&mid);
        assert!(
            !row.contains("[<interval>]"),
            "光标在行首时不应覆盖正文: {row}"
        );

        // 候选浮层打开时不重复提示。
        let mut popup = make_state(ApprovalMode::Default, "/loop");
        popup.command_hints = vec!["/loop add - Run a prompt on a schedule".to_string()];
        let row = drawn_row(&popup);
        assert!(
            !row.contains("[<interval>]"),
            "浮层打开时不应画内联提示: {row}"
        );

        // 普通文本与无参数的叶子命令都没有提示。
        for text in ["hello", "/help"] {
            let state = make_state(ApprovalMode::Default, text);
            let row = drawn_row(&state);
            assert!(!row.contains("[<interval>]"), "{text}: {row}");
        }

        // 已经敲了参数就不再补整条用法：否则会重复成
        // `/resume sess /resume [session]`（typed 不再是 usage 的前缀）。
        for text in ["/loop 5m", "/resume sess", "/loop a"] {
            let state = make_state(ApprovalMode::Default, text);
            let row = drawn_row(&state);
            assert!(
                !row.contains("/loop [") && !row.contains("/resume ["),
                "已输入参数时不应重复整条用法: {text} -> {row}"
            );
        }

        // 大小写折叠后仍算前缀，提示照常给。
        let upper = make_state(ApprovalMode::Default, "/LOOP");
        let row = drawn_row(&upper);
        assert!(row.contains("[<interval>]"), "大小写折叠应保留提示: {row}");
    }

    // ── 渲染快照 ────────────────────────────────────────────────────────────
    //
    // `resolve_border_color` 随 approval mode 给三种边框色，底下 4 个
    // `test_border_color_*` 只能断言"取到了某个 Color"，看不出这个颜色实际
    // 落在哪几格。快照把 cell 位置和样式都钉进基线：边框色改动、多行输入的
    // 框高、placeholder 的落位，任何一处偏移都会变成一条 diff。

    /// 空输入 —— 框架与 placeholder。
    #[test]
    fn snapshot_default_placeholder() {
        let state = make_state(ApprovalMode::Default, "");
        assert_render!("chat_input_default_empty", 44, 5, |f| {
            render_input(f, &state, f.area())
        });
    }

    /// 单行输入 —— Plan 模式边框为 cyan。
    #[test]
    fn snapshot_plan_single_line() {
        let state = make_state(ApprovalMode::Plan, "hello world");
        assert_render!("chat_input_plan_single", 44, 5, |f| {
            render_input(f, &state, f.area())
        });
    }

    /// 多行输入 —— 框高随行数增长（`calc_input_height`），bypassPermissions 模式边框为 red。
    #[test]
    fn snapshot_bypass_multiline() {
        let state = make_state(
            ApprovalMode::BypassPermissions,
            "first line\nsecond line\nthird",
        );
        assert_render!("chat_input_bypass_multiline", 44, 9, |f| {
            render_input(f, &state, f.area())
        });
    }

    /// `!` 前缀触发 shell 配色（magenta 边框）。
    #[test]
    fn snapshot_bash_prefix() {
        let state = make_state(ApprovalMode::Default, "!ls -la");
        assert_render!("chat_input_prefix_bash", 44, 5, |f| {
            render_input(f, &state, f.area())
        });
    }

    /// `/` 前缀触发命令配色（blue 边框）。
    ///
    /// 和 `snapshot_bash_prefix` 拆成两个测试而不是一个循环：基线缺失时断言会先失败
    /// 一次（好让人先看过内容再接受），一个测试管两份基线就得跑三轮才转绿。
    #[test]
    fn snapshot_command_prefix() {
        let state = make_state(ApprovalMode::Default, "/help");
        assert_render!("chat_input_prefix_command", 44, 5, |f| {
            render_input(f, &state, f.area())
        });
    }
}
