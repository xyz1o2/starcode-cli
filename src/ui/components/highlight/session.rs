//! 会话列表与预览组件（**当前未接线**：全仓没有任何调用点渲染 `render_session_list`）。
//!
//! 保留供后续会话管理面板接入；已知风险点见文件末尾 `truncate`：按字节
//! `&s[..max - 3]` 截断，接上前需改成按显示宽度截断。本文件只补注释，不改逻辑。
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame,
};

/// Session entry with metadata
#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub message_count: usize,
    pub preview: String,
}

/// Render session list with preview
pub fn render_session_list(f: &mut Frame, sessions: &[SessionEntry], selected: usize, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(40), // Session list
            Constraint::Percentage(60), // Preview
        ])
        .split(area);

    f.render_widget(Clear, area);

    // 取当前绘制作用域的主题，所有语义色均来自它
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();

    // Session list
    let items: Vec<ListItem> = sessions
        .iter()
        .map(|s| {
            let line = Line::from(vec![
                Span::styled(
                    format!("{:<20}", truncate(&s.title, 20)),
                    Style::default().fg(theme.foreground),
                ),
                Span::styled(
                    format!(" {} msgs", s.message_count),
                    crate::ui::themes::theme::muted_style(),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .title(" Sessions ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border)),
        )
        .highlight_style(
            Style::default()
                .bg(theme.selection_bg)
                .fg(theme.foreground)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut state = ListState::default();
    state.select(Some(selected));
    f.render_stateful_widget(list, chunks[0], &mut state);

    // Preview
    let preview_text = sessions
        .get(selected)
        .map(|s| s.preview.as_str())
        .unwrap_or("Select a session to preview");
    let preview = Paragraph::new(preview_text)
        .block(
            Block::default()
                .title(" Preview ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border)),
        )
        .style(crate::ui::themes::theme::muted_style())
        .wrap(ratatui::widgets::Wrap { trim: true });
    f.render_widget(preview, chunks[1]);
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max - 3])
    }
}
