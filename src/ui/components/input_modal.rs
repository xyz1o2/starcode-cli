use crate::ui::state::ChatState;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::Style,
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

pub fn render_input_modal(f: &mut Frame, area: Rect, state: &ChatState) {
    // 「开没开」由模态栈表达，调用方已保证它在栈顶；这里不再有平行的 flag 门控。
    if !state.is_input_modal_open() {
        return;
    }

    let theme = state.theme_manager.current();
    let _scope = crate::ui::themes::ThemeManager::enter_theme(theme);
    let area = centered_rect(60, 30, area);

    let block = Block::default()
        .title(format!(" {} ", state.input_modal_title))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::default().fg(theme.foreground).bg(theme.background))
        .border_style(Style::default().fg(theme.input_border));

    f.render_widget(Clear, area);
    f.render_widget(block.clone(), area);

    let inner_area = block.inner(area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Prompt
            Constraint::Length(3), // Input box
        ])
        .split(inner_area);

    let prompt = Paragraph::new(state.input_modal_prompt.as_str()).style(theme.subtle_style());
    f.render_widget(prompt, chunks[0]);

    // 只刷新绘制副本，主题切换即时生效且不在渲染中修改输入状态。
    let mut textarea = state.modal_textarea.clone();
    textarea.set_block(crate::ui::state::modal::modal_textarea_block(theme));
    textarea.set_style(Style::default().fg(theme.input_fg).bg(theme.input_bg));
    textarea.set_cursor_style(Style::default().fg(theme.input_bg).bg(theme.input_fg));
    textarea.set_selection_style(Style::default().fg(theme.foreground).bg(theme.selection_bg));
    f.render_widget(&textarea, chunks[1]);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}
