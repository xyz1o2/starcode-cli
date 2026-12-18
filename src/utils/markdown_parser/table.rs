//! Markdown 表格列宽规划、单元格清理与 Ratatui 行渲染。
//!
//! 解析器负责收集表格事件和管理解析状态；本模块只把收集到的行按宽度及对齐
//! 信息转换成 styled lines。共享的 `truncate_to_width` 仍由父模块提供。

use super::{truncate_to_width, Alignment};
use crate::ui::themes::ThemeManager;
use crate::ui::utils::render::display_width;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// 把各列的自然宽度压进 `max_width`，**保证**渲染后的总宽不超限
/// —— 前提是 `max_width` 至少放得下 chrome，见下。
///
/// 表格一行的总宽 = 列内容宽度之和 + `col_count + 1` 条竖线 + 每格 2 列内边距。
/// 后两项合称 chrome，不可压缩：`n` 列至少要 `3n + 1` 列终端宽。`max_width` 连
/// chrome 都放不下时（19 列的终端里放 6 列的表），把每列压到 0 宽也仍然溢出，
/// 这种表在任何排布下都不可读，不再特殊处理。
///
/// 旧实现按比例缩放后给每列再套一个 `.max(3)` 下限，触到下限的列会把总宽顶回
/// 超限 —— 窄终端下 6 列小表能算出 37 列宽（限 24 列）。溢出的行会被右边界
/// 直接截断，整张表当场散架。
///
/// 这里改成"先按比例分配，再按整列增减把和调到恰好等于可用宽度"，
/// 极窄场景下宁可让靠后的列退化为 0 宽，也不允许溢出。
fn fit_column_widths(natural: &[usize], max_width: Option<usize>) -> Vec<usize> {
    let n = natural.len();
    if n == 0 {
        return Vec::new();
    }
    let chrome = (n + 1) + n * 2; // 竖线 + 内边距，不可压缩
    let natural_sum: usize = natural.iter().sum();

    let Some(max_w) = max_width else {
        return natural.to_vec();
    };
    if chrome + natural_sum <= max_w {
        return natural.to_vec();
    }

    let available = max_w.saturating_sub(chrome);
    // 连每列 1 列都排不下：靠前的列各留 1 列，其余退化为 0 宽
    if available < n {
        return (0..n).map(|i| usize::from(i < available)).collect();
    }

    // natural_sum 为 0 的情况已被上面两个提前返回覆盖（全 0 列必然走
    // `chrome + 0 <= max_w` 或 `available < n`），这里的 max(1) 只是不留除零口子
    let denom = natural_sum.max(1);
    let mut out: Vec<usize> = natural
        .iter()
        .map(|&w| (w * available / denom).max(1))
        .collect();

    // 取整误差与下限抬升都会让和偏离 available —— 从最宽的列扣、给最宽的列补，
    // 直到严格相等（此处 available >= n，所以扣减不会把任何列压到 0）
    let mut sum: usize = out.iter().sum();
    while sum > available {
        let i = max_index(&out);
        if out[i] <= 1 {
            break;
        }
        out[i] -= 1;
        sum -= 1;
    }
    while sum < available {
        let i = max_index(&out);
        out[i] += 1;
        sum += 1;
    }
    out
}

/// 最宽列的下标（并列取第一个，保证结果稳定）
fn max_index(widths: &[usize]) -> usize {
    let mut best = 0usize;
    for (i, &w) in widths.iter().enumerate() {
        if w > widths[best] {
            best = i;
        }
    }
    best
}

/// 去掉工具输出里常见的 ANSI 转义序列和控制字符，避免它们被算进列宽。
/// 终端把转义序列解释为颜色指令（零可见宽度），若参与 display_width 计算，
/// 列宽会虚高、padding 变少，实际渲染时右边框就会冲出可用宽度。
fn sanitize_table_cell(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.as_bytes().contains(&0x1b) && !s.chars().any(|c| c.is_control()) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI/OSC: ESC '[' 或 ESC ']' 后跟参数，以 '@'..='~' 结束
            if matches!(chars.peek(), Some('[') | Some(']')) {
                chars.next();
                while let Some(&ch) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            continue;
        }
        // 换行/制表由上层处理，其余控制字符直接丢弃
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    std::borrow::Cow::Owned(out)
}

/// Render a collected table into lines with box-drawing borders.
/// Handles terminal width constraints by truncating cells if needed.
pub(super) fn render_table(
    lines: &mut Vec<Line<'static>>,
    rows: &[Vec<String>],
    alignments: &[pulldown_cmark::Alignment],
    max_width: Option<usize>,
) {
    let theme = ThemeManager::current_theme();
    if rows.is_empty() {
        return;
    }

    let col_count = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if col_count == 0 {
        return;
    }

    // 工具结果（Bash/Grep 等）常带 ANSI 颜色码；先清理再算列宽，否则边框会错位。
    let cleaned: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| sanitize_table_cell(cell).into_owned())
                .collect()
        })
        .collect();
    let rows = cleaned.as_slice();

    // 连表格边框都放不下时，画框只会把内容挤到 0 宽再被右边界切断。
    // 降级为朴素的 `a | b` 行并按可用宽度折行，至少保证表格文字不丢。
    if let Some(max_w) = max_width {
        let chrome = (col_count + 1) + col_count * 2;
        if max_w < chrome {
            for row in rows {
                let compact = row.join(" | ");
                for line in crate::ui::utils::render::wrap_text_to_width(&compact, max_w) {
                    lines.push(Line::from(Span::styled(
                        line,
                        Style::default().fg(theme.foreground),
                    )));
                }
            }
            return;
        }
    }

    let mut col_widths = vec![0usize; col_count];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < col_count {
                col_widths[i] = col_widths[i].max(display_width(cell.as_str()));
            }
        }
    }
    // Minimum width of 3 per column
    for w in col_widths.iter_mut() {
        *w = (*w).max(3);
    }

    let adjusted_widths = fit_column_widths(&col_widths, max_width);

    let header_style = Style::default()
        .fg(theme.primary)
        .add_modifier(Modifier::BOLD);
    let body_style = Style::default().fg(theme.foreground);
    let border_style = Style::default().fg(theme.border);

    // Convert pulldown_cmark Alignment to local Alignment for padding logic
    let col_alignments: Vec<Alignment> = alignments
        .iter()
        .map(|a| match a {
            pulldown_cmark::Alignment::None | pulldown_cmark::Alignment::Left => Alignment::Left,
            pulldown_cmark::Alignment::Center => Alignment::Center,
            pulldown_cmark::Alignment::Right => Alignment::Right,
        })
        .collect();

    for (row_idx, row) in rows.iter().enumerate() {
        let is_header = row_idx == 0;
        let cell_style = if is_header { header_style } else { body_style };

        // Top border for first row
        if row_idx == 0 {
            let mut border_spans = Vec::new();
            border_spans.push(Span::styled("┌", border_style));
            for (ci, w) in adjusted_widths.iter().enumerate() {
                border_spans.push(Span::styled("─".repeat(w + 2), border_style));
                if ci < col_count - 1 {
                    border_spans.push(Span::styled("┬", border_style));
                }
            }
            border_spans.push(Span::styled("┐", border_style));
            lines.push(Line::from(border_spans));
        }

        // Row content — 单元格按列宽折行，右边框严格对齐
        // WRAP_MARKER
        let mut cell_lines: Vec<Vec<String>> = Vec::with_capacity(col_count);
        for ci in 0..col_count {
            let cell = row.get(ci).map(|s| s.as_str()).unwrap_or("");
            let target_width = adjusted_widths.get(ci).copied().unwrap_or(3);
            let wrapped = crate::ui::utils::render::wrap_text_to_width(cell, target_width)
                .into_iter()
                .map(|line| truncate_to_width(&line, target_width))
                .collect::<Vec<_>>();
            cell_lines.push(if wrapped.is_empty() {
                vec![String::new()]
            } else {
                wrapped
            });
        }
        let row_height = cell_lines.iter().map(Vec::len).max().unwrap_or(1);

        for line_idx in 0..row_height {
            let mut spans: Vec<Span<'static>> = Vec::new();
            spans.push(Span::styled("│", border_style));
            for ci in 0..col_count {
                let target_width = adjusted_widths.get(ci).copied().unwrap_or(3);
                let display_cell = cell_lines[ci]
                    .get(line_idx)
                    .map(String::as_str)
                    .unwrap_or("");
                let cell_w = display_width(display_cell);

                let pad = target_width.saturating_sub(cell_w);
                let alignment = col_alignments.get(ci).unwrap_or(&Alignment::Left);
                let padded = match alignment {
                    Alignment::Left => format!("{}{}", display_cell, " ".repeat(pad)),
                    Alignment::Center => {
                        let left_pad = pad / 2;
                        let right_pad = pad - left_pad;
                        format!(
                            "{}{}{}",
                            " ".repeat(left_pad),
                            display_cell,
                            " ".repeat(right_pad)
                        )
                    }
                    Alignment::Right => format!("{}{}", " ".repeat(pad), display_cell),
                };
                spans.push(Span::styled(format!(" {} ", padded), cell_style));
                spans.push(Span::styled("│", border_style));
            }
            lines.push(Line::from(spans));
        }

        // Header-body separator
        if is_header && rows.len() > 1 {
            let mut sep_spans = Vec::new();
            sep_spans.push(Span::styled("├", border_style));
            for (ci, w) in adjusted_widths.iter().enumerate() {
                sep_spans.push(Span::styled("─".repeat(w + 2), border_style));
                if ci < col_count - 1 {
                    sep_spans.push(Span::styled("┼", border_style));
                }
            }
            sep_spans.push(Span::styled("┤", border_style));
            lines.push(Line::from(sep_spans));
        }

        // Data row separator — every data row (except the last) gets a
        // horizontal line, so multi-row tables read as distinct cells
        // instead of one continuous column of text. Multi-line cells
        // share one separator after their final physical line.
        if !is_header && row_idx + 1 < rows.len() {
            let mut sep_spans = Vec::new();
            sep_spans.push(Span::styled("├", border_style));
            for (ci, w) in adjusted_widths.iter().enumerate() {
                sep_spans.push(Span::styled("─".repeat(w + 2), border_style));
                if ci < col_count - 1 {
                    sep_spans.push(Span::styled("┼", border_style));
                }
            }
            sep_spans.push(Span::styled("┤", border_style));
            lines.push(Line::from(sep_spans));
        }
    }

    // Bottom border
    let mut bottom_spans = Vec::new();
    bottom_spans.push(Span::styled("└", border_style));
    for (ci, w) in adjusted_widths.iter().enumerate() {
        bottom_spans.push(Span::styled("─".repeat(w + 2), border_style));
        if ci < col_count - 1 {
            bottom_spans.push(Span::styled("┴", border_style));
        }
    }
    bottom_spans.push(Span::styled("┘", border_style));
    lines.push(Line::from(bottom_spans));
}
