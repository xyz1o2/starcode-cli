//! 补全建议弹窗的绘制 —— TEA 的 view 侧。
//!
//! 只读 `ChatState`，不修改任何状态。状态机与按键处理在
//! `crate::ui::services::suggestions`。

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState},
    Frame,
};

use crate::ui::state::ChatState;
use crate::ui::themes::theme::Theme;
pub fn render_overlays(f: &mut Frame<'_>, state: &ChatState, input_area: Rect) {
    let theme = state.theme_manager.current();
    render_mention_hints_overlay(f, state, input_area, theme);
    render_command_hints_overlay(f, state, input_area, theme);
    render_provider_selection_overlay(f, state, input_area, theme);
    render_session_selection_overlay(f, state, input_area, theme);
}

fn render_provider_selection_overlay(
    f: &mut Frame<'_>,
    state: &ChatState,
    _input_area: Rect,
    theme: &Theme,
) {
    if !state.show_provider_menu {
        return;
    }

    let providers =
        crate::ui::components::palette::get_provider_quick_items(&state.configured_providers);
    if providers.is_empty() {
        return;
    }

    let current_provider = crate::ui::utils::status::current_provider_id(state);
    let items: Vec<ListItem> = providers
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let is_selected = idx == state.selected_provider_index;
            let is_current = current_provider
                .as_deref()
                .map(|provider_id| item.id == format!("provider_{}", provider_id))
                .unwrap_or(false);

            let (bg, label_fg, desc_fg) = if is_selected {
                (theme.selection_bg, theme.foreground, theme.secondary)
            } else if is_current {
                (Color::Reset, theme.success, theme.inactive)
            } else {
                (Color::Reset, theme.primary, theme.inactive)
            };

            let prefix = if is_current { "* " } else { "  " };
            let category = item.category.as_deref().unwrap_or("Provider");
            let line = Line::from(vec![
                Span::styled(
                    format!("{}{}", prefix, item.label),
                    Style::default()
                        .fg(label_fg)
                        .bg(bg)
                        .add_modifier(if is_selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(
                    format!("  [{}] {}", category, item.description),
                    Style::default().fg(desc_fg).bg(bg),
                ),
            ]);

            ListItem::new(line).style(Style::default().bg(bg))
        })
        .collect();

    render_centered_list(f, f.area(), "Providers", items, None, theme);
}

fn render_session_selection_overlay(
    f: &mut Frame<'_>,
    state: &ChatState,
    _input_area: Rect,
    theme: &Theme,
) {
    if !state.show_session_menu {
        return;
    }

    use crate::core::i18n;
    use crate::ui::services::session_list;
    let title = i18n::t1("ui.log_selector.sessions");
    if state.available_sessions.is_empty() {
        let message = if session_list::quick_menu_is_loading(state) {
            i18n::t1("ui.log_selector.loading")
        } else {
            i18n::t1("ui.log_selector.no_sessions")
        };
        render_centered_list(
            f,
            f.area(),
            &title,
            vec![ListItem::new(message)],
            None,
            theme,
        );
        return;
    }
    let sessions =
        crate::ui::components::palette::get_session_quick_items(&state.available_sessions);
    let items: Vec<ListItem> = sessions
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let is_selected = idx == state.selected_session_index;
            let (bg, label_fg, desc_fg) = if is_selected {
                (theme.selection_bg, theme.foreground, theme.secondary)
            } else {
                (Color::Reset, theme.primary, theme.inactive)
            };

            let line = Line::from(vec![
                Span::styled(
                    item.label.clone(),
                    Style::default()
                        .fg(label_fg)
                        .bg(bg)
                        .add_modifier(if is_selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(
                    format!("  {}", item.description),
                    Style::default().fg(desc_fg).bg(bg),
                ),
            ]);

            ListItem::new(line).style(Style::default().bg(bg))
        })
        .collect();

    let selected =
        (state.selected_session_index < items.len()).then_some(state.selected_session_index);
    render_centered_list(f, f.area(), &title, items, selected, theme);
}

fn render_centered_list(
    f: &mut Frame<'_>,
    area: Rect,
    title: &str,
    items: Vec<ListItem<'_>>,
    selected: Option<usize>,
    theme: &Theme,
) {
    let visible = items.len().clamp(1, 10);
    let popup_area = centered_rect(68, (visible as u16) + 4, area);
    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(crate::ui::themes::theme::muted_style())
            .title(format!(" {} ", title))
            .title_style(Style::default().fg(theme.info)),
    );

    f.render_widget(Clear, popup_area);
    // 由列表按去掉边框后的高度滚动，不改变 Enter 使用的会话索引。
    let mut list_state = ListState::default().with_selected(selected);
    f.render_stateful_widget(list, popup_area, &mut list_state);
}

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let popup_height = height
        .min(area.height.saturating_sub(2))
        .max(3)
        .min(area.height);
    let popup_width = ((u32::from(area.width) * u32::from(percent_x.min(100)) / 100) as u16)
        .max(20)
        .min(area.width);
    Rect {
        x: area.x + area.width.saturating_sub(popup_width) / 2,
        y: area.y + area.height.saturating_sub(popup_height) / 2,
        width: popup_width,
        height: popup_height,
    }
}

fn render_mention_hints_overlay(
    f: &mut Frame<'_>,
    state: &ChatState,
    input_area: Rect,
    theme: &Theme,
) {
    if !state.show_mention_hints || state.mention_hints.is_empty() {
        return;
    }

    let max_items: usize = 8;
    let total = state.mention_hints.len();
    let visible = total.min(max_items);
    let hints_height = (visible as u16) + 2;
    let popup_area = Rect {
        x: input_area.x,
        y: input_area.y.saturating_sub(hints_height),
        width: input_area.width.min(80),
        height: hints_height,
    };

    let mut start = 0;
    if state.selected_mention_hint >= visible {
        start = state.selected_mention_hint - visible + 1;
    }
    if start + visible > total {
        start = total.saturating_sub(visible);
    }

    let cwd = std::env::current_dir().unwrap_or_default();

    // 每行只有选择指示符 + 路径本身。
    // 目录带尾 `/` 且用 dim 色；无 emoji 图标、无大小/类型描述、无列 padding。
    let hint_items: Vec<ListItem> = state
        .mention_hints
        .iter()
        .skip(start)
        .take(visible)
        .enumerate()
        .map(|(idx, hint)| {
            let actual_idx = start + idx;
            let is_selected = actual_idx == state.selected_mention_hint;
            let is_dir = hint.ends_with('/');

            let display_path = simplify_path(hint, &cwd);

            let (bg, fg) = if is_selected {
                (theme.selection_bg, theme.foreground)
            } else if is_dir {
                (Color::Reset, theme.inactive)
            } else {
                (Color::Reset, theme.foreground)
            };

            let selection_indicator = if is_selected { ">" } else { " " };

            let spans = vec![
                Span::styled(
                    format!(" {} ", selection_indicator),
                    Style::default().fg(theme.primary).bg(bg),
                ),
                Span::styled(
                    crate::ui::utils::text::truncate_display(&display_path, 60),
                    Style::default().fg(fg).bg(bg).add_modifier(if is_selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
            ];

            ListItem::new(Line::from(spans)).style(Style::default().bg(bg))
        })
        .collect();

    let hints_list = List::new(hint_items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border))
            .title(" Files ")
            .title_style(Style::default().fg(theme.primary)),
    );
    f.render_widget(Clear, popup_area);
    f.render_widget(hints_list, popup_area);
}

/// Simplify path for display
fn simplify_path(path: &str, cwd: &std::path::Path) -> String {
    let cwd_str = cwd.to_string_lossy();
    if path.starts_with(cwd_str.as_ref()) {
        let relative = &path[cwd_str.len()..];
        return relative.strip_prefix('/').unwrap_or(relative).to_string();
    }

    // Try home directory
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        if path.starts_with(home_str.as_ref()) {
            return format!("~{}", &path[home_str.len()..]);
        }
    }

    path.to_string()
}

fn render_command_hints_overlay(
    f: &mut Frame<'_>,
    state: &ChatState,
    input_area: Rect,
    theme: &Theme,
) {
    if !state.show_command_hints {
        return;
    }
    if state.command_hints.is_empty() {
        if input_area.y > f.area().y && input_area.width > 0 {
            if let Some(hint) = crate::commands::system::command_argument_hint_with_plugins(
                &state.input,
                state.plugin_commands.candidates(),
            ) {
                let area = Rect::new(input_area.x, input_area.y - 1, input_area.width, 1);
                f.render_widget(Clear, area);
                f.render_widget(
                    ratatui::widgets::Paragraph::new(crate::ui::utils::text::truncate_display(
                        &hint,
                        area.width as usize,
                    ))
                    .style(theme.subtle_style().bg(theme.background)),
                    area,
                );
            }
        }
        return;
    }

    let max_items: usize = 8;
    let total = state.command_hints.len();
    let max_rows = max_items.min(input_area.y.saturating_sub(f.area().y) as usize);
    if total == 0 || max_rows == 0 || input_area.width < 4 {
        return;
    }
    // 补全属于输入区，占满可用宽度，避免右侧露出聊天文字。
    let popup_width = input_area.width;

    let rows = command_hint_rows(&state.command_hints);
    let selected_row = rows
        .iter()
        .position(|row| matches!(row, CommandHintRow::Item { index, .. } if *index == state.selected_hint))
        .unwrap_or_default();
    let visual_start = selected_row
        .saturating_add(1)
        .saturating_sub(max_rows)
        .min(rows.len().saturating_sub(max_rows));
    let visual_end = visual_start.saturating_add(max_rows).min(rows.len());
    let visible_rows = &rows[visual_start..visual_end];

    let command_name_width = rows
        .iter()
        .filter_map(|row| match row {
            CommandHintRow::Item { display, .. } => {
                Some(crate::ui::utils::render::display_width(&display.name))
            }
            CommandHintRow::Category(_) => None,
        })
        .max()
        .unwrap_or(10)
        .clamp(10, 26)
        .min(popup_width.saturating_sub(4) as usize);
    let arguments_width = if popup_width >= 64 {
        rows.iter()
            .filter_map(|row| match row {
                CommandHintRow::Item { display, .. } => {
                    Some(crate::ui::utils::render::display_width(&display.arguments))
                }
                CommandHintRow::Category(_) => None,
            })
            .max()
            .unwrap_or(0)
            .min(18)
    } else {
        0
    };
    let used = 3
        + command_name_width
        + if arguments_width > 0 {
            2 + arguments_width
        } else {
            0
        }
        + 2;
    let description_width = popup_width.saturating_sub(used as u16) as usize;

    let hint_items: Vec<ListItem> = visible_rows
        .iter()
        .map(|row| match row {
            CommandHintRow::Category(category) => ListItem::new(Line::from(Span::styled(
                format!("  {}", crate::commands::system::category_label(category)),
                Style::default()
                    .fg(theme.secondary)
                    .bg(theme.background)
                    .add_modifier(Modifier::BOLD),
            ))),
            CommandHintRow::Item { index, display } => {
                let is_selected = *index == state.selected_hint;
                let (bg, label_fg, desc_fg, icon) = if is_selected {
                    (theme.selection_bg, theme.foreground, theme.secondary, ">")
                } else {
                    (theme.background, theme.primary, theme.inactive, " ")
                };

                let name =
                    crate::ui::utils::text::truncate_display(&display.name, command_name_width);
                let mut spans = vec![
                    Span::styled(
                        format!(" {} ", icon),
                        Style::default()
                            .fg(if is_selected {
                                theme.primary
                            } else {
                                theme.inactive
                            })
                            .bg(bg),
                    ),
                    Span::styled(
                        format!(
                            "{}{}",
                            name,
                            " ".repeat(
                                command_name_width
                                    .saturating_sub(crate::ui::utils::render::display_width(&name))
                            )
                        ),
                        Style::default()
                            .fg(label_fg)
                            .bg(bg)
                            .add_modifier(if is_selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                ];

                let mut description = display.description.clone();
                if arguments_width > 0 {
                    let arguments = crate::ui::utils::text::truncate_display(
                        &display.arguments,
                        arguments_width,
                    );
                    spans.push(Span::styled(
                        format!(
                            "  {}{}",
                            arguments,
                            " ".repeat(arguments_width.saturating_sub(
                                crate::ui::utils::render::display_width(&arguments)
                            ))
                        ),
                        Style::default().fg(theme.info).bg(bg),
                    ));
                } else if !display.arguments.is_empty() {
                    description = format!("{}  {}", display.arguments, description);
                }

                if description_width > 0 && !description.is_empty() {
                    spans.push(Span::styled(
                        format!(
                            "  {}",
                            crate::ui::utils::text::truncate_display(
                                description.replace("  ", " ").trim(),
                                description_width
                            )
                        ),
                        Style::default().fg(desc_fg).bg(bg),
                    ));
                }

                ListItem::new(Line::from(spans)).style(Style::default().bg(bg))
            }
        })
        .collect();

    let popup_height = visible_rows.len() as u16;
    let popup_area = Rect {
        x: input_area.x,
        y: input_area.y.saturating_sub(popup_height),
        width: popup_width,
        height: popup_height,
    };
    let hints_list = List::new(hint_items).style(Style::default().bg(theme.background));
    f.render_widget(Clear, popup_area);
    f.render_widget(hints_list, popup_area);
}

#[derive(Debug, Clone)]
enum CommandHintRow {
    Category(&'static str),
    Item {
        index: usize,
        display: crate::commands::system::CommandDisplay,
    },
}

fn command_hint_rows(hints: &[String]) -> Vec<CommandHintRow> {
    let mut rows = Vec::new();
    let mut last_category = None;
    for (index, hint) in hints.iter().enumerate() {
        let (label, description) = hint.split_once(" - ").unwrap_or((hint.as_str(), ""));
        let display = crate::commands::system::command_display_for_label(label, description);
        if last_category != Some(display.category) {
            rows.push(CommandHintRow::Category(display.category));
            last_category = Some(display.category);
        }
        rows.push(CommandHintRow::Item { index, display });
    }
    rows
}

#[cfg(test)]
mod geometry_tests {
    use super::*;
    use crate::ui::{services::suggestions, state::PaletteAction};
    use crate::utils::session_manager::SessionSummary;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn session_picker_keeps_the_confirmed_row_visible_and_highlighted() {
        for (height, steps, up) in [(22, 12, 0), (8, 4, 0), (8, 15, 2), (3, 15, 0)] {
            let mut state = ChatState::test_fixture();
            state.show_session_menu = true;
            state.available_sessions = (0..16)
                .map(|i| SessionSummary {
                    id: format!("saved-{i:02}"),
                    title: format!("Fixture {i:02}"),
                    subtitle: String::new(),
                    created_at: 0,
                })
                .collect();
            for _ in 0..steps {
                assert!(suggestions::handle_down(&mut state));
            }
            for _ in 0..up {
                assert!(suggestions::handle_up(&mut state));
            }

            let label = format!("Fixture {:02}", steps - up);
            let theme = state.theme_manager.current();
            let mut terminal = Terminal::new(TestBackend::new(60, height)).unwrap();
            terminal
                .draw(|f| render_session_selection_overlay(f, &state, f.area(), theme))
                .unwrap();
            let highlighted: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .filter(|cell| {
                    cell.bg == theme.selection_bg && cell.modifier.contains(Modifier::BOLD)
                })
                .map(|cell| cell.symbol())
                .collect();
            assert_eq!(highlighted, label, "terminal height {height}");

            assert!(suggestions::handle_enter(&mut state));
            assert!(matches!(
                state.pending_palette_action,
                Some(PaletteAction::ExecuteCommand(command))
                    if command == format!("/chat resume saved-{:02}", steps - up)
            ));
        }
    }

    #[test]
    fn argument_help_is_a_single_muted_line_without_a_default_selection() {
        let mut state = ChatState::test_fixture();
        state.plugin_commands.seed_for_tests(vec![
            crate::commands::system::PluginCommandCandidate {
                name: "fixture-check".into(),
                description: "Inspect fixture metadata".into(),
            },
        ]);
        for input in [
            "/loop ",
            "/loop 分析项目",
            "/goal ",
            "/goal 分析项目",
            "/model ",
            "/chat sa",
            "/fixture-check args",
        ] {
            state.set_input_text(input);
            suggestions::on_input_changed(&mut state);
            assert!(state.command_hints.is_empty(), "input={input}");
            let theme = state.theme_manager.current();
            let mut terminal = Terminal::new(TestBackend::new(120, 5)).unwrap();
            terminal
                .draw(|f| {
                    render_command_hints_overlay(f, &state, Rect::new(0, 2, 120, 3), theme);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..120).map(|x| buffer[(x, 1)].symbol()).collect();
            assert!(row.starts_with('/'), "input={input}: {row}");
            for y in 0..5 {
                for x in 0..120 {
                    let cell = &buffer[(x, y)];
                    if y == 1 {
                        assert_eq!(cell.fg, theme.subtle, "input={input}");
                        assert_eq!(cell.bg, theme.background, "input={input}");
                        assert!(!cell.modifier.contains(Modifier::BOLD), "input={input}");
                    } else {
                        assert_eq!(cell.symbol(), " ", "no selectable list: {input}");
                    }
                }
            }
        }
    }

    #[test]
    fn centered_popup_stays_inside_even_tiny_areas() {
        for width in 0..=80 {
            for height in 0..=24 {
                let area = Rect::new(3, 5, width, height);
                let popup = centered_rect(68, 14, area);
                assert!(popup.x >= area.x && popup.y >= area.y);
                assert!(popup.right() <= area.right());
                assert!(popup.bottom() <= area.bottom());
            }
        }
    }
}

#[cfg(test)]
mod screenshot_regressions {
    use super::*;

    #[test]
    fn complete_resume_command_keeps_argument_help_visible() {
        let mut state = ChatState::test_fixture();
        state.input = "/resume ".into();
        crate::ui::services::suggestions::on_input_changed(&mut state);
        assert!(state.command_hints.is_empty());
        assert!(state.show_command_hints);
        assert!(!crate::ui::services::suggestions::handle_enter(&mut state));
        assert_eq!(state.input, "/resume ");
        crate::ui::test_support::assert_render!("resume_argument_help", 100, 4, |f| {
            render_command_hints_overlay(
                f,
                &state,
                Rect::new(0, 1, 100, 3),
                state.theme_manager.current(),
            );
        });
    }

    #[test]
    fn argument_help_accepts_aliases_and_keeps_subcommand_completion() {
        let _state = ChatState::test_fixture();
        for input in ["/resume", "/resume saved-session", "/chat load "] {
            let hint = crate::commands::system::command_argument_hint(input).unwrap();
            assert!(hint.contains("[session]"), "{hint}");
        }
        assert!(crate::commands::system::command_argument_hint("/resum").is_none());
        let parent_hint = crate::commands::system::command_argument_hint("/chat ").unwrap();
        assert!(parent_hint.contains("save") && parent_hint.contains("resume"));
        assert!(!crate::commands::system::get_command_hints("/chat ").is_empty());
    }
    #[test]
    fn dynamic_plugin_completion_uses_existing_overlay_layout() {
        let mut state = ChatState::test_fixture();
        state.plugin_commands.seed_for_tests(vec![
            crate::commands::system::PluginCommandCandidate {
                name: "fixture-check".into(),
                description: "Inspect local fixture metadata".into(),
            },
        ]);
        state.set_input_text("/fixture-");
        crate::ui::services::suggestions::on_input_changed(&mut state);
        crate::ui::test_support::assert_render!("dynamic_plugin_completion", 64, 5, |f| {
            render_command_hints_overlay(
                f,
                &state,
                Rect::new(0, 2, 64, 3),
                state.theme_manager.current(),
            );
        });
    }

    #[test]
    fn command_completion_covers_full_input_width() {
        let mut state = ChatState::test_fixture();
        state.show_command_hints = true;
        state.command_hints = vec![
            "/chat save - Save current session".into(),
            "/chat resume - Restore saved session".into(),
        ];
        crate::ui::test_support::assert_render!("command_completion_full_width", 96, 6, |f| {
            f.render_widget(
                ratatui::widgets::Paragraph::new("behind chat\nbehind chat\nbehind chat"),
                f.area(),
            );
            render_command_hints_overlay(
                f,
                &state,
                Rect::new(0, 3, 96, 3),
                state.theme_manager.current(),
            );
        });
    }
    #[test]
    fn command_completion_fits_short_narrow_terminal() {
        let mut state = ChatState::test_fixture();
        state.show_command_hints = true;
        state.command_hints = vec!["/very-long-command - description".into(); 12];
        state.selected_hint = 11;
        crate::ui::test_support::assert_render!("command_completion_narrow", 16, 4, |f| {
            render_command_hints_overlay(
                f,
                &state,
                Rect::new(0, 2, 16, 2),
                state.theme_manager.current(),
            );
        });
    }

    #[test]
    fn command_completion_groups_categories_and_truncates_long_descriptions() {
        crate::core::i18n::reset_for_tests();
        use ratatui::{backend::TestBackend, Terminal};
        let mut state = ChatState::new();
        state.show_command_hints = true;
        state.command_hints = vec![
            "/loop - Schedule recurring prompts in this workspace".into(),
            "/compact - Clear conversation history but keep a summary in context".into(),
            "/clear - Clear chat history".into(),
        ];
        let mut terminal = Terminal::new(TestBackend::new(72, 8)).unwrap();
        terminal
            .draw(|f| {
                render_command_hints_overlay(
                    f,
                    &state,
                    Rect::new(0, 7, 72, 1),
                    state.theme_manager.current(),
                );
            })
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Automation"));
        assert!(rendered.contains("Utility"));
        assert!(rendered.contains("General"));
        assert!(rendered.contains("[<interval>]"));
        assert!(rendered.contains("..."));
    }
}
