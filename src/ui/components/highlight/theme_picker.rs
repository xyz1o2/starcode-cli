/// Theme picker — visual theme selection with preview.
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame,
};

/// Theme definition
#[derive(Debug, Clone)]
pub struct ThemeInfo {
    pub name: String,
    pub description: String,
    pub preview_colors: Vec<(String, Color)>,
}

/// Available themes
pub fn available_themes() -> Vec<ThemeInfo> {
    crate::ui::themes::ThemeManager::new()
        .themes()
        .iter()
        .map(|theme| ThemeInfo {
            name: theme.name.clone(),
            description: match theme.name.as_str() {
                "dark" => "Default dark theme".to_string(),
                "light" => "Light theme for bright environments".to_string(),
                _ => format!("{} color scheme", theme.name),
            },
            preview_colors: vec![
                ("Background".to_string(), theme.background),
                ("Text".to_string(), theme.foreground),
                ("Accent".to_string(), theme.primary),
            ],
        })
        .collect()
}

/// Render theme picker
pub fn render_theme_picker(f: &mut Frame, themes: &[ThemeInfo], selected: usize, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(40), // Theme list
            Constraint::Percentage(60), // Preview
        ])
        .split(area);

    f.render_widget(Clear, area);

    // 外壳取当前主题；预览色板（preview_colors）保持各主题固有颜色
    let cur = crate::ui::themes::theme::ThemeManager::current_theme();

    // Theme list
    let items: Vec<ListItem> = themes
        .iter()
        .map(|theme| {
            let line = Line::from(vec![
                Span::styled(
                    theme.name.clone(),
                    Style::default()
                        .fg(cur.foreground)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" - {}", theme.description),
                    crate::ui::themes::theme::muted_style(),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .title(" Themes ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(cur.border)),
        )
        .highlight_style(
            Style::default()
                .bg(cur.selection_bg)
                .fg(cur.foreground)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut state = ListState::default();
    state.select(Some(selected));
    f.render_stateful_widget(list, chunks[0], &mut state);

    // Preview
    let theme = &themes[selected];
    let preview_lines: Vec<Line> = theme
        .preview_colors
        .iter()
        .map(|(name, color)| {
            Line::from(vec![
                Span::styled(
                    format!("  {:<12}", name),
                    crate::ui::themes::theme::muted_style(),
                ),
                Span::styled("████████", Style::default().fg(*color)),
            ])
        })
        .collect();

    let preview = Paragraph::new(preview_lines).block(
        Block::default()
            .title(format!(" Preview: {} ", theme.name))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(cur.border)),
    );
    f.render_widget(preview, chunks[1]);
}
