use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};

/// 对话框配置
pub struct DialogConfig {
    pub title: String,
    pub width: u16,
    pub height: u16,
    pub border_color: Color,
    pub title_color: Color,
    pub show_close_hint: bool,
}

impl Default for DialogConfig {
    fn default() -> Self {
        Self {
            title: String::new(),
            width: 60,
            height: 20,
            // 默认边框/标题色取当前主题（border / primary）。
            border_color: crate::ui::themes::theme::ThemeManager::current_theme().border,
            title_color: crate::ui::themes::theme::ThemeManager::current_theme().primary,
            show_close_hint: true,
        }
    }
}

/// 渲染对话框
pub fn render_dialog(
    f: &mut Frame,
    config: &DialogConfig,
    content: Vec<Line<'static>>,
    area: Rect,
) {
    // 计算居中位置
    let x = area.x + (area.width.saturating_sub(config.width)) / 2;
    let y = area.y + (area.height.saturating_sub(config.height)) / 2;

    let popup_area = Rect {
        x,
        y,
        width: config.width,
        height: config.height,
    };

    // 清除背景
    f.render_widget(Clear, popup_area);

    // 构建标题
    let mut title = config.title.clone();
    if config.show_close_hint {
        title.push_str(" (ESC to close)");
    }

    // 构建块
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            title,
            Style::default()
                .fg(config.title_color)
                .add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(config.border_color));

    // 渲染内容
    let paragraph = Paragraph::new(content)
        .block(block)
        .wrap(Wrap { trim: false });

    f.render_widget(paragraph, popup_area);
}

/// 渲染确认对话框
pub fn render_confirmation_dialog(
    f: &mut Frame,
    title: &str,
    message: &str,
    options: &[(&str, &str)], // (key, label)
    selected: usize,
    area: Rect,
) {
    let mut content = Vec::new();
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();

    // 消息
    content.push(Line::from(""));
    content.push(Line::from(Span::styled(
        message.to_string(),
        Style::default().fg(theme.foreground),
    )));
    content.push(Line::from(""));

    // 选项
    for (i, (key, label)) in options.iter().enumerate() {
        let is_selected = i == selected;
        let style = if is_selected {
            Style::default()
                .fg(theme.foreground)
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            theme.subtle_style()
        };

        content.push(Line::from(vec![
            Span::styled(
                if is_selected { "" } else { "  " },
                Style::default().fg(theme.primary),
            ),
            Span::styled(format!("{}. ", key), style),
            Span::styled(label.to_string(), style),
        ]));
    }

    // 提示
    content.push(Line::from(""));
    content.push(Line::from(Span::styled(
        "Press number to select, ESC to cancel",
        crate::ui::themes::theme::muted_style(),
    )));

    let config = DialogConfig {
        title: title.to_string(),
        width: 50,
        height: (content.len() as u16) + 2,
        border_color: theme.border,
        title_color: theme.primary,
        show_close_hint: false,
    };

    render_dialog(f, &config, content, area);
}

/// 渲染输入对话框
pub fn render_input_dialog(
    f: &mut Frame,
    title: &str,
    prompt: &str,
    input: &str,
    _cursor_pos: usize,
    area: Rect,
) {
    let mut content = Vec::new();
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();

    // 提示
    content.push(Line::from(""));
    content.push(Line::from(Span::styled(
        prompt.to_string(),
        Style::default().fg(theme.foreground),
    )));
    content.push(Line::from(""));

    // 输入框：提示符用 primary，输入文本与光标用 input_fg
    let input_line = Line::from(vec![
        Span::styled("> ", Style::default().fg(theme.primary)),
        Span::styled(input.to_string(), Style::default().fg(theme.input_fg)),
        Span::styled("▌", Style::default().fg(theme.input_fg)),
    ]);
    content.push(input_line);

    // 提示
    content.push(Line::from(""));
    content.push(Line::from(Span::styled(
        "Press Enter to confirm, ESC to cancel",
        crate::ui::themes::theme::muted_style(),
    )));

    let config = DialogConfig {
        title: title.to_string(),
        width: 60,
        height: 8,
        border_color: theme.input_border,
        title_color: theme.primary,
        show_close_hint: false,
    };

    render_dialog(f, &config, content, area);
}
