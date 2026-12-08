/// Compression visualization — shows context compression status.
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Frame,
};

/// Compression state
#[derive(Debug, Clone, Default)]
pub struct CompressionState {
    pub is_compressed: bool,
    pub original_tokens: u32,
    pub compressed_tokens: u32,
    pub compression_ratio: f64,
    pub turn_number: usize,
}

impl CompressionState {
    pub fn format_status(&self) -> String {
        if !self.is_compressed {
            return "No compression".to_string();
        }
        format!(
            "Compressed: {} → {} ({:.1}% reduction)",
            format_tokens(self.original_tokens),
            format_tokens(self.compressed_tokens),
            (1.0 - self.compression_ratio) * 100.0
        )
    }
}

fn format_tokens(n: u32) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Render compression status
pub fn render_compression_status(f: &mut Frame, state: &CompressionState, area: Rect) {
    // 取当前绘制作用域的主题，所有语义色均来自它
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();
    let lines = if state.is_compressed {
        vec![
            Line::from(vec![
                Span::styled("  Compression: ", crate::ui::themes::theme::muted_style()),
                Span::styled(
                    "Active",
                    Style::default()
                        .fg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("  Turn: ", crate::ui::themes::theme::muted_style()),
                Span::styled(
                    format!("{}", state.turn_number),
                    Style::default().fg(theme.foreground),
                ),
            ]),
            Line::from(vec![
                Span::styled("  Original: ", crate::ui::themes::theme::muted_style()),
                Span::styled(
                    format_tokens(state.original_tokens),
                    Style::default().fg(theme.error),
                ),
            ]),
            Line::from(vec![
                Span::styled("  Compressed: ", crate::ui::themes::theme::muted_style()),
                Span::styled(
                    format_tokens(state.compressed_tokens),
                    Style::default().fg(theme.success),
                ),
            ]),
            Line::from(vec![
                Span::styled("  Reduction: ", crate::ui::themes::theme::muted_style()),
                Span::styled(
                    format!("{:.1}%", (1.0 - state.compression_ratio) * 100.0),
                    Style::default().fg(theme.info),
                ),
            ]),
        ]
    } else {
        vec![Line::from(vec![
            Span::styled("  Compression: ", crate::ui::themes::theme::muted_style()),
            Span::styled("Not needed", Style::default().fg(theme.success)),
        ])]
    };

    let block = Block::default()
        .title(" Context Compression ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border));

    f.render_widget(Paragraph::new(lines).block(block), area);
}
