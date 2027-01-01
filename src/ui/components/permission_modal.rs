//! 顶层工具审批模态。
//!
//! 审批仍然是「等待用户回答的 `ToolConfirmation`」，但展示位置从聊天流
//! 提升到居中覆盖层：命令/文件/diff 与选项保持原卡片渲染，外层由共享
//! `modal_shell` 提供圆角边框、清晰标题和固定键位提示。这样审批与聊天
//! 上下文在视觉上完全分层，也避免长命令把聊天行距撑散。

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame,
};

use crate::{
    core::i18n,
    types::{ConfirmationDetails, ConfirmationType, RiskLevel, ToolConfirmation},
    ui::{
        components::{
            common::modal_shell::{self, ModalSpec},
            confirmation_dialog::{build_ask_user_question_card, build_confirmation_card_block},
            tool_render::confirmation_card_wrap_width,
        },
        state::ChatState,
        themes::Theme,
    },
};

const MAX_MODAL_WIDTH: u16 = 94;

pub fn render_permission_modal(f: &mut Frame<'_>, area: Rect, state: &ChatState) {
    let Some(idx) = state.pending_confirmation_entry_idx else {
        return;
    };
    let Some(confirmation) = state
        .chat_history
        .get(idx)
        .and_then(|entry| entry.confirmation.as_ref())
    else {
        return;
    };
    // 已裁决的请求不该再占住屏幕；正常路径会同时清掉模态，这里是防御性兜底。
    if confirmation.outcome.is_some() {
        return;
    }

    let is_ask = matches!(
        confirmation.operation_type,
        ConfirmationType::AskUserQuestion
    );
    let theme = state.theme_manager.current();

    // 模态宽度只受终端限制，不再跟随聊天区的滚动条列宽；内容仍沿用确认卡的
    // wrap 规则，保证 shell 内不会出现半截英文单词或越界 CJK。
    let width = area.width.saturating_sub(4).clamp(24, MAX_MODAL_WIDTH);
    let wrap_width = confirmation_card_wrap_width(width.saturating_sub(2));

    let mut card_lines = if is_ask {
        build_ask_user_question_card(
            confirmation,
            wrap_width,
            state.pending_confirmation_choice,
            &state.pending_question_selections,
            &state.pending_other_input,
            state.pending_question_index,
            &state.pending_question_answers,
            theme,
        )
    } else {
        build_confirmation_card_block(
            confirmation,
            wrap_width,
            state.pending_confirmation_choice,
            state.show_permission_explanation,
            state.show_permission_debug,
            state.confirmation_feedback_mode,
            &state.pending_confirmation_feedback,
            theme,
        )
    };
    if card_lines.is_empty() {
        return;
    }
    // 卡片自带一行帮助；模态底部已有统一键位条，去掉重复提示。
    if card_lines.last().is_some_and(|line| {
        line_text(line).contains("select") || line_text(line).contains("feedback")
    }) {
        card_lines.pop();
    }

    let mut lines = Vec::with_capacity(card_lines.len() + 1);
    lines.push(Line::from(""));
    lines.extend(card_lines);

    // body 行 + 1 行 footer + 上下边框。
    let height = (lines.len() as u16 + 3)
        .min(area.height.saturating_sub(2))
        .max(5);
    let review = is_ask
        && state
            .pending_confirmation_entry_idx
            .and_then(|entry_idx| state.chat_history.get(entry_idx))
            .and_then(|entry| entry.confirmation.as_ref())
            .and_then(|confirmation| match &confirmation.details {
                ConfirmationDetails::AskUserQuestion { questions } => Some(questions.len()),
                _ => None,
            })
            .is_some_and(|count| state.pending_question_index >= count);
    let title = if is_ask {
        if review {
            i18n::t1("ui.question.review_title")
        } else {
            i18n::t1("ui.question.title")
        }
    } else {
        i18n::t1("ui.confirm.permission_request")
    };
    let spec = ModalSpec {
        percent_x: 70,
        percent_y: 60,
        title,
        accent: modal_accent(confirmation, theme),
        size: Some((width, height)),
    };

    let inner = modal_shell::modal_shell(f, area, &spec);
    let (body, footer) = modal_shell::with_footer(inner);
    let max_scroll = lines.len().saturating_sub(body.height as usize);
    let scroll = state
        .pending_question_scroll
        .min(max_scroll)
        .min(u16::MAX as usize) as u16;
    f.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false }),
        body,
    );
    // 一次性确认（敏感文件门闸命中）只有「允许一次 / 拒绝」两项，输入处理也只接受 1、2；
    // 底部提示必须跟着收窄，否则用户会去按 3、4 却毫无反应。来源是确认卡上的
    // `presentation.one_shot_only`，与输入侧 `pending_confirmation_is_one_shot` 同一事实。
    let one_shot = !is_ask && confirmation.presentation.one_shot_only;
    f.render_widget(footer_line(theme, is_ask, review, one_shot), footer);
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
}

/// 边框取风险色：高风险一眼可见，低风险保持主题强调色，不让普通审批也像告警。
fn modal_accent(confirmation: &ToolConfirmation, theme: &Theme) -> Color {
    match &confirmation.details {
        ConfirmationDetails::ShellCommand { estimated_risk, .. } => match estimated_risk {
            RiskLevel::High | RiskLevel::Critical => theme.error,
            RiskLevel::Medium => theme.warning,
            RiskLevel::Safe | RiskLevel::Low => theme.primary,
        },
        _ if confirmation.is_dangerous => theme.warning,
        _ => theme.primary,
    }
}

/// 底部键位条。`one_shot` 为真（且不是提问类）时第一项写 `↑↓/1-2 select`，
/// 因为一次性确认只渲染两个选项，其余键位（Enter / Tab / Ctrl+E / Esc）行为不变。
fn footer_line(theme: &Theme, is_ask: bool, review: bool, one_shot: bool) -> Line<'static> {
    let hints: &[(&str, &str)] = if review {
        &[
            ("Enter", "send"),
            ("Tab", "review questions"),
            ("Esc", "cancel"),
        ]
    } else if is_ask {
        &[
            ("↑↓/1-9", "select"),
            ("Space", "toggle"),
            ("Enter", "next/send"),
            ("Tab", "next question"),
            ("Esc", "cancel"),
        ]
    } else {
        let select_key = if one_shot { "↑↓/1-2" } else { "↑↓/1-4" };
        &[
            (select_key, "select"),
            ("Enter", "decide"),
            ("Tab", "feedback"),
            ("Ctrl+E", "details"),
            ("Esc", "deny"),
        ]
    };

    let mut spans = vec![Span::raw(" ")];
    for (i, (key, label)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ·  ", Style::default().fg(theme.subtle)));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default()
                .fg(theme.primary)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {}", label),
            Style::default().fg(theme.subtle),
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        types::{ChatEntry, ChatEntryType},
        ui::components::tool_render::render_tool_entry_blocks,
    };
    use ratatui::{backend::TestBackend, Terminal};

    fn shell_confirmation() -> ToolConfirmation {
        ToolConfirmation {
            tool_name: "Bash".into(),
            operation_type: ConfirmationType::ShellCommand,
            details: ConfirmationDetails::ShellCommand {
                command: "go test ./server ./db ./agent ./config -count=1".into(),
                working_dir: ".".into(),
                estimated_risk: RiskLevel::Low,
                diff_preview: None,
            },
            is_dangerous: false,
            outcome: None,
            outcome_state: Default::default(),
            reason: None,
            presentation: Default::default(),
        }
    }

    fn state_with_confirmation(confirmation: ToolConfirmation) -> ChatState {
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state.chat_history.push(
            ChatEntry::new(ChatEntryType::ToolConfirmation, String::new())
                .with_confirmation(confirmation),
        );
        state.pending_confirmation_entry_idx = Some(0);
        state.pending_confirmation_choice = 1;
        state
    }

    /// 渲染弹窗并把整屏缓冲拼成文本，便于断言底部键位条。
    fn render_modal_text(state: &ChatState) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|f| render_permission_modal(f, f.area(), state))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..20)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_command_options_and_key_hints_in_centered_modal() {
        let mut state = state_with_confirmation(shell_confirmation());
        state.ensure_permission_modal();
        assert!(state
            .modal_stack
            .iter()
            .any(|m| matches!(m, crate::ui::state::modal::Modal::PermissionConfirm)));

        let text = render_modal_text(&state);

        assert!(text.contains("Run command"), "{text}");
        assert!(text.contains("go test ./server"), "{text}");
        assert!(text.contains("Allow once"), "{text}");
        assert!(text.contains("Ctrl+E"), "{text}");
    }

    /// 一次性确认只有两个选项，底部键位条必须写 `↑↓/1-2 select`，
    /// 不能再提示 `1-4`；其余键位提示保持不变。
    #[test]
    fn one_shot_permission_modal_footer_offers_only_1_2() {
        let mut confirmation = shell_confirmation();
        confirmation.presentation.one_shot_only = true;
        let mut state = state_with_confirmation(confirmation);
        state.ensure_permission_modal();

        let text = render_modal_text(&state);

        assert!(text.contains("↑↓/1-2 select"), "{text}");
        assert!(!text.contains("1-4"), "一次性确认不应提示 1-4：{text}");
        assert!(text.contains("Enter decide"), "{text}");
        assert!(text.contains("Tab feedback"), "{text}");
        assert!(text.contains("Ctrl+E details"), "{text}");
        assert!(text.contains("Esc deny"), "{text}");
    }

    /// 普通确认仍显示四项的 `↑↓/1-4 select`，不应被一次性逻辑收窄。
    #[test]
    fn normal_permission_modal_footer_keeps_1_4() {
        let mut state = state_with_confirmation(shell_confirmation());
        state.ensure_permission_modal();

        let text = render_modal_text(&state);

        assert!(text.contains("↑↓/1-4 select"), "{text}");
        assert!(!text.contains("1-2"), "普通确认不应提示 1-2：{text}");
    }

    #[test]
    fn active_inline_card_is_hidden_while_modal_is_open() {
        let mut state = state_with_confirmation(shell_confirmation());
        let entry = state.chat_history[0].clone();
        let inline = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
        assert!(!inline.is_empty());

        state.ensure_permission_modal();
        let hidden = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
        assert!(hidden.is_empty());
    }

    #[test]
    fn clearing_confirmation_closes_the_permission_modal() {
        let mut state = state_with_confirmation(shell_confirmation());
        state.ensure_permission_modal();
        state.clear_pending_confirmation();
        assert!(!state
            .modal_stack
            .iter()
            .any(|m| matches!(m, crate::ui::state::modal::Modal::PermissionConfirm)));
    }
}
