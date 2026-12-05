/// Provider 模型多选页：固定搜索与操作提示，仅绘制当前可见页。
///
/// 不在绘制中发网络请求或更改选择；只记录列表高度，供翻页键使用。
use crate::core::i18n;
use crate::ui::state::ChatState;
use crate::ui::utils::render::truncate_to_display_width;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarState, Wrap},
    Frame,
};

pub(super) fn render(f: &mut Frame, area: Rect, state: &mut ChatState) {
    let theme = state.theme_manager.current();
    let block = Block::default()
        .title(i18n::t1("provider.models.title"))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.primary));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(2),
        Constraint::Length(if inner.width < 70 { 4 } else { 2 }),
    ])
    .split(inner);
    let selected = state.provider_form.selected_models();
    let picker = &mut state.provider_form.model_picker;
    let indices = picker.visible_indices();
    // 暴露每页区间，模型再多也能明确当前所在位置。
    let page_height = chunks[3].height.max(1) as usize;
    let cursor = picker.cursor.min(indices.len().saturating_sub(1));
    let start = (cursor / page_height) * page_height;
    let order = if picker.sort_by_name {
        i18n::t1("provider.models.order_name")
    } else {
        i18n::t1("provider.models.order_upstream")
    };
    let summary = i18n::t1("provider.models.counts")
        .replace("{selected}", &selected.len().to_string())
        .replace("{visible}", &indices.len().to_string())
        .replace("{total}", &picker.models.len().to_string())
        .replace("{order}", &order);
    let summary = format!(
        "{} · {}–{}",
        summary,
        if indices.is_empty() { 0 } else { start + 1 },
        (start + page_height).min(indices.len())
    );
    f.render_widget(Paragraph::new(summary), chunks[0]);
    let query = if picker.query.is_empty() {
        i18n::t1("provider.models.search_hint")
    } else {
        picker.query.clone()
    };
    // 搜索字符串保留尾部，输入很长时仍能看到刚输入的字符。
    let width = chunks[1].width.saturating_sub(2) as usize;
    let reversed: String = query.chars().rev().collect();
    let visible_query: String = truncate_to_display_width(&reversed, width)
        .chars()
        .rev()
        .collect();
    f.render_widget(
        Paragraph::new(visible_query).block(
            Block::default()
                .title(i18n::t1("provider.models.search"))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.primary)),
        ),
        chunks[1],
    );
    let status = if picker.pending.is_some() {
        i18n::t1("provider.models.loading")
    } else if let Some(error) = &picker.error {
        error.clone()
    } else {
        i18n::t1("provider.models.selection_hint")
    };
    f.render_widget(
        Paragraph::new(status).style(Style::default().fg(if picker.error.is_some() {
            theme.error
        } else {
            theme.subtle
        })),
        chunks[2],
    );
    let list_area = chunks[3];
    let height = page_height;
    picker.page_size = height;
    picker.list_area = Some(list_area);
    let selected_set: std::collections::HashSet<_> = selected.iter().collect();
    let lines: Vec<Line> = indices
        .iter()
        .enumerate()
        .skip(start)
        .take(height)
        .map(|(row, &index)| {
            let model = &picker.models[index];
            let checked = selected_set.contains(model);
            let marker = if checked { "[x] " } else { "[ ] " };
            let text = truncate_to_display_width(model, list_area.width.saturating_sub(7) as usize);
            let style = if row == cursor {
                Style::default()
                    .fg(theme.foreground)
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(if checked {
                    theme.success
                } else {
                    theme.foreground
                })
            };
            Line::from(vec![
                Span::raw(if row == cursor { "▸ " } else { "  " }),
                Span::raw(marker),
                Span::raw(text),
            ])
            .style(style)
        })
        .collect();
    if indices.is_empty() {
        f.render_widget(
            Paragraph::new(i18n::t1("provider.models.empty")).style(theme.subtle_style()),
            list_area,
        );
    } else {
        f.render_widget(Paragraph::new(lines), list_area);
        let mut scrollbar = ScrollbarState::new(indices.len())
            .position(cursor)
            .viewport_content_length(height);
        f.render_stateful_widget(Scrollbar::default(), list_area, &mut scrollbar);
    }
    if let Some(&index) = indices.get(cursor) {
        // 长 ID 在底部换行显示，不挤占列表行，也不按字节切割 Unicode。
        f.render_widget(
            Paragraph::new(picker.models[index].as_str())
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(theme.primary)),
            chunks[4],
        );
    }
    f.render_widget(
        Paragraph::new(i18n::t1("provider.models.keys"))
            .wrap(Wrap { trim: false })
            .style(theme.subtle_style()),
        chunks[5],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_support::{assert_render, capture};

    fn fixture() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.enter_input_modal();
        state.input_context = Some(crate::ui::state::palette::InputContext::ProviderForm);
        state.provider_form.model_picker.open = true;
        state.provider_form.model_picker.loaded = true;
        state.provider_form.model_picker.models =
            (0..1000).map(|i| format!("vendor/model-{i:04}")).collect();
        state.provider_form.toggle_model("vendor/model-0500");
        state.provider_form.model_picker.cursor = 500;
        state
    }

    #[test]
    fn provider_model_picker_thousand_models_snapshot() {
        let mut state = fixture();
        assert_render!("provider_model_picker_thousand", 80, 24, |f| {
            render(f, f.area(), &mut state);
        });
    }

    #[test]
    fn provider_model_picker_small_terminal_snapshot() {
        let mut state = fixture();
        state.provider_form.model_picker.query = "050".into();
        state.provider_form.model_picker.cursor = 0;
        assert_render!("provider_model_picker_small", 48, 18, |f| {
            render(f, f.area(), &mut state);
        });
    }

    #[test]
    fn provider_model_picker_renders_only_current_page_and_does_not_mutate_selection() {
        let mut state = fixture();
        let selected = state.provider_form.model().to_string();
        let before_cursor = state.provider_form.model_picker.cursor;
        let rendered = capture(80, 24, |f| render(f, f.area(), &mut state));
        assert!(rendered.contains("[x] vendor/model-0500"));
        assert!(!rendered.contains("model-0000"));
        assert!(!rendered.contains("model-0999"));
        assert!(state.provider_form.model_picker.page_size < 24);
        assert_eq!(state.provider_form.model(), selected);
        assert_eq!(state.provider_form.model_picker.cursor, before_cursor);
        for (width, height) in [(1, 1), (20, 8), (40, 16)] {
            capture(width, height, |f| render(f, f.area(), &mut state));
        }
    }
}
