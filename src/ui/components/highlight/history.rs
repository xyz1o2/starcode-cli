/// History search — fuzzy search through conversation history.
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

/// History entry
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub index: usize,
    pub role: String,
    pub content: String,
    pub timestamp: String,
}

/// History search state
#[derive(Debug)]
pub struct HistorySearchState {
    pub query: String,
    pub results: Vec<HistoryEntry>,
    pub selected_index: usize,
}

impl Default for HistorySearchState {
    fn default() -> Self {
        Self::new()
    }
}

impl HistorySearchState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            results: Vec::new(),
            selected_index: 0,
        }
    }

    pub fn move_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected_index < self.results.len().saturating_sub(1) {
            self.selected_index += 1;
        }
    }
}

/// Search history with fuzzy matching
pub fn search_history(history: &[(String, String)], query: &str) -> Vec<HistoryEntry> {
    if query.is_empty() {
        return history
            .iter()
            .enumerate()
            .map(|(i, (role, content))| HistoryEntry {
                index: i,
                role: role.clone(),
                content: truncate(content, 100),
                timestamp: String::new(),
            })
            .collect();
    }

    let query_lower = query.to_lowercase();
    history
        .iter()
        .enumerate()
        .filter(|(_, (_, content))| content.to_lowercase().contains(&query_lower))
        .map(|(i, (role, content))| HistoryEntry {
            index: i,
            role: role.clone(),
            content: truncate(content, 100),
            timestamp: String::new(),
        })
        .collect()
}

/// Render history search dialog
///
/// 对标 CCB HistorySearchDialog: 响应式布局 —
/// columns >= 100 时预览在右侧，否则在底部。
pub fn render_history_search(f: &mut Frame, state: &HistorySearchState, area: Rect) {
    use super::fuzzy_picker;

    f.render_widget(Clear, area);

    // 取当前绘制作用域的主题，所有语义色均来自它
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();

    // Pane 分割线（对标 CCB Pane Divider）
    fuzzy_picker::render_pane_divider(f, area, theme.border);

    // 计算布局（对标 CCB FuzzyPicker 布局）
    let (areas, _preview_pos, _content_area) = fuzzy_picker::compute_layout(area, 100, 6);

    // Search input（对标 CCB SearchBox）
    fuzzy_picker::render_search_input(
        f,
        areas.search,
        "Search prompts",
        &state.query,
        "Filter history…",
    );

    // Results list（对标 CCB FuzzyPicker List + ListItem）
    let match_label =
        fuzzy_picker::format_match_label(state.results.len(), false, false, "prompts");
    let results_block = Block::default()
        .title(format!(" Results ({}) ", match_label))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border));

    if state.results.is_empty() {
        let empty_msg = if state.query.is_empty() {
            "No history yet"
        } else {
            "No matching prompts"
        };
        fuzzy_picker::render_empty_state(f, areas.list, results_block, empty_msg);
    } else {
        fuzzy_picker::render_scrolling_list(
            f,
            areas.list,
            results_block,
            &state.results,
            state.selected_index,
            |entry, _is_focused| {
                let role_color = if entry.role == "user" {
                    theme.info
                } else {
                    theme.success
                };
                Line::from(vec![
                    Span::styled(
                        format!("{:<8}", entry.role),
                        Style::default().fg(role_color),
                    ),
                    Span::styled(entry.content.clone(), Style::default().fg(theme.foreground)),
                ])
            },
        );
    }

    // Preview（对标 CCB HistorySearchDialog renderPreview — 圆角边框）
    let selected = state.results.get(state.selected_index);
    let preview_lines: Vec<Line> = if let Some(entry) = selected {
        entry
            .content
            .chars()
            .collect::<Vec<_>>()
            .chunks(80)
            .map(|chunk| {
                Line::from(Span::styled(
                    chunk.iter().collect::<String>(),
                    Style::default().fg(theme.foreground),
                ))
            })
            .collect()
    } else {
        vec![]
    };
    let preview = Paragraph::new(preview_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border)),
    );
    f.render_widget(preview, areas.preview);

    // Byline（对标 CCB FuzzyPicker byline）
    fuzzy_picker::render_byline(
        f,
        area,
        &[("↑/↓", "navigate"), ("Enter", "use"), ("Esc", "cancel")],
    );
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max <= 3 {
        return ".".repeat(max);
    }
    let prefix: String = s.chars().take(max - 3).collect();
    format!("{prefix}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非默认调色板回归：角色色、正文色、边框与选中行都必须取自当前主题。
    #[test]
    fn history_search_uses_active_theme_colors_for_body_status_and_selection() {
        use crate::ui::themes::theme::{Theme, ThemeManager};
        use ratatui::{backend::TestBackend, Terminal};

        let theme = Theme::monokai();
        let mut state = HistorySearchState::new();
        state.results = vec![
            HistoryEntry {
                index: 0,
                role: "user".to_string(),
                content: "first prompt".to_string(),
                timestamp: String::new(),
            },
            HistoryEntry {
                index: 1,
                role: "assistant".to_string(),
                content: "second reply".to_string(),
                timestamp: String::new(),
            },
        ];
        // 选中第二行，使第一行保持非选中状态以检查角色色
        state.selected_index = 1;

        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        ThemeManager::with_theme(&theme, || {
            terminal
                .draw(|f| render_history_search(f, &state, f.area()))
                .unwrap();
        });

        let buffer = terminal.backend().buffer().clone();
        // 只扫描左侧列表窗格（前 60% 宽度），避免命中右侧预览窗格的同名文本
        let list_width = buffer.area.width * 6 / 10;
        // 在列表窗格内找到某段文本的首个单元格（ASCII 文本，列号即字符序号）
        let find_cell = |needle: &str| {
            for y in 0..buffer.area.height {
                let row: String = (0..list_width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect();
                if let Some(col) = row.find(needle) {
                    let x = row[..col].chars().count() as u16;
                    return Some((x, y));
                }
            }
            None
        };

        let (ux, uy) = find_cell("user").expect("应渲染 user 角色标签");
        let (bx, by) = find_cell("first prompt").expect("应渲染非选中行正文");
        let (sx, sy) = find_cell("second reply").expect("应渲染选中行正文");
        let (cx, cy) = find_cell("╭").expect("应渲染圆角边框");

        let user_fg = Some(buffer[(ux, uy)].fg);
        let body_fg = Some(buffer[(bx, by)].fg);
        let selected_style = Some((buffer[(sx, sy)].bg, buffer[(sx, sy)].fg));
        let border_fg = Some(buffer[(cx, cy)].fg);

        assert_eq!(user_fg, Some(theme.info));
        assert_eq!(body_fg, Some(theme.foreground));
        assert_eq!(border_fg, Some(theme.border));
        assert_eq!(selected_style, Some((theme.selection_bg, theme.foreground)));
    }
}
