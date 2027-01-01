use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState,
    },
    Frame,
};

use crate::core::i18n;

pub fn max_help_scroll(terminal_height: u16, terminal_width: u16) -> u16 {
    let viewport = terminal_height.saturating_sub(6);
    (wrapped_help_lines(terminal_width)
        .len()
        .min(u16::MAX as usize) as u16)
        .saturating_sub(viewport)
}

fn wrapped_help_lines(terminal_width: u16) -> Vec<Line<'static>> {
    let width = 80
        .min(terminal_width.saturating_sub(8))
        .saturating_sub(2)
        .max(1);
    help_lines(width as usize)
        .into_iter()
        .flat_map(|line| {
            if line.spans.iter().all(|span| span.content.is_empty()) {
                vec![Line::from("")]
            } else {
                crate::ui::utils::render::wrap_spans_to_width(line.spans, width as usize)
                    .into_iter()
                    .map(Line::from)
                    .collect()
            }
        })
        .collect()
}

fn help_lines(width: usize) -> Vec<Line<'static>> {
    let theme = crate::ui::themes::ThemeManager::current_theme();
    let width = width.max(1);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                i18n::t1("ui.help.title"),
                Style::default().fg(theme.info).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ("),
            Span::styled(
                i18n::t1("ui.help.close"),
                crate::ui::themes::theme::muted_style(),
            ),
            Span::raw(")"),
        ]),
        Line::from(""),
    ];

    let sections = vec![
        (
            i18n::t1("ui.help.section.nav"),
            vec![
                ("PgUp/PgDn".to_string(), i18n::t1("ui.help.nav.page")),
                ("Home/End".to_string(), i18n::t1("ui.help.nav.home_end")),
                ("↑/↓".to_string(), i18n::t1("ui.help.nav.arrows")),
            ],
        ),
        (
            i18n::t1("ui.help.section.input"),
            vec![
                ("Tab".to_string(), i18n::t1("ui.help.input.tab")),
                ("Enter".to_string(), i18n::t1("ui.help.input.enter")),
                ("Alt+P".to_string(), i18n::t1("ui.help.input.fold")),
                ("Backspace".to_string(), i18n::t1("ui.help.input.backspace")),
                ("Ctrl+Z".to_string(), i18n::t1("ui.help.input.undo")),
                ("Ctrl+Y".to_string(), i18n::t1("ui.help.input.yank_redo")),
            ],
        ),
        (
            i18n::t1("ui.help.section.control"),
            crate::ui::events::keymap::GLOBAL_BINDINGS
                .iter()
                .map(|binding| {
                    let runtime = crate::ui::events::keymap::current_runtime();
                    (
                        runtime.display_label(binding.binding),
                        i18n::t1(binding.key),
                    )
                })
                .collect(),
        ),
        (
            i18n::t1("ui.help.section.confirm"),
            vec![
                (
                    "1–4 / y/s/a/d/n".to_string(),
                    i18n::t1("ui.help.approve.choose"),
                ),
                (
                    "Ctrl+Shift+D".to_string(),
                    i18n::t1("ui.help.control.perm_debug"),
                ),
            ],
        ),
    ];

    for (section_name, keys) in sections {
        append_key_section(&mut lines, &theme, &section_name, &keys, width);
    }

    let groups = crate::commands::system::help_command_groups();
    let command_rows = groups
        .iter()
        .map(|(_, commands)| {
            commands
                .iter()
                .map(|command| {
                    let display = crate::commands::system::command_display_for_label(
                        &format!("/{}", command.name),
                        "",
                    );
                    (
                        format!("/{}", command.name),
                        display.arguments,
                        display.description,
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let command_width = command_rows
        .iter()
        .flatten()
        .map(|(name, _, _)| crate::ui::utils::render::display_width(name))
        .max()
        .unwrap_or(12)
        .min(width.saturating_sub(8).max(8));
    let args_width = if width >= 64 {
        command_rows
            .iter()
            .flatten()
            .map(|(_, args, _)| crate::ui::utils::render::display_width(args))
            .max()
            .unwrap_or(0)
            .min(18)
    } else {
        0
    };
    let description_width = width
        .saturating_sub(2 + command_width + 2 + if args_width > 0 { args_width + 2 } else { 0 });

    lines.push(Line::from(vec![Span::styled(
        format!("{}:", i18n::t1("ui.help.section.command")),
        Style::default()
            .fg(theme.secondary)
            .add_modifier(Modifier::BOLD),
    )]));
    for ((category, _), rows) in groups.iter().zip(command_rows.iter()) {
        lines.push(Line::from(Span::styled(
            format!("  {}", crate::commands::system::category_label(category)),
            Style::default()
                .fg(theme.secondary)
                .add_modifier(Modifier::BOLD),
        )));
        for (name, args, description) in rows {
            let name = crate::ui::utils::text::truncate_display(name, command_width);
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(
                    format!(
                        "{}{}",
                        name,
                        " ".repeat(
                            command_width
                                .saturating_sub(crate::ui::utils::render::display_width(&name))
                        )
                    ),
                    Style::default().fg(theme.primary),
                ),
                Span::raw("  "),
            ];
            if args_width > 0 {
                let args = crate::ui::utils::text::truncate_display(args, args_width);
                spans.push(Span::styled(
                    format!(
                        "{}{}",
                        args,
                        " ".repeat(
                            args_width
                                .saturating_sub(crate::ui::utils::render::display_width(&args))
                        )
                    ),
                    Style::default().fg(theme.info),
                ));
                spans.push(Span::raw("  "));
            }
            if description_width > 0 {
                spans.push(Span::styled(
                    crate::ui::utils::text::truncate_display(description, description_width),
                    Style::default().fg(theme.foreground),
                ));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(""));
    }

    append_key_section(
        &mut lines,
        &theme,
        &i18n::t1("ui.help.section.other"),
        &[
            ("?".to_string(), i18n::t1("ui.help.other.toggle")),
            ("@filename".to_string(), i18n::t1("ui.help.other.at")),
            ("!cmd".to_string(), i18n::t1("ui.help.other.bang")),
            ("!!cmd".to_string(), i18n::t1("ui.help.other.bangbang")),
        ],
        width,
    );

    lines.push(Line::from(vec![
        Span::styled(i18n::t1("ui.help.tip"), Style::default().fg(theme.info)),
        Span::styled(
            i18n::t1("ui.help.tip.confirm"),
            crate::ui::themes::theme::muted_style(),
        ),
    ]));

    lines
}

fn append_key_section(
    lines: &mut Vec<Line<'static>>,
    theme: &crate::ui::themes::Theme,
    section_name: &str,
    keys: &[(String, String)],
    width: usize,
) {
    lines.push(Line::from(vec![
        Span::styled(
            format!("{}:", section_name),
            Style::default()
                .fg(theme.secondary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ]));
    let key_width = keys
        .iter()
        .map(|(key, _)| crate::ui::utils::render::display_width(key))
        .max()
        .unwrap_or(8)
        .min(width.saturating_sub(8).max(8));
    let description_width = width.saturating_sub(2 + key_width + 3);
    for (key, description) in keys {
        let key = crate::ui::utils::text::truncate_display(key, key_width);
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(
                format!(
                    "{}{}",
                    key,
                    " ".repeat(
                        key_width.saturating_sub(crate::ui::utils::render::display_width(&key))
                    )
                ),
                Style::default().fg(theme.primary),
            ),
            Span::styled(" - ", Style::default().fg(theme.inactive)),
        ];
        if description_width > 0 {
            spans.push(Span::styled(
                crate::ui::utils::text::truncate_display(description, description_width),
                Style::default().fg(theme.foreground),
            ));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn scrolling_help_reaches_the_last_line() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let max = max_help_scroll(24, 100);
        terminal
            .draw(|f| render_help_popup(f, f.area(), max))
            .unwrap();
        let drawn = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        let normalized = drawn
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect::<String>();
        let expected = i18n::t1("ui.help.tip.confirm")
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect::<String>();
        assert!(normalized.contains(&expected));
    }

    #[test]
    fn help_lists_every_command_with_bounded_aligned_rows() {
        crate::core::i18n::reset_for_tests();
        let width = 78;
        let lines = help_lines(width);
        let rendered = lines.iter().map(plain).collect::<Vec<_>>();
        let joined = rendered.join("\n");

        for command in crate::commands::system::ALL_COMMANDS {
            let label = format!("/{}", command.name);
            assert!(joined.contains(&label), "missing {label}");
        }
        assert!(joined.contains(&crate::commands::system::category_label("Session")));
        assert!(
            joined.contains("..."),
            "long descriptions must be truncated"
        );
        assert!(rendered
            .iter()
            .all(|line| crate::ui::utils::render::display_width(line) <= width));
    }
}

pub fn render_help_popup(f: &mut Frame, area: Rect, scroll: u16) {
    let theme = crate::ui::themes::ThemeManager::current_theme();
    let lines = wrapped_help_lines(area.width);
    let content_height = lines.len();
    let height = (content_height as u16 + 2).min(area.height.saturating_sub(4));
    let width = 80.min(area.width.saturating_sub(8));
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let popup_area = Rect {
        x,
        y,
        width,
        height,
    };

    let viewport_height = height.saturating_sub(2) as usize;
    let scroll = usize::from(scroll).min(content_height.saturating_sub(viewport_height));
    let paragraph = Paragraph::new(lines)
        .style(Style::default().fg(theme.foreground).bg(theme.background))
        .scroll((scroll as u16, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme.border))
                .title(i18n::t1("ui.help.block"))
                .title_bottom(" ↑↓ PgUp/PgDn Home/End · Esc "),
        );

    f.render_widget(Clear, popup_area);
    f.render_widget(paragraph, popup_area);
    if content_height > viewport_height && popup_area.width > 0 && popup_area.height > 2 {
        let mut scrollbar = ScrollbarState::new(content_height)
            .viewport_content_length(viewport_height)
            .position(scroll);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight).style(theme.subtle_style()),
            popup_area,
            &mut scrollbar,
        );
    }
}
