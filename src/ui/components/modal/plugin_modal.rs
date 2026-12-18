//! Plugin manager modal — Claude Code style `/plugin` UI.
//! Tabs: Discover / Installed / Marketplaces / Errors.

use super::super::common::modal_shell::*;
use crate::ui::state::modal::{PluginConfirmKind, PluginTab};
use crate::ui::state::{ChatState, Modal};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

pub fn render_plugins_modal(
    f: &mut ratatui::Frame<'_>,
    area: ratatui::prelude::Rect,
    state: &ChatState,
) {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let Some(Modal::Plugins { tab }) = state.top_modal() else {
        return;
    };
    let tab = *tab;

    let inner = modal_shell(
        f,
        area,
        &ModalSpec {
            title: " Plugins ".to_string(),
            ..ModalSpec::default()
        },
    );
    let (body, footer) = with_footer(inner);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(tabs_line(tab));

    match tab {
        // 详情页覆盖 Discover 列表（对标 Claude Code Enter 进详情）
        PluginTab::Discover if state.plugin_detail.is_some() => {
            lines.extend(detail_lines(state, body.height))
        }
        PluginTab::Discover => lines.extend(discover_lines(state, body.height)),
        PluginTab::Installed => lines.extend(installed_lines(state, body.height)),
        PluginTab::Marketplaces => lines.extend(marketplaces_lines(state, body.height)),
        PluginTab::Errors => lines.extend(errors_lines(state, body.height)),
    }

    if let Some(confirm) = &state.plugin_confirm {
        let (text, hint) = match &confirm.kind {
            PluginConfirmKind::Install { plugin, scope } => (
                format!("  Install plugin '{}' to {}?", plugin.name, scope),
                "  Enter=confirm  Esc=cancel".to_string(),
            ),
            PluginConfirmKind::InstallScope { plugin } => (
                format!("  Install plugin '{}' to:", plugin.name),
                "  U=user (all projects)  P=this project  Esc=cancel".to_string(),
            ),
            PluginConfirmKind::Uninstall { name } => (
                format!("  Uninstall plugin '{}'?", name),
                "  Enter=confirm  Esc=cancel".to_string(),
            ),
            PluginConfirmKind::RemoveMarketplace { name } => (
                format!("  Remove marketplace '{}'?", name),
                "  Enter=confirm  Esc=cancel".to_string(),
            ),
        };
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                text,
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(hint, crate::ui::themes::theme::muted_style()),
        ]));
    }

    render_body(f, body, lines);

    let hints: &[(&str, &str)] = match tab {
        PluginTab::Discover if state.plugin_detail.is_some() => {
            &[("Enter/i", "install"), ("Esc", "back to list")]
        }
        PluginTab::Discover => &[
            ("↑↓", "select"),
            ("Type", "filter"),
            ("Space", "toggle"),
            ("i", "install selected"),
            ("Enter", "details"),
            ("Esc", "clear search / back"),
        ],
        PluginTab::Installed => &[
            ("↑↓", "select"),
            ("Enter", "enable/disable"),
            ("U", "uninstall"),
            ("Tab", "switch tab"),
            ("Esc", "close"),
        ],
        PluginTab::Marketplaces => &[
            ("↑↓", "select"),
            ("A", "add marketplace"),
            ("u", "update"),
            ("Enter", "remove"),
            ("Tab", "switch tab"),
            ("Esc", "close"),
        ],
        PluginTab::Errors => &[("R", "retry"), ("Tab", "switch tab"), ("Esc", "close")],
    };
    render_body(f, footer, vec![footer_hints(hints)]);
}

fn tabs_line(active: PluginTab) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in PluginTab::ALL.iter().enumerate() {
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

fn plugin_status_icon(enabled: bool) -> Span<'static> {
    if enabled {
        Span::styled(
            "●",
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().success),
        )
    } else {
        Span::styled("○", crate::ui::themes::theme::muted_style())
    }
}

fn discover_lines(state: &ChatState, body_h: u16) -> Vec<Line<'static>> {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let mut lines = Vec::new();

    lines.push(Line::from(Span::styled(
        "  Discover plugins",
        Style::default()
            .fg(crate::ui::themes::theme::ThemeManager::current_theme().foreground)
            .add_modifier(Modifier::BOLD),
    )));

    // 实时搜索框（输入即过滤，对标 Claude Code Discover 的 filter 行）
    let total = state.plugin_discover.len();
    let indices = state.filtered_discover_indices();
    let search_span = if state.plugin_search.is_empty() {
        Span::styled("Type to filter…", crate::ui::themes::theme::muted_style())
    } else {
        Span::styled(
            state.plugin_search.clone(),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().foreground),
        )
    };
    let mut search_line = vec![
        Span::styled(
            "  Search: ",
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle),
        ),
        search_span,
        Span::styled(
            "▌",
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
        ),
    ];
    if !state.plugin_search.is_empty() {
        search_line.push(Span::styled(
            format!("  ({} / {})", indices.len(), total),
            crate::ui::themes::theme::muted_style(),
        ));
    }
    lines.push(Line::from(search_line));

    if state.plugin_loading {
        lines.push(Line::from(Span::styled(
            "  Loading…",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }
    if let Some(hint) = &state.plugin_errors_hint {
        lines.push(Line::from(Span::styled(
            format!("  {}", hint),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().warning),
        )));
    }
    if let Some(msg) = &state.plugin_message {
        lines.push(Line::from(Span::styled(
            format!("  ℹ {}", msg),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
        )));
    }

    if state.plugin_discover.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  No plugins available.",
            crate::ui::themes::theme::muted_style(),
        )));
        lines.push(Line::from(Span::styled(
            "  Add a marketplace first using the Marketplaces tab.",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }
    if indices.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  No plugins match '{}'.", state.plugin_search.trim()),
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }

    if !state.plugin_selected.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "  {} selected — press i to install",
                state.plugin_selected.len()
            ),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().warning),
        )));
    }

    // 滑动窗口：保证当前选中行始终可见（对标 Claude Code 分页指示）
    let visible = body_h.saturating_sub((lines.len() as u16) + 2).max(3) as usize;
    let sel = state.plugin_index.min(indices.len().saturating_sub(1));
    let start = if sel >= visible { sel + 1 - visible } else { 0 };
    let end = (start + visible).min(indices.len());
    if start > 0 {
        lines.push(Line::from(Span::styled(
            "  ↑ more above",
            crate::ui::themes::theme::muted_style(),
        )));
    }
    for pos in start..end {
        let i = indices[pos];
        let row = &state.plugin_discover[i];
        let selected = pos == state.plugin_index;
        let style = row_style(pos, state.plugin_index);
        let radio = if state.plugin_selected.contains(&row.plugin.name) {
            Span::styled(
                "◉",
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
            )
        } else {
            Span::styled("○", crate::ui::themes::theme::muted_style())
        };
        lines.push(Line::from(vec![
            Span::raw(" "),
            radio,
            Span::styled(
                format!(
                    " {:<22}",
                    crate::ui::utils::text::truncate_display(&row.plugin.name, 22)
                ),
                style,
            ),
            Span::styled(
                format!(
                    " {:<12}",
                    crate::ui::utils::text::truncate_display(&row.marketplace, 12)
                ),
                if selected {
                    style
                } else {
                    Style::default()
                        .fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle)
                },
            ),
            Span::styled(
                format!(
                    " {}",
                    crate::ui::utils::text::truncate_display(&row.plugin.description, 36)
                ),
                if selected {
                    style
                } else {
                    Style::default()
                        .fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle)
                },
            ),
        ]));
    }
    if end < indices.len() {
        lines.push(Line::from(Span::styled(
            "  ↓ more below",
            crate::ui::themes::theme::muted_style(),
        )));
    }
    lines
}

fn installed_lines(state: &ChatState, body_h: u16) -> Vec<Line<'static>> {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let mut lines = Vec::new();

    if state.plugin_loading {
        lines.push(Line::from(Span::styled(
            "  Loading…",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }
    if let Some(msg) = &state.plugin_message {
        lines.push(Line::from(Span::styled(
            format!("  ℹ {}", msg),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
        )));
    }
    if state.plugin_installed.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  No plugins installed.",
            crate::ui::themes::theme::muted_style(),
        )));
        lines.push(Line::from(Span::styled(
            "  Install from the Discover tab, or /plugin install <source>.",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }

    for (i, p) in state.plugin_installed.iter().enumerate() {
        if lines.len() >= body_h.saturating_sub(2) as usize {
            break;
        }
        let selected = i == state.plugin_index;
        let style = row_style(i, state.plugin_index);
        lines.push(Line::from(vec![
            Span::raw("  "),
            plugin_status_icon(p.entry.enabled),
            Span::styled(
                format!(
                    "{:<22}",
                    crate::ui::utils::text::truncate_display(&p.entry.name, 22)
                ),
                style,
            ),
            Span::styled(
                format!(
                    " {:<8}",
                    crate::ui::utils::text::truncate_display(&p.entry.install_type, 8)
                ),
                if selected {
                    style
                } else {
                    Style::default()
                        .fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle)
                },
            ),
            // 范围徽标（对标 Claude Code 的 [user]/[project] 标注）
            Span::styled(
                format!(" [{:<7}]", p.entry.scope),
                // 范围徽标：user 取 secondary，其余取 subtle，均随主题。
                Style::default().fg(if p.entry.scope == "user" {
                    crate::ui::themes::theme::ThemeManager::current_theme().secondary
                } else {
                    crate::ui::themes::theme::ThemeManager::current_theme().subtle
                }),
            ),
            Span::styled(
                format!(
                    " {}",
                    crate::ui::utils::text::truncate_display(&p.entry.source, 32)
                ),
                crate::ui::themes::theme::muted_style(),
            ),
        ]));
    }
    lines
}

/// 插件详情页（对标 Claude Code Enter 进详情：版本/作者/来源/安装入口）
fn detail_lines(state: &ChatState, _body_h: u16) -> Vec<Line<'static>> {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let mut lines = Vec::new();
    let Some((marketplace, p)) = &state.plugin_detail else {
        return lines;
    };

    lines.push(Line::from(Span::styled(
        format!("  {}", p.name),
        Style::default()
            .fg(crate::ui::themes::theme::ThemeManager::current_theme().foreground)
            .add_modifier(Modifier::BOLD),
    )));
    let mut meta: Vec<String> = Vec::new();
    if !p.version.is_empty() {
        meta.push(format!("v{}", p.version));
    }
    if !p.author.is_empty() {
        meta.push(format!("by {}", p.author));
    }
    meta.push(format!("from {}", marketplace));
    lines.push(Line::from(Span::styled(
        format!("  {}", meta.join(" · ")),
        Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle),
    )));

    if !p.description.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("  {}", p.description),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("  Source: {}", p.source),
        crate::ui::themes::theme::muted_style(),
    )));
    if !p.homepage.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  Homepage: {}", p.homepage),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
        )));
    }
    if let Some(r) = p.source_ref.as_deref().filter(|r| !r.trim().is_empty()) {
        lines.push(Line::from(Span::styled(
            format!("  Ref: {}", r),
            crate::ui::themes::theme::muted_style(),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Press Enter to install — choose U (user, all projects) or P (this project)",
        Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().warning),
    )));
    lines
}

fn marketplaces_lines(state: &ChatState, body_h: u16) -> Vec<Line<'static>> {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let mut lines = Vec::new();

    if state.plugin_loading {
        lines.push(Line::from(Span::styled(
            "  Loading…",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }
    if let Some(msg) = &state.plugin_message {
        lines.push(Line::from(Span::styled(
            format!("  ℹ {}", msg),
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
        )));
    }

    // 行 0 = Add marketplace…
    {
        let selected = state.plugin_index == 0;
        let style = row_style(0, if selected { 0 } else { usize::MAX });
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("＋ Add marketplace…".to_string(), style),
            Span::styled(
                "  (git URL / GitHub owner/repo / local path)",
                crate::ui::themes::theme::muted_style(),
            ),
        ]));
    }

    for (i, m) in state.plugin_marketplaces.iter().enumerate() {
        if lines.len() >= body_h.saturating_sub(2) as usize {
            break;
        }
        let row = i + 1;
        let selected = row == state.plugin_index;
        let style = row_style(row, if selected { row } else { usize::MAX });
        let count = state
            .plugin_marketplace_counts
            .get(&m.name)
            .copied()
            .unwrap_or(0);
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "●",
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().success),
            ),
            Span::styled(
                format!(
                    "{:<22}",
                    crate::ui::utils::text::truncate_display(&m.name, 22)
                ),
                style,
            ),
            Span::styled(
                format!(" {} plugins", count),
                crate::ui::themes::theme::muted_style(),
            ),
            Span::styled(
                format!(
                    " {}",
                    crate::ui::utils::text::truncate_display(&m.source, 36)
                ),
                if selected {
                    style
                } else {
                    Style::default()
                        .fg(crate::ui::themes::theme::ThemeManager::current_theme().subtle)
                },
            ),
        ]));
    }
    lines
}

/// 错误分类（对标 Claude Code PluginErrors.tsx 的错误类型 + 可重试性）
fn classify_plugin_error(err: &str) -> (&'static str, bool, Color) {
    let e = err.to_lowercase();
    // 错误徽标颜色取自当前主题：不可重试/严重 -> error，可重试 -> warning。
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();
    if e.contains("authentication")
        || e.contains("auth")
        || e.contains("permission denied (os") && e.contains("git")
    {
        ("git-auth", false, theme.error)
    } else if e.contains("timed out") || e.contains("timeout") {
        ("git-timeout", true, theme.warning)
    } else if e.contains("failed to connect") || e.contains("network") || e.contains("connection") {
        ("network", true, theme.warning)
    } else if e.contains("manifest") || e.contains("missing") {
        ("invalid-manifest", false, theme.error)
    } else {
        ("other", false, theme.error)
    }
}

fn errors_lines(state: &ChatState, body_h: u16) -> Vec<Line<'static>> {
    let _scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let mut lines = Vec::new();

    if state.plugin_loading {
        lines.push(Line::from(Span::styled(
            "  Loading…",
            crate::ui::themes::theme::muted_style(),
        )));
        return lines;
    }
    if state.plugin_errors.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  No plugin errors.",
            Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().success),
        )));
        return lines;
    }

    for (i, (name, err)) in state.plugin_errors.iter().enumerate() {
        if lines.len() >= body_h.saturating_sub(2) as usize {
            break;
        }
        let selected = i == state.plugin_index;
        let style = row_style(i, if selected { i } else { usize::MAX });
        let (kind, retryable, color) = classify_plugin_error(err);
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "",
                Style::default().fg(crate::ui::themes::theme::ThemeManager::current_theme().error),
            ),
            Span::styled(format!(" {} ", kind), Style::default().fg(color)),
            Span::styled(format!(" {}: ", name), style),
            Span::styled(
                crate::ui::utils::text::truncate_display(err, 48),
                Style::default()
                    .fg(crate::ui::themes::theme::ThemeManager::current_theme().warning),
            ),
            if retryable {
                Span::styled(
                    "  [R]",
                    Style::default()
                        .fg(crate::ui::themes::theme::ThemeManager::current_theme().primary),
                )
            } else {
                Span::raw("")
            },
        ]));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::themes::{Theme, ThemeManager};

    #[test]
    fn plugin_error_classes_use_custom_theme_without_losing_retry_semantics() {
        let mut theme = Theme::monokai();
        theme.error = Color::Rgb(31, 52, 73);
        theme.warning = Color::Rgb(94, 115, 136);
        theme.foreground = Color::Rgb(157, 178, 199);
        theme.selection_bg = Color::Rgb(220, 231, 242);
        ThemeManager::with_theme(&theme, || {
            for (message, kind, retryable, color) in [
                ("authentication failed", "git-auth", false, theme.error),
                ("operation timed out", "git-timeout", true, theme.warning),
                ("network unavailable", "network", true, theme.warning),
                ("invalid manifest", "invalid-manifest", false, theme.error),
                ("unknown failure", "other", false, theme.error),
            ] {
                assert_eq!(classify_plugin_error(message), (kind, retryable, color));
            }
            let tabs = tabs_line(PluginTab::Discover);
            assert_eq!(tabs.spans[1].style.fg, Some(theme.foreground));
            assert_eq!(tabs.spans[1].style.bg, Some(theme.selection_bg));
        });
    }
}
