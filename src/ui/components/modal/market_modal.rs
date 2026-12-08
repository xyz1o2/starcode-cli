//! Marketplace modal — tabbed browser (Browse / Installed / Sources),
//! mirroring Claude Code's PluginSettings tab layout.

use super::super::common::modal_shell::*;
use crate::core::extensions::types::ExtensionType;
use crate::ui::state::modal::MarketTab;
use crate::ui::state::{ChatState, Modal};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

pub fn render_market_modal(
    f: &mut ratatui::Frame<'_>,
    area: ratatui::prelude::Rect,
    state: &ChatState,
) {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let Some(Modal::Market { tab }) = state.top_modal() else {
        return;
    };
    let tab = *tab;

    let inner = modal_shell(
        f,
        area,
        &ModalSpec {
            title: " Extension Marketplace ".to_string(),
            // 强调色跟随主题 secondary，不再固定品红。
            accent: crate::ui::themes::theme::ThemeManager::current_theme().secondary,
            ..ModalSpec::default()
        },
    );
    let (body, footer) = with_footer(inner);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(tabs_line(tab));

    match tab {
        MarketTab::Browse => lines.extend(browse_lines(state, body.height)),
        MarketTab::Installed => lines.extend(installed_lines(state, body.height)),
        MarketTab::Sources => lines.extend(sources_lines(state)),
    }

    if let Some(confirm) = &state.market_confirm {
        let verb = if confirm.install {
            "Install"
        } else {
            "Uninstall"
        };
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {} '{}'? ", verb, confirm.name),
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Enter=confirm  Esc=cancel",
                crate::ui::themes::theme::muted_style(),
            ),
        ]));
    }

    // 空状态包含配置发现说明，窄终端需要换行，不能沿用列表行的截断绘制。
    if tab != MarketTab::Sources && state.market_entries.is_empty() && body.area() > 0 {
        f.render_widget(
            ratatui::widgets::Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
            body,
        );
    } else {
        render_body(f, body, lines);
    }

    let hints: &[(&str, &str)] = match tab {
        MarketTab::Browse => &[
            ("↑↓", "select"),
            ("Enter", "install"),
            ("Tab", "switch tab"),
            ("/", "search"),
            ("Esc", "close"),
        ],
        MarketTab::Installed => &[
            ("↑↓", "select"),
            ("Enter", "enable/disable"),
            ("U", "uninstall"),
            ("Tab", "switch tab"),
            ("Esc", "close"),
        ],
        MarketTab::Sources => &[("Tab", "switch tab"), ("Esc", "close")],
    };
    render_body(f, footer, vec![footer_hints(hints)]);
}

fn tabs_line(active: MarketTab) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in MarketTab::ALL.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", Style::default()));
        }
        let label = tab.label();
        if *tab == active {
            spans.push(Span::styled(
                format!(" [{}] ", label),
                Style::default()
                    .fg(crate::ui::themes::ThemeManager::current_theme().foreground)
                    .bg(crate::ui::themes::ThemeManager::current_theme().selection_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!("  {}  ", label),
                crate::ui::themes::theme::muted_style(),
            ));
        }
    }
    Line::from(spans)
}

fn type_label(t: &ExtensionType) -> &'static str {
    match t {
        ExtensionType::Skill => "skill",
        ExtensionType::Plugin => "plugin",
        ExtensionType::Mcp => "mcp",
    }
}

fn entry_rows(
    state: &ChatState,
    body_h: u16,
    installed: std::collections::HashSet<String>,
    enabled_of: impl Fn(&str) -> Option<bool>,
) -> Vec<Line<'static>> {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let mut lines = Vec::new();

    if state.market_loading {
        lines.push(Line::from(Span::styled(
            "  Loading marketplace…",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }

    if matches!(
        state.top_modal(),
        Some(Modal::Market {
            tab: MarketTab::Browse
        })
    ) {
        let query_disp = if state.market_query.is_empty() {
            "  / search…".to_string()
        } else {
            format!("  / {}", state.market_query)
        };
        lines.push(Line::from(Span::styled(
            query_disp,
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().warning),
        )));
    }

    if state.market_entries.is_empty() {
        let message = match state.top_modal() {
            Some(Modal::Market {
                tab: MarketTab::Browse,
            }) if state.market_query.trim().is_empty() => {
                crate::core::i18n::t1("extension.market.empty")
            }
            Some(Modal::Market {
                tab: MarketTab::Browse,
            }) => crate::core::i18n::t1("extension.market.no_matches"),
            _ => crate::core::i18n::t1("extension.market.installed_empty"),
        };
        lines.push(Line::from(Span::styled(
            format!("  {}", message),
            crate::ui::themes::theme::muted_style(),
        )));
        lines.push(Line::from(Span::styled(
            format!(
                "  {}",
                crate::core::i18n::t1("extension.market.configured_mcp_hint")
            ),
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }

    for (i, entry) in state.market_entries.iter().enumerate() {
        if lines.len() >= body_h.saturating_sub(3) as usize {
            break;
        }
        let selected = i == state.market_index;
        let style = row_style(i, state.market_index);
        let mut spans = vec![Span::raw(" ")];

        match enabled_of(&entry.name) {
            Some(true) => spans.push(Span::styled(
                "●",
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().success),
            )),
            Some(false) => spans.push(Span::styled("○", crate::ui::themes::theme::muted_style())),
            None => {
                if installed.contains(&entry.name) {
                    spans.push(Span::styled(
                        "",
                        Style::default()
                            .fg(crate::ui::themes::theme::ThemeManager::current_theme().success),
                    ));
                } else {
                    spans.push(Span::styled(" ", Style::default()));
                }
            }
        }

        spans.push(Span::styled(
            format!(
                " {:<20}",
                crate::ui::utils::text::truncate_display(&entry.name, 20)
            ),
            style,
        ));
        spans.push(Span::styled(
            format!(" {:<7}", type_label(&entry.extension_type)),
            if selected {
                style
            } else {
                Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle)
            },
        ));
        spans.push(Span::styled(
            format!(
                " v{:<6}",
                crate::ui::utils::text::truncate_display(&entry.version, 6)
            ),
            crate::ui::themes::theme::muted_style(),
        ));
        spans.push(Span::styled(
            format!(
                " {}",
                crate::ui::utils::text::truncate_display(&entry.description, 40)
            ),
            if selected {
                style
            } else {
                Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle)
            },
        ));
        lines.push(Line::from(spans));
    }

    lines.push(Line::from(Span::styled(
        format!("  {} items", state.market_entries.len()),
        crate::ui::themes::theme::muted_style(),
    )));
    lines
}

fn browse_lines(state: &ChatState, body_h: u16) -> Vec<Line<'static>> {
    entry_rows(state, body_h, state.market_installed_names.clone(), |_| {
        None
    })
}

fn installed_lines(state: &ChatState, body_h: u16) -> Vec<Line<'static>> {
    // 启用状态来自 reload 时快照的合并表（extensions 注册表 + plugins 系统）
    let enabled = state.market_enabled_map.clone();
    let lookup = move |name: &str| enabled.get(name).copied();
    entry_rows(state, body_h, std::collections::HashSet::new(), lookup)
}

fn sources_lines(_state: &ChatState) -> Vec<Line<'static>> {
    use crate::core::extensions::marketplace::Marketplace;
    use crate::core::extensions::registry::ExtensionRegistryManager;

    let marketplace = Marketplace::new();
    let index = marketplace.load_index();
    let dir = ExtensionRegistryManager::marketplace_dir();

    vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "  Marketplace dir:  ",
                crate::ui::themes::theme::muted_style(),
            ),
            Span::styled(
                dir.display().to_string(),
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().foreground),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "  Index entries:    ",
                crate::ui::themes::theme::muted_style(),
            ),
            Span::styled(
                index.entries.len().to_string(),
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().foreground),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "  Updated at:       ",
                crate::ui::themes::theme::muted_style(),
            ),
            Span::styled(
                index.updated_at.clone(),
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().foreground),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "  Install from Browse tab; registry lives under the same directory.",
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle),
        )),
        Line::from(Span::styled(
            format!(
                "  {}",
                crate::core::i18n::t1("extension.market.configured_mcp_hint")
            ),
            crate::ui::themes::theme::muted_style(),
        )),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_rows(tab: MarketTab, query: &str) -> String {
        let mut state = ChatState::test_fixture();
        state.modal_stack.push(Modal::Market { tab });
        state.market_query = query.to_string();
        state.market_entries.clear();
        state.market_loading = false;
        entry_rows(&state, 20, std::collections::HashSet::new(), |_| None)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn empty_market_explains_index_and_points_to_dynamic_mcp_list() {
        let rows = rendered_rows(MarketTab::Browse, "");
        assert!(rows.contains(&crate::core::i18n::t1("extension.market.empty")));
        assert!(rows.contains("/mcp list"));
        assert!(!rows.contains("  (empty)"));
    }

    #[test]
    fn narrow_empty_modal_keeps_the_dynamic_mcp_command_visible() {
        let mut state = ChatState::test_fixture();
        state.modal_stack.push(Modal::Market {
            tab: MarketTab::Browse,
        });
        state.market_entries.clear();
        state.market_loading = false;
        let backend = ratatui::backend::TestBackend::new(60, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render_market_modal(frame, frame.area(), &state))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rendered = (0..20)
            .map(|y| (0..60).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("/mcp list"), "{rendered}");
    }

    #[test]
    fn unmatched_query_is_not_reported_as_missing_index() {
        let rows = rendered_rows(MarketTab::Browse, "missing-fixture");
        assert!(rows.contains(&crate::core::i18n::t1("extension.market.no_matches")));
        assert!(!rows.contains(&crate::core::i18n::t1("extension.market.empty")));
    }

    #[test]
    fn empty_installed_tab_does_not_claim_no_mcp_is_configured() {
        let rows = rendered_rows(MarketTab::Installed, "");
        assert!(rows.contains(&crate::core::i18n::t1("extension.market.installed_empty")));
        assert!(rows.contains("/mcp list"));
        assert!(!rows.contains(&crate::core::i18n::t1("extension.market.empty")));
    }
}
