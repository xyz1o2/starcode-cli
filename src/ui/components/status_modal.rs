use crate::ui::state::ChatState;
use crate::ui::utils::status::{
    approval_mode_label, current_model_display, current_provider_display,
};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame,
};

fn requested_context_selection(
    state: &ChatState,
) -> Option<crate::core::context_policy::ContextWindowSelection> {
    state
        .requested_runtime_settings
        .as_ref()
        .map(|settings| settings.context_window)
        .or_else(|| {
            state
                .confirmed_runtime_settings
                .as_ref()
                .map(|snapshot| snapshot.requested.context_window)
        })
}

fn context_window_value(state: &ChatState) -> String {
    let requested = requested_context_selection(state)
        .map(crate::core::context_policy::ContextWindowSelection::display)
        .unwrap_or_else(|| "Waiting for worker".to_string());
    let Some(policy) = state
        .confirmed_runtime_settings
        .as_ref()
        .map(|snapshot| &snapshot.active.context_policy)
    else {
        return requested;
    };
    let active = crate::core::context_policy::format_context_window(policy.effective_tokens);
    if policy.selection == requested_context_selection(state).unwrap_or_default()
        && policy.nominal_tokens == policy.effective_tokens
    {
        active
    } else {
        format!("{} requested · {} active", requested, active)
    }
}

fn setting_outcome_label(
    outcome: crate::core::context_policy::RuntimeSettingOutcome,
) -> &'static str {
    match outcome {
        crate::core::context_policy::RuntimeSettingOutcome::Applied => "Applied",
        crate::core::context_policy::RuntimeSettingOutcome::Degraded => "Applied with limits",
        crate::core::context_policy::RuntimeSettingOutcome::Rejected => "Rejected",
        crate::core::context_policy::RuntimeSettingOutcome::Failed => "Failed",
        crate::core::context_policy::RuntimeSettingOutcome::Superseded => "Superseded",
    }
}

fn context_window_detail_lines(state: &ChatState) -> Vec<Line<'static>> {
    let theme = state.theme_manager.current();
    let requested = requested_context_selection(state)
        .map(crate::core::context_policy::ContextWindowSelection::display)
        .unwrap_or_else(|| "Waiting for worker".to_string());
    let mut lines = vec![
        Line::from(Span::styled(
            "Context Window",
            Style::default().fg(theme.info).add_modifier(Modifier::BOLD),
        )),
        Line::default(),
        Line::from(Span::styled(
            format!("Requested: {}", requested),
            Style::default().fg(theme.foreground),
        )),
    ];

    if let Some(pending) = state
        .pending_runtime_settings
        .iter()
        .rev()
        .find(|mutation| mutation.context_window.is_some())
    {
        let selection = pending
            .context_window
            .map(crate::core::context_policy::ContextWindowSelection::display)
            .unwrap_or_else(|| "unchanged".to_string());
        lines.push(Line::from(Span::styled(
            format!("Pending #{}: {}", pending.ui_revision, selection),
            Style::default().fg(theme.warning),
        )));
    }

    if let Some(snapshot) = state.confirmed_runtime_settings.as_ref() {
        let policy = &snapshot.active.context_policy;
        let active = crate::core::context_policy::format_context_window(policy.effective_tokens);
        lines.push(Line::from(Span::styled(
            format!("Active: {} ({})", active, policy.source.label()),
            Style::default().fg(theme.foreground),
        )));
        if policy.nominal_tokens != policy.effective_tokens {
            lines.push(Line::from(Span::styled(
                format!(
                    "Selected capacity: {}",
                    crate::core::context_policy::format_context_window(policy.nominal_tokens)
                ),
                Style::default().fg(theme.warning),
            )));
        }
    }

    if let Some(acknowledgement) = state.last_runtime_settings_ack.as_ref() {
        lines.push(Line::from(Span::styled(
            format!(
                "Last result: {}",
                setting_outcome_label(acknowledgement.outcome)
            ),
            Style::default().fg(theme.subtle),
        )));
        if let Some(reason) = acknowledgement.reason.as_deref().or(acknowledgement
            .snapshot
            .active
            .context_policy
            .reason
            .as_deref())
        {
            lines.push(Line::from(Span::styled(
                reason.to_string(),
                Style::default().fg(theme.warning),
            )));
        }
    }

    if let Some(persistence) = state.runtime_settings_persistence.as_ref() {
        let label = match persistence {
            crate::ui::state::store::RuntimeSettingsPersistence::Pending { ui_revision } => {
                format!("Settings file: saving #{}", ui_revision)
            }
            crate::ui::state::store::RuntimeSettingsPersistence::Saved { ui_revision } => {
                format!("Settings file: saved #{}", ui_revision)
            }
            crate::ui::state::store::RuntimeSettingsPersistence::Failed {
                ui_revision,
                reason,
            } => format!("Settings file: failed #{} · {}", ui_revision, reason),
        };
        lines.push(Line::from(Span::styled(
            label,
            crate::ui::themes::theme::muted_style(),
        )));
    }

    lines.extend([
        Line::default(),
        Line::from(Span::styled(
            "Auto follows provider/model capability. Custom values stay exact.",
            Style::default().fg(theme.subtle),
        )),
        Line::default(),
        Line::from(Span::styled(
            "Enter to change | Esc to close",
            crate::ui::themes::theme::muted_style(),
        )),
    ]);
    lines
}

/// Returns the number of setting items (for navigation bounds).
pub fn settings_item_count() -> usize {
    SETTING_ITEMS.len()
}

/// A setting item in the interactive settings panel.
struct SettingItem {
    id: &'static str,
    label: &'static str,
    get_value: fn(&ChatState) -> String,
    description: &'static str,
}

const SETTING_ITEMS: &[SettingItem] = &[
    SettingItem {
        id: "model",
        label: "Model",
        get_value: |s| current_model_display(s),
        description: "Switch the AI model used for responses",
    },
    SettingItem {
        id: "provider",
        label: "Provider",
        get_value: |s| current_provider_display(s),
        description: "Switch the AI provider (OpenAI, Anthropic, etc.)",
    },
    SettingItem {
        id: "approval",
        label: "Approval Mode",
        get_value: |s| approval_mode_label(&s.approval_mode).to_string(),
        description: "Auto: an AI classifier reviews each action\nDefault: confirm dangerous ops\nPlan: require approval for all edits\nBypass: auto-approve everything",
    },
    SettingItem {
        id: "thinking",
        label: "Thinking Effort",
        get_value: |s| {
            let cap = crate::core::config::models::thinking_capability(&s.current_model);
            match cap {
                crate::core::config::models::ThinkingCapability::Binary => {
                    match s.thinking_effort {
                        crate::types::ThinkingEffort::Off => "Off".to_string(),
                        _ => "On".to_string(),
                    }
                }
                _ => format!("{:?}", s.thinking_effort),
            }
        },
        description: "Controls reasoning depth.\nAuto chooses per request; Max is explicit.\nOff, Low, Medium, High, Xhigh, Max\n(extended levels fall back when unsupported)",
    },
    SettingItem {
        id: "context_window",
        label: "Context Window",
        get_value: context_window_value,
        description: "Choose Auto or an exact capacity; worker confirmation reports the active provider limit.",
    },
    SettingItem {
        id: "theme",
        label: "Theme",
        get_value: |_| "Current".to_string(),
        description: "Change the UI color theme",
    },
    SettingItem {
        id: "output_style",
        label: "Output Style",
        get_value: |_s| {
            crate::core::config::settings_manager::SettingsManager::new()
                .ok()
                .and_then(|_| Some("default".to_string()))
                .unwrap_or_else(|| "default".to_string())
        },
        description: "Default: standard output\nConcise: minimal explanations\nVerbose: detailed output",
    },
    SettingItem {
        id: "vim_mode",
        label: "Vim Mode",
        get_value: |s| if s.vim_enabled { "ON".to_string() } else { "OFF".to_string() },
        description: "Toggle vim keybindings for the input area",
    },
    SettingItem {
        id: "mouse_capture",
        label: "Mouse Capture",
        get_value: |s| {
            if s.mouse_capture_enabled {
                "ON".to_string()
            } else {
                "OFF".to_string()
            }
        },
        description: "On: wheel scrolls the chat directly,\nterminal text selection is unavailable.\nOff: terminal selection works again,\nwheel arrives as arrow keys.",
    },
    SettingItem {
        id: "language",
        label: "Language",
        get_value: |_| "auto".to_string(),
        description: "Change the UI language (en-US, zh-CN, auto)",
    },
    SettingItem {
        id: "colorblind",
        label: "Colorblind Mode",
        get_value: |s| if s.colorblind_mode { "ON".to_string() } else { "OFF".to_string() },
        description: "Add shape indicators alongside colors for accessibility",
    },
];

fn build_setting_lines(state: &ChatState, selected: usize) -> Vec<ListItem<'static>> {
    let theme = state.theme_manager.current();
    SETTING_ITEMS
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let value = (item.get_value)(state);
            let is_selected = i == selected;
            let style = if is_selected {
                Style::default()
                    .fg(theme.foreground)
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.foreground)
            };
            let line = Line::from(vec![
                Span::styled(format!("{:<18}", item.label), style),
                Span::styled(
                    value,
                    style.fg(if is_selected {
                        theme.foreground
                    } else {
                        theme.subtle
                    }),
                ),
            ]);
            ListItem::new(line)
        })
        .collect()
}

fn build_detail_lines(state: &ChatState, selected: usize) -> Vec<Line<'static>> {
    let theme = state.theme_manager.current();
    if selected >= SETTING_ITEMS.len() {
        return vec![];
    }
    let item = &SETTING_ITEMS[selected];
    if item.id == "context_window" {
        return context_window_detail_lines(state);
    }
    let value = (item.get_value)(state);
    vec![
        Line::from(Span::styled(
            item.label,
            Style::default().fg(theme.info).add_modifier(Modifier::BOLD),
        )),
        Line::default(),
        Line::from(Span::styled(
            format!("Current: {}", value),
            Style::default().fg(theme.foreground),
        )),
        Line::default(),
        Line::from(Span::styled(
            item.description,
            Style::default().fg(theme.subtle),
        )),
        Line::default(),
        Line::from(Span::styled(
            "Enter to change | Esc to close",
            crate::ui::themes::theme::muted_style(),
        )),
    ]
}

/// 画设置弹窗。
///
/// 调用方（`app::draw_ui`）只在这个弹窗位于模态栈顶时调用 —— 「开没开」由栈
/// 表达。曾经这里还有一道 `if !state.show_status_modal { return; }`，而那个 flag
/// 全仓库只被赋 `false`：按键侧照常消费 Esc/↑/↓/Enter，渲染侧却什么都不画，
/// 于是「看不见的窗口把按键全吃掉」。
pub fn render_status_modal(f: &mut Frame, area: Rect, state: &ChatState) {
    let theme = state.theme_manager.current();
    let _scope = crate::ui::themes::ThemeManager::enter_theme(theme);
    let area = centered_rect(70, 50, area);
    let block = Block::default()
        .style(Style::default().fg(theme.foreground).bg(theme.background))
        .title(" Settings ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.info));

    f.render_widget(Clear, area);
    f.render_widget(block.clone(), area);

    let inner_area = block.inner(area);
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(inner_area);

    // Left panel: settings list
    let items = build_setting_lines(state, state.settings_selected_index);
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(crate::ui::themes::theme::muted_style()),
        )
        .highlight_style(Style::default().fg(theme.foreground).bg(theme.selection_bg));

    let mut list_state = ListState::default();
    list_state.select(Some(state.settings_selected_index));
    f.render_stateful_widget(list, chunks[0], &mut list_state);

    // Right panel: detail view
    let detail_lines = build_detail_lines(state, state.settings_selected_index);
    let detail = Paragraph::new(detail_lines).block(Block::default());
    f.render_widget(detail, chunks[1]);
}

/// Returns the palette action for the currently selected setting, if any.
pub fn get_settings_action(state: &ChatState) -> Option<crate::ui::state::palette::PaletteAction> {
    if state.settings_selected_index >= SETTING_ITEMS.len() {
        return None;
    }
    let item = &SETTING_ITEMS[state.settings_selected_index];
    match item.id {
        "model" => Some(crate::ui::state::palette::PaletteAction::ShowModelMenu),
        "provider" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::Provider,
        )),
        "approval" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::AgentMode,
        )),
        "thinking" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::ThinkingEffort,
        )),
        "context_window" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::ContextWindow,
        )),
        "theme" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::Theme,
        )),
        "output_style" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::OutputStyle,
        )),
        "vim_mode" => Some(crate::ui::state::palette::PaletteAction::ToggleVimMode),
        "mouse_capture" => Some(crate::ui::state::palette::PaletteAction::ToggleMouseCapture),
        "colorblind" => Some(crate::ui::state::palette::PaletteAction::ToggleColorblindMode),
        "language" => Some(crate::ui::state::palette::PaletteAction::Navigate(
            crate::ui::state::palette::PaletteMode::Language,
        )),
        _ => None,
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::themes::{Theme, ThemeManager};
    use ratatui::{backend::TestBackend, style::Color, Terminal};

    #[test]
    fn settings_use_state_theme_for_body_and_selection() {
        let mut state = ChatState::test_fixture();
        state.settings_selected_index = 0;
        let theme = state.theme_manager.current_mut();
        theme.foreground = Color::Rgb(12, 34, 56);
        theme.selection_bg = Color::Rgb(178, 190, 212);
        theme.info = Color::Rgb(67, 89, 101);
        let theme = theme.clone();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        // 外层主题故意不同，直接绘制仍应优先使用 state 自己的调色板。
        ThemeManager::with_theme(&Theme::monokai(), || {
            terminal
                .draw(|f| render_status_modal(f, f.area(), &state))
                .unwrap();
        });
        let buffer = terminal.backend().buffer();
        let find = |label: &str| {
            for y in 0..40 {
                let row: String = (0..120).map(|x| buffer[(x, y)].symbol()).collect();
                if let Some(x) = row.find(label) {
                    return &buffer[(row[..x].chars().count() as u16, y)];
                }
            }
            panic!("未找到设置项 {label}");
        };
        let selected = find("Model");
        assert_eq!(selected.fg, theme.foreground);
        assert_eq!(selected.bg, theme.selection_bg);
        assert_eq!(find("Provider").fg, theme.foreground);
        assert_eq!(find("Settings").fg, theme.info);
        assert_eq!(
            build_detail_lines(&state, 0)[2].spans[0].style.fg,
            Some(theme.foreground)
        );
    }
}
