//! 后台代理选择器与各类模态框（主题 / 状态 / 日志 / 错误浮层）的按键处理。
//!
use super::*;

/// 后台代理选择器的按键处理（对标 background agent selector）。
///
/// 返回 `true` 表示按键已被选择器消费，调用方应直接结束本次事件处理。
///
/// 「光标停在哪一行」（`bg_agent_selection`）与「正在看谁的输出」（`viewing_agent_task_id`）
/// 是分开的两件事：`Enter` 只切换后者，焦点留在原行，用户可以连着 ↑/↓ 逐个翻看；
/// `Esc` 只收起选择器，不改变当前正在看的详情。
pub(super) fn handle_bg_agent_selector_key(state: &mut ChatState, key: KeyEvent) -> bool {
    // 行数每帧都可能变（后台代理还在陆续启动），先按当前快照收敛焦点
    let task_ids: Vec<String> = state
        .background_agent_rows()
        .iter()
        .map(|info| info.task_id.clone())
        .collect();
    if task_ids.is_empty() {
        state.bg_agent_selection = None;
        return false;
    }
    let last_idx = task_ids.len(); // 索引 0 是 main 行，代理从 1 开始
    let selected = state.bg_agent_selection.unwrap_or(0).min(last_idx);

    match key.code {
        KeyCode::Up => {
            if selected == 0 {
                // 已在 main 行再往上 → 焦点还给输入框
                state.bg_agent_selection = None;
            } else {
                state.bg_agent_selection = Some(selected - 1);
            }
            true
        }
        KeyCode::Down => {
            state.bg_agent_selection = Some((selected + 1).min(last_idx));
            true
        }
        KeyCode::Enter => {
            if selected == 0 {
                state.exit_teammate_view();
            } else {
                let task_id = task_ids[selected - 1].clone();
                if state.viewing_agent_task_id.as_deref() == Some(task_id.as_str()) {
                    // 再按一次 Enter 收回主会话，跟参照实现的 toggle 语义一致
                    state.exit_teammate_view();
                } else {
                    state.enter_teammate_view(&task_id);
                }
            }
            true
        }
        KeyCode::Esc => {
            state.bg_agent_selection = None;
            true
        }
        _ => false,
    }
}

/// 状态弹窗（Settings）：↑↓ 选设置项、Enter 执行、Esc 关闭。
pub(crate) async fn handle_status_modal_key(
    state: &mut ChatState,
    key: KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Box<dyn std::error::Error>> {
    match key.code {
        KeyCode::Esc => {
            state.pop_modal();
        }
        KeyCode::Up => {
            let count = crate::ui::components::status_modal::settings_item_count();
            state.settings_selected_index = state
                .settings_selected_index
                .saturating_add(count)
                .saturating_sub(1)
                % count;
        }
        KeyCode::Down => {
            let count = crate::ui::components::status_modal::settings_item_count();
            state.settings_selected_index = (state.settings_selected_index + 1) % count;
        }
        KeyCode::Enter => {
            // Get the action for the selected setting and execute it
            if let Some(action) = crate::ui::components::status_modal::get_settings_action(state) {
                state.pop_modal();
                // Re-dispatch the action through execute_palette_action
                execute_palette_action(state, action, agent_tx).await?;
            }
        }
        _ => {}
    }
    Ok(true)
}

/// 日志/会话选择器：↑↓ 选择、输入过滤、Enter 恢复会话、Esc 关闭。
pub(crate) async fn handle_log_selector_key(
    state: &mut ChatState,
    key: KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Box<dyn std::error::Error>> {
    match key.code {
        KeyCode::Enter => {
            if crate::ui::services::session_list::invalidate_changed_directory(state)
                || state.log_selector_state.is_loading
            {
                return Ok(true);
            }

            // 走统一命令入口，保留流式中的排队保护，并复用 /chat resume 的状态清理。
            if let Some(session) = state.log_selector_state.get_selected_session() {
                let command = format!("/chat resume {}", session.id);
                state.pop_modal();
                crate::ui::app::logic::enqueue_user_message(state, command, agent_tx).await?;
            }
        }
        KeyCode::Esc => {
            state.pop_modal();
        }
        KeyCode::Up => {
            if !state.log_selector_state.is_loading {
                state.log_selector_state.select_prev();
            }
        }
        KeyCode::Down => {
            if !state.log_selector_state.is_loading {
                state.log_selector_state.select_next();
            }
        }
        KeyCode::Char(_)
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {}
        KeyCode::Char('/') => {
            if !state.log_selector_state.is_loading {
                // Focus search
                state.log_selector_state.search_query.clear();
            }
        }
        KeyCode::Backspace => {
            if !state.log_selector_state.is_loading {
                state.log_selector_state.search_query.pop();
                state.log_selector_state.selected_index = 0;
            }
        }
        KeyCode::Char(c) => {
            if !state.log_selector_state.is_loading {
                state.log_selector_state.search_query.push(c);
                state.log_selector_state.selected_index = 0;
            }
        }
        _ => {}
    }
    // 未匹配也消费：选择器是模态，键不该漏到下面的输入框。
    Ok(true)
}

/// 重发最近一条用户消息。
///
/// 只在**当前回合确实失败**时返回 `Some`：一个正常收尾的会话里按 Esc 不该凭空
/// 多出一条消息。`last_turn_failed` 由 `handle_error_message` 置位，由
/// `handle_done_message` 和真正发起新回合时清掉，所以它同时也是"当前输入框是空的
/// 且没有别的理由不发消息"这一约束的判据。
pub(crate) async fn retry_last_user_message(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if !state.last_turn_failed || state.pending_session_restore.is_some() {
        return Ok(false);
    }
    let Some(last_user) = state
        .chat_history
        .iter()
        .rev()
        .find(|e| e.entry_type == ChatEntryType::User)
    else {
        // 失败回合之前没有用户消息（例如恢复出来的半截会话）：没有可重发的内容，
        // 但要把状态清掉，否则 Esc 会永远卡在这个分支里。
        state.last_turn_failed = false;
        return Ok(false);
    };
    let input = crate::types::UserInput {
        text: last_user.content.clone(),
        images: last_user.images.clone(),
        intent: last_user.input_intent,
    };
    crate::ui::app::logic::enqueue_user_input(state, input, agent_tx).await?;
    Ok(true)
}

/// 主题选择器：↑↓ 导航（实时预览）、Enter 应用、Esc 取消。
///
/// 从 `handle_overlay_input` 抽出来的独立处理器：模态的按键处理应当住在
/// `modal_input::handle_modal_key` 那张表里，而不是散落在阶梯的中段。
pub(crate) fn handle_theme_picker_key(state: &mut ChatState, key: KeyEvent) -> bool {
    let themes = crate::ui::components::highlight::theme_picker::available_themes();
    let count = themes.len();
    let prev_index = state.selected_theme_index;
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            state.selected_theme_index = if state.selected_theme_index == 0 {
                count.saturating_sub(1)
            } else {
                state.selected_theme_index - 1
            };
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.selected_theme_index = (state.selected_theme_index + 1) % count.max(1);
        }
        KeyCode::Enter => {
            let name = themes
                .get(state.selected_theme_index)
                .map(|t| t.name.clone())
                .unwrap_or_default();
            if state.set_theme(&name) {
                state.current_status_line = Some(format!("Theme: {}", name));
            }
            state.pop_modal();
            return true;
        }
        KeyCode::Esc => {
            // 取消：恢复进入 picker 前的主题
            if let Some(crate::ui::state::modal::Modal::ThemePicker { prev_theme }) =
                state.pop_modal()
            {
                if let Some(prev) = prev_theme {
                    state.set_theme(&prev);
                }
            }
            return true;
        }
        _ => {}
    }
    // 实时预览：光标移动即切换主题
    if prev_index != state.selected_theme_index {
        if let Some(t) = themes.get(state.selected_theme_index) {
            state.set_theme(&t.name);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::components::log_selector::LogSessionEntry;

    fn browser_fixture() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.set_input_text("untouched draft");
        state.open_log_selector();
        state.log_selector_state.set_sessions(
            [
                ("other", "Other"),
                ("first", "jk first"),
                ("second", "jk second"),
            ]
            .into_iter()
            .map(|(id, title)| LogSessionEntry {
                id: id.to_string(),
                title: title.to_string(),
                created_at: String::new(),
                message_count: 1,
                preview: String::new(),
            })
            .collect(),
        );
        state
    }

    #[tokio::test]
    async fn log_selector_types_jk_and_navigates_filtered_rows_with_arrows() {
        let mut state = browser_fixture();
        let (tx, mut rx) = mpsc::channel(1);

        for (character, query) in [('j', "j"), ('k', "jk")] {
            super::super::handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("search character should be handled");
            assert_eq!(state.log_selector_state.search_query, query);
            assert_eq!(state.log_selector_state.selected_index, 0);
            assert_eq!(
                state
                    .log_selector_state
                    .get_selected_session()
                    .map(|s| s.id.as_str()),
                Some("first")
            );
        }

        for (key, expected) in [
            (KeyCode::Down, "second"),
            (KeyCode::Down, "first"),
            (KeyCode::Up, "second"),
        ] {
            super::super::handle_key_event(
                &mut state,
                KeyEvent::new(key, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("arrow should navigate filtered sessions");
            assert_eq!(state.log_selector_state.search_query, "jk");
            assert_eq!(
                state
                    .log_selector_state
                    .get_selected_session()
                    .map(|s| s.id.as_str()),
                Some(expected)
            );
        }
        assert_eq!(state.input, "untouched draft");
        assert!(rx.try_recv().is_err());
        assert!(state.pending_user_messages.is_empty());
    }

    #[tokio::test]
    async fn log_selector_ignores_unbound_shortcuts_without_changing_search() {
        let mut state = browser_fixture();
        state.log_selector_state.search_query = "jk".to_string();
        state.log_selector_state.selected_index = 1;
        let (tx, mut rx) = mpsc::channel(1);

        let key_for_modifier = |modifier| {
            (b'a'..=b'z')
                .map(char::from)
                .map(|character| KeyEvent::new(KeyCode::Char(character), modifier))
                .find(|key| crate::ui::events::keymap::binding_for(key).is_none())
                .expect("每种修饰键都应有未绑定字母供 modal 处理")
        };
        for key in [
            key_for_modifier(KeyModifiers::CONTROL),
            key_for_modifier(KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT),
        ] {
            assert!(crate::ui::events::keymap::binding_for(&key).is_none());
            super::super::handle_key_event(&mut state, key, &tx, None)
                .await
                .expect("unbound shortcut should be consumed by the selector");
            assert_eq!(state.log_selector_state.search_query, "jk", "{key:?}");
            assert_eq!(state.log_selector_state.selected_index, 1, "{key:?}");
            assert_eq!(state.input, "untouched draft");
        }
        assert!(rx.try_recv().is_err());
        assert!(state.pending_user_messages.is_empty());
    }

    #[tokio::test]
    async fn log_selector_blocks_bound_draft_transfer_without_redirecting_input() {
        use crate::ui::events::keymap::{binding_for, GlobalBinding};
        use crate::ui::state::modal::Modal;

        let mut state = browser_fixture();
        state.log_selector_state.search_query = "jk".to_string();
        state.log_selector_state.selected_index = 1;
        state.subagent_input_target = Some("child".to_string());
        let (tx, mut rx) = mpsc::channel(1);
        let key = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert_eq!(binding_for(&key), Some(GlobalBinding::DraftToMain));

        super::super::handle_key_event(&mut state, key, &tx, None)
            .await
            .expect("selector should block draft transfer");

        assert_eq!(state.top_modal(), Some(&Modal::LogSelector));
        assert_eq!(state.log_selector_state.search_query, "jk");
        assert_eq!(state.log_selector_state.selected_index, 1);
        assert_eq!(state.input, "untouched draft");
        assert_eq!(state.input_draft_target(), Some("child"));
        assert!(state.pending_user_messages.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn log_selector_accepts_plain_shifted_and_unicode_search_text() {
        let mut state = browser_fixture();
        let (tx, mut rx) = mpsc::channel(1);
        for (character, modifiers, expected) in [
            ('j', KeyModifiers::NONE, "j"),
            ('K', KeyModifiers::SHIFT, "jK"),
            ('检', KeyModifiers::NONE, "jK检"),
        ] {
            super::super::handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Char(character), modifiers),
                &tx,
                None,
            )
            .await
            .expect("printable text should reach the search query");
            assert_eq!(state.log_selector_state.search_query, expected);
            assert_eq!(state.log_selector_state.selected_index, 0);
        }
        assert_eq!(state.input, "untouched draft");
        assert!(rx.try_recv().is_err());
        assert!(state.pending_user_messages.is_empty());
    }

    #[tokio::test]
    async fn log_selector_loading_blocks_search_and_navigation_but_allows_escape() {
        let mut state = browser_fixture();
        state.log_selector_state.begin_loading();
        let (tx, mut rx) = mpsc::channel(1);

        for code in [
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Down,
            KeyCode::Enter,
        ] {
            super::super::handle_key_event(
                &mut state,
                KeyEvent::new(code, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("loading selector should consume input");
            assert!(state.log_selector_state.search_query.is_empty());
            assert_eq!(state.log_selector_state.selected_index, 0);
            assert_eq!(
                state.top_modal(),
                Some(&crate::ui::state::modal::Modal::LogSelector)
            );
        }

        super::super::handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .expect("Escape should close the loading selector");
        assert_ne!(
            state.top_modal(),
            Some(&crate::ui::state::modal::Modal::LogSelector)
        );
        assert_eq!(state.input, "untouched draft");
        assert!(rx.try_recv().is_err());
        assert!(state.pending_user_messages.is_empty());
    }
}
