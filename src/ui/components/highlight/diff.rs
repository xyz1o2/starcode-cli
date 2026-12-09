/// Structured diff rendering with syntax highlighting.
///
/// Provides terminal-friendly diff visualization with:
/// - Line numbers (gutter)
/// - Syntax highlighting
/// - Add/remove/modify indicators
/// - Context lines
use super::detect_language;
use crate::ui::themes::ThemeManager;
use crate::ui::utils::render::{parse_ansi_text, truncate_spans_to_width};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

/// Diff line type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineType {
    Added,
    Removed,
    Context,
    Header,
}

/// A single line in a diff
#[derive(Debug, Clone)]
pub struct DiffLine {
    pub line_type: DiffLineType,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub content: String,
}

/// Parse a unified diff into structured lines
pub fn parse_diff(diff_text: &str) -> Vec<DiffLine> {
    let mut lines = Vec::new();
    let mut old_line = 0;
    let mut new_line = 0;

    for line in diff_text.lines() {
        if line.starts_with("@@") {
            // Parse hunk header: @@ -old_start,old_count +new_start,new_count @@
            let diff_line = DiffLine {
                line_type: DiffLineType::Header,
                old_line: None,
                new_line: None,
                content: line.to_string(),
            };
            lines.push(diff_line);

            // Extract line numbers from hunk header
            if let Some(caps) = parse_hunk_header(line) {
                old_line = caps.0;
                new_line = caps.1;
            }
        } else if line.starts_with('+') {
            lines.push(DiffLine {
                line_type: DiffLineType::Added,
                old_line: None,
                new_line: Some(new_line),
                content: line.strip_prefix('+').unwrap_or(line).to_string(),
            });
            new_line += 1;
        } else if line.starts_with('-') {
            lines.push(DiffLine {
                line_type: DiffLineType::Removed,
                old_line: Some(old_line),
                new_line: None,
                content: line.strip_prefix('-').unwrap_or(line).to_string(),
            });
            old_line += 1;
        } else if line.starts_with(' ') || line.is_empty() {
            lines.push(DiffLine {
                line_type: DiffLineType::Context,
                old_line: Some(old_line),
                new_line: Some(new_line),
                content: line.strip_prefix(' ').unwrap_or(line).to_string(),
            });
            old_line += 1;
            new_line += 1;
        }
    }

    lines
}

/// Parse hunk header to extract starting line numbers
fn parse_hunk_header(header: &str) -> Option<(usize, usize)> {
    // Format: @@ -old_start,old_count +new_start,new_count @@
    let parts: Vec<&str> = header.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let old = parts[1].strip_prefix('-')?;
    let new = parts[2].strip_prefix('+')?;
    let old_start = old.split(',').next()?.parse().ok()?;
    let new_start = new.split(',').next()?.parse().ok()?;
    Some((old_start, new_start))
}

/// Render a diff as ratatui Lines with syntax highlighting
pub fn render_diff_lines(diff_text: &str, filename: &str, width: u16) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let language = detect_language(filename);
    let mut result = Vec::new();
    let content_width = (width as usize).saturating_sub(9);

    for diff_line in parse_diff(diff_text) {
        if diff_line.line_type == DiffLineType::Header {
            let mut spans = vec![Span::styled("         ", theme.subtle_style())];
            spans.extend(
                parse_ansi_text(&diff_line.content)
                    .into_iter()
                    .map(|mut span| {
                        span.style = Style::default()
                            .fg(theme.info)
                            .add_modifier(Modifier::BOLD)
                            .patch(span.style);
                        span
                    }),
            );
            result.push(Line::from(truncate_spans_to_width(&spans, width as usize)));
            continue;
        }

        let (prefix, color, number) = match diff_line.line_type {
            DiffLineType::Added => ("+ ", theme.diff_added, diff_line.new_line),
            DiffLineType::Removed => ("- ", theme.diff_removed, diff_line.old_line),
            _ => ("  ", theme.subtle, diff_line.old_line),
        };
        let line_num = number
            .map(|n| format!("{n:>4}"))
            .unwrap_or_else(|| "    ".to_string());
        let mut spans = vec![
            Span::styled(format!("{line_num} │ "), theme.subtle_style()),
            Span::styled(
                prefix,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
        ];
        // 直接输出样式 Span，不能把应用生成的 ANSI 字符串作为可见文字。
        let external_ansi = diff_line.content.contains('\x1b');
        let mut content = if external_ansi {
            parse_ansi_text(&diff_line.content)
        } else {
            crate::utils::syntax_highlight::highlight_line(&diff_line.content, language).spans
        };
        for span in &mut content {
            if !external_ansi && span.style.fg == Some(theme.code_fg) {
                span.style = span.style.fg(color);
            }
        }
        spans.extend(truncate_spans_to_width(&content, content_width));
        result.push(Line::from(truncate_spans_to_width(&spans, width as usize)));
    }
    result
}

/// Render a simple diff without syntax highlighting (fallback)
pub fn render_diff_simple(diff_text: &str) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let diff_lines = parse_diff(diff_text);
    let mut result = Vec::new();

    for diff_line in &diff_lines {
        let (prefix, color) = match diff_line.line_type {
            DiffLineType::Header => ("  ", theme.info),
            DiffLineType::Added => ("+ ", theme.diff_added),
            DiffLineType::Removed => ("- ", theme.diff_removed),
            DiffLineType::Context => ("  ", theme.subtle),
        };

        let mut spans = vec![Span::styled(prefix, Style::default().fg(color))];
        spans.extend(
            parse_ansi_text(&diff_line.content)
                .into_iter()
                .map(|mut span| {
                    span.style = Style::default().fg(color).patch(span.style);
                    span
                }),
        );
        result.push(Line::from(spans));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::themes::Theme;
    use ratatui::style::Color;

    #[test]
    fn custom_theme_diff_outputs_styled_spans_without_literal_ansi() {
        let mut theme = Theme::default_light();
        theme.diff_added = Color::Indexed(150);
        theme.diff_removed = Color::Rgb(12, 45, 78);
        theme.info = Color::Indexed(151);
        theme.subtle = Color::Rgb(23, 56, 89);
        theme.keyword = Color::Indexed(152);
        theme.code_fg = Color::Indexed(153);
        ThemeManager::with_theme(&theme, || {
            let diff =
                "@@ -1,2 +1,2 @@\n-let old = 1;\n+let new = 2;\n context\n+\x1b[31mexternal\x1b[0m";
            for lines in [
                render_diff_lines(diff, "file.rs", 80),
                render_diff_simple(diff),
            ] {
                let spans: Vec<_> = lines.iter().flat_map(|line| &line.spans).collect();
                assert!(spans.iter().all(|span| !span.content.contains('\x1b')));
                for (text, color) in [
                    ("@@", theme.info),
                    ("+ ", theme.diff_added),
                    ("- ", theme.diff_removed),
                    ("context", theme.subtle),
                    ("external", Color::Red),
                ] {
                    assert!(spans.iter().any(|span| span.content.contains(text) && span.style.fg == Some(color)), "{text} 颜色错误: {lines:?}");
                }
            }
            let highlighted = render_diff_lines(diff, "file.rs", 80);
            assert!(highlighted
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.content == "let" && span.style.fg == Some(theme.keyword)));
            for width in [1, 8, 12, 20] {
                let lines = render_diff_lines("@@ -1 +1 @@\n+中文中文中文", "file.rs", width);
                assert!(lines.iter().all(|line| line.width() <= width as usize));
            }
        });
    }
}
