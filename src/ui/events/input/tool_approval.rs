//! 工具调用的审批（确认 / 拒绝 / 反馈）。
//!
use super::*;
use crate::core::i18n;
use crate::types::ConfirmationOutcomeState as OutState;

/// 当前等待回答的确认卡是否是一次性确认（敏感文件门闸命中）。
///
/// 一次性确认只提供「允许一次 / 拒绝」两个选项，由运行时在确认卡上
/// 填入的 `presentation.one_shot_only` 决定，不靠匹配提示文字。
fn pending_confirmation_is_one_shot(state: &ChatState) -> bool {
    state
        .pending_confirmation_entry_idx
        .and_then(|idx| state.chat_history.get(idx))
        .and_then(|entry| entry.confirmation.as_ref())
        .is_some_and(|conf| conf.presentation.one_shot_only)
}

/// 把选中项归一到当前卡实际提供的选项：一次性卡只有 1（允许一次）和 2（拒绝），
/// 其余取值一律落到 2，绝不产生「本会话允许」「总是允许」。
fn effective_permission_choice(choice: usize, one_shot: bool) -> usize {
    if !one_shot {
        return choice;
    }
    match choice {
        1 => 1,
        _ => 2,
    }
}

/// 只有请求成功送进运行时后才收起卡片，发送失败保留选择与反馈以便重试。
async fn submit_permission_choice(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    id: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let one_shot = pending_confirmation_is_one_shot(state);
    let choice = effective_permission_choice(state.pending_confirmation_choice, one_shot);
    let (outcome, label, outcome_state) = match choice {
        1 => (
            crate::types::ToolConfirmationOutcome::ProceedOnce,
            i18n::t1("ui.confirm.outcome.once"),
            OutState::AllowedOnce,
        ),
        2 if one_shot => (
            crate::types::ToolConfirmationOutcome::Cancel,
            i18n::t1("ui.confirm.option.deny"),
            OutState::Rejected,
        ),
        2 => (
            crate::types::ToolConfirmationOutcome::AllowSession,
            i18n::t1("ui.confirm.outcome.session"),
            OutState::AllowedSession,
        ),
        3 => (
            crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave,
            i18n::t1("ui.confirm.outcome.persisting"),
            OutState::Persisting,
        ),
        _ => (
            crate::types::ToolConfirmationOutcome::Cancel,
            i18n::t1("ui.confirm.option.deny"),
            OutState::Rejected,
        ),
    };
    let feedback = (!state.pending_confirmation_feedback.is_empty())
        .then(|| state.pending_confirmation_feedback.clone());
    agent_tx
        .send(AgentRequest::ConfirmTool {
            tool_call_id: id,
            outcome,
            feedback,
        })
        .await?;
    if let Some(idx) = state.pending_confirmation_entry_idx {
        if let Some(confirmation) = state
            .chat_history
            .get_mut(idx)
            .and_then(|entry| entry.confirmation.as_mut())
        {
            confirmation.outcome = Some(label);
            confirmation.outcome_state = outcome_state;
        }
        state.rendered_cache.remove(&idx);
        state.virtual_list.mark_dirty(idx);
    }
    state.show_permission_explanation = false;
    state.show_permission_debug = false;
    state.clear_pending_confirmation();
    Ok(())
}

/// 工具审批（AskUserQuestion / 权限确认）与权限说明、权限调试面板。
///
/// 只处理 [`KeyContext::ToolConfirmation`]：这个上下文本身就意味着「模态栈空、
/// 没有行内确认」，因此这里不必再重复判断，也就不存在「漏写一个守卫就穿透」
/// 的可能（那正是 `has_overlay_active()` 时代的毛病）。
///
/// 主题选择器、状态弹窗、任务面板都已在自己的分发表项里，不再经过本函数。
pub(super) async fn handle_tool_approval(
    state: &mut ChatState,
    key: KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if state.is_awaiting_confirmation {
        if super::handle_paste(state, key).await? {
            return Ok(true);
        }
        if key.code == KeyCode::Enter && state.pending_clipboard_read.is_some() {
            return Ok(true);
        }
        if let Some(id) = state.pending_tool_call_id.clone() {
            let is_ask = state
                .pending_confirmation_entry_idx
                .and_then(|idx| state.chat_history.get(idx))
                .and_then(|entry| entry.confirmation.as_ref())
                .map(|conf| {
                    matches!(
                        conf.operation_type,
                        crate::types::ConfirmationType::AskUserQuestion
                    )
                })
                .unwrap_or(false);

            if is_ask {
                handle_ask_user_question_input(key, state, agent_tx, &id).await?;
            } else if state.confirmation_feedback_mode {
                // Feedback input mode: Tab back to options, Enter submits with feedback
                match key.code {
                    KeyCode::Tab => {
                        state.confirmation_feedback_mode = false;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Esc => {
                        state.confirmation_feedback_mode = false;
                        state.pending_confirmation_feedback.clear();
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Backspace => {
                        state.pending_confirmation_feedback.pop();
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Enter => {
                        submit_permission_choice(state, agent_tx, id).await?;
                    }
                    KeyCode::Char(ch)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        state.pending_confirmation_feedback.push(ch);
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    _ => {}
                }
            } else {
                // 一次性确认只有两个选项：数字键 3/4 不生效，上下键在 1/2 间循环。
                let one_shot = pending_confirmation_is_one_shot(state);
                let max_choice = if one_shot { 2 } else { 4 };
                match key.code {
                    // Tab: 切换到反馈输入模式（"Tab to provide feedback"）
                    KeyCode::Tab => {
                        state.confirmation_feedback_mode = true;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    // 输入区的模式切换键不能批准当前请求；批准统一由 Enter 提交。
                    KeyCode::BackTab => {}
                    // Ctrl+E: 切换权限解释区 / Ctrl+D: 切换 debug 详情
                    KeyCode::Char('e') | KeyCode::Char('E')
                        if key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        state.show_permission_explanation = !state.show_permission_explanation;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    // 权限调试面板。绑 Ctrl+Shift+D 而不是 Ctrl+D —— Ctrl+D 现在唯一表示
                    // 「退出」（见本文件上方的 Ctrl+D 分支），同一个键挂三种语义必然打架。
                    KeyCode::Char('d') | KeyCode::Char('D')
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        state.show_permission_debug = !state.show_permission_debug;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Char('1' | 'y' | 'Y') => {
                        state.pending_confirmation_choice = 1;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    // 一次性确认的选项 2 是「拒绝」（键 's' 不再对应任何选项）。
                    KeyCode::Char('2') => {
                        state.pending_confirmation_choice = 2;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Char('s' | 'S') if !one_shot => {
                        state.pending_confirmation_choice = 2;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Char('3' | 'a' | 'A') if !one_shot => {
                        state.pending_confirmation_choice = 3;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Char('4' | 'd' | 'D' | 'n' | 'N') if !one_shot => {
                        state.pending_confirmation_choice = 4;
                        if let Some(idx) = state.pending_confirmation_entry_idx {
                            state.rendered_cache.remove(&idx);
                        }
                    }
                    KeyCode::Esc => {
                        // Esc 一律表示拒绝；一次性确认的拒绝项是 2。
                        state.pending_confirmation_choice = max_choice;
                        submit_permission_choice(state, agent_tx, id).await?;
                    }
                    KeyCode::Up => {
                        if state.pending_confirmation_choice > 1 {
                            state.pending_confirmation_choice -= 1;
                            if let Some(idx) = state.pending_confirmation_entry_idx {
                                state.rendered_cache.remove(&idx);
                            }
                        } else if one_shot {
                            // 一次性确认只有两项：向上越过第 1 项回到第 2 项（拒绝）。
                            state.pending_confirmation_choice = max_choice;
                            if let Some(idx) = state.pending_confirmation_entry_idx {
                                state.rendered_cache.remove(&idx);
                            }
                        }
                    }
                    KeyCode::Down => {
                        if state.pending_confirmation_choice < max_choice {
                            state.pending_confirmation_choice += 1;
                            if let Some(idx) = state.pending_confirmation_entry_idx {
                                state.rendered_cache.remove(&idx);
                            }
                        } else if one_shot {
                            // 一次性确认：向下越过第 2 项回到第 1 项（允许一次）。
                            state.pending_confirmation_choice = 1;
                            if let Some(idx) = state.pending_confirmation_entry_idx {
                                state.rendered_cache.remove(&idx);
                            }
                        }
                    }
                    KeyCode::Enter => {
                        submit_permission_choice(state, agent_tx, id).await?;
                    }
                    _ => {}
                }
            }
        } else {
            // 没有可回答的 id 却还挂着等待态：这是状态已经错乱的表现，
            // 只翻一个标志位会把 `pending_*` 留在半清不楚的状态上。
            state.clear_pending_confirmation();
        }
        return Ok(true);
    }

    Ok(false)
}

/// 任务面板（常驻）：编辑、上下移动、状态切换、层级调整。
///
/// 由 [`handle_key_event`] 的上下文分发表在 `KeyContext::TaskPanel` 时调用。
/// 面板只吃 Ctrl/Alt 组合键与 ↑/↓/Enter，普通字符落到输入框 —— 这条规则现在
/// 由 `KeyContext` 表达，不再需要各处手写 `&& !modal_open` 守卫。
pub(crate) fn handle_task_panel_key(state: &mut ChatState, key: KeyEvent) -> bool {
    if state.task_panel.is_editing() {
        state.task_panel.handle_edit_input(key);
        return true;
    }

    if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL) {
        state
            .task_panel
            .enter_edit_mode(crate::ui::components::task_panel::EditMode::Title);
        return true;
    }

    // 与权限调试面板一致：Ctrl+D 归「退出」，任务描述编辑改用 Ctrl+Shift+D。
    if key.code == KeyCode::Char('d')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && key.modifiers.contains(KeyModifiers::SHIFT)
    {
        state
            .task_panel
            .enter_edit_mode(crate::ui::components::task_panel::EditMode::Description);
        return true;
    }

    if key.modifiers == KeyModifiers::ALT && key.code == KeyCode::Char('v') {
        state.task_panel.cycle_view_mode();
        crate::ui::app::logic::emit_status_text(
            state,
            0,
            &format!("View: {}", state.task_panel.view_mode),
        );
        return true;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('j') => {
                state.task_panel.next();
                return true;
            }
            KeyCode::Char('k') => {
                state.task_panel.previous();
                return true;
            }
            KeyCode::Char(' ') => {
                state.task_panel.toggle_status();
                crate::ui::app::logic::emit_status_text(state, 0, "Task status toggled");
                return true;
            }
            KeyCode::Char('s') => {
                state.task_panel.skip_task();
                crate::ui::app::logic::emit_status_text(state, 0, "Task skipped");
                return true;
            }
            KeyCode::Char('n') => {
                state.task_panel.add_new_task();
                crate::ui::app::logic::emit_status_text(state, 0, "New task added");
                return true;
            }
            KeyCode::Delete => {
                state.task_panel.delete_selected();
                crate::ui::app::logic::emit_status_text(state, 0, "Task deleted");
                return true;
            }
            KeyCode::Up => {
                state.task_panel.move_up();
                return true;
            }
            KeyCode::Down => {
                state.task_panel.move_down();
                return true;
            }
            _ => {}
        }
    }

    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Right => {
                state.task_panel.indent();
                return true;
            }
            KeyCode::Left => {
                state.task_panel.outdent();
                return true;
            }
            _ => {}
        }
    }

    false
}

#[cfg(test)]
mod approval_regressions {
    use super::*;
    use crate::runtime::messages::StreamMessage;
    use crate::ui::services::stream::handle_stream_update;

    fn request(id: &str) -> StreamMessage {
        StreamMessage::ToolConfirmationRequest {
            message_id: 7,
            tool_call_id: format!("corr-{id}"),
            originating_tool_call_id: Some(format!("call-{id}")),
            confirmation: crate::types::ToolConfirmation {
                tool_name: "Bash".into(),
                operation_type: crate::types::ConfirmationType::Generic,
                details: crate::types::ConfirmationDetails::Generic {
                    title: format!("Request {id}"),
                    prompt: format!("Approve {id}?"),
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            },
        }
    }

    /// 一次性确认（敏感文件门闸命中）的请求：`presentation.one_shot_only` 为真。
    fn one_shot_request(id: &str) -> StreamMessage {
        let mut message = request(id);
        if let StreamMessage::ToolConfirmationRequest { confirmation, .. } = &mut message {
            confirmation.presentation.one_shot_only = true;
        }
        message
    }

    /// 一次性弹窗按数字键 2 提交的是「拒绝」（Cancel），不是「本会话允许」。
    #[tokio::test]
    async fn one_shot_digit_two_sends_cancel_not_allow_session() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, one_shot_request("a"), &tx)
            .await
            .unwrap();
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.pending_confirmation_choice, 2);
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        match rx.try_recv().expect("decision sent") {
            AgentRequest::ConfirmTool {
                tool_call_id,
                outcome,
                ..
            } => {
                assert_eq!(tool_call_id, "corr-a");
                assert_eq!(outcome, crate::types::ToolConfirmationOutcome::Cancel);
                assert_ne!(outcome, crate::types::ToolConfirmationOutcome::AllowSession);
                assert_ne!(
                    outcome,
                    crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave
                );
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    /// 一次性弹窗里按数字键 3、4 不改变选择；上下键在 1/2 间循环；按 1 提交 ProceedOnce。
    #[tokio::test]
    async fn one_shot_digits_three_four_are_ignored_and_arrows_cycle() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, one_shot_request("a"), &tx)
            .await
            .unwrap();
        assert_eq!(state.pending_confirmation_choice, 1);

        for digit in ['3', '4'] {
            handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Char(digit), KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .unwrap();
            assert_eq!(state.pending_confirmation_choice, 1, "digit {digit}");
        }
        // 向下越过第 2 项回到第 1 项（循环）。
        for _ in 0..2 {
            handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(state.pending_confirmation_choice, 1);
        // 向上越过第 1 项回到第 2 项（循环）。
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.pending_confirmation_choice, 2);
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.pending_confirmation_choice, 1);
        assert!(rx.try_recv().is_err());
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        let AgentRequest::ConfirmTool { outcome, .. } = rx.try_recv().expect("decision sent")
        else {
            panic!("expected approval");
        };
        assert_eq!(outcome, crate::types::ToolConfirmationOutcome::ProceedOnce);
    }

    /// 一次性弹窗按 Esc 提交的是「拒绝」，不会变成第 4 项。
    #[tokio::test]
    async fn one_shot_escape_denies() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, one_shot_request("a"), &tx)
            .await
            .unwrap();
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        let AgentRequest::ConfirmTool { outcome, .. } = rx.try_recv().expect("decision sent")
        else {
            panic!("expected approval");
        };
        assert_eq!(outcome, crate::types::ToolConfirmationOutcome::Cancel);
    }

    /// 非一次性确认的数字键 2 仍发送 AllowSession（原有行为不变）。
    #[tokio::test]
    async fn normal_confirmation_digit_two_still_sends_allow_session() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a"), &tx)
            .await
            .unwrap();
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.pending_confirmation_choice, 2);
        handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        let AgentRequest::ConfirmTool { outcome, .. } = rx.try_recv().expect("decision sent")
        else {
            panic!("expected approval");
        };
        assert_eq!(outcome, crate::types::ToolConfirmationOutcome::AllowSession);
    }

    #[tokio::test]
    async fn failed_approval_submission_preserves_the_card_and_feedback() {
        let mut state = ChatState::test_fixture();
        let (tx, rx) = mpsc::channel(1);
        handle_stream_update(&mut state, request("a"), &tx)
            .await
            .unwrap();
        state.pending_confirmation_choice = 3;
        state.pending_confirmation_feedback = "keep this".to_string();
        state.confirmation_feedback_mode = true;
        drop(rx);
        assert!(handle_tool_approval(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx
        )
        .await
        .is_err());
        assert!(state.is_awaiting_confirmation);
        assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-a"));
        assert_eq!(state.pending_confirmation_choice, 3);
        assert_eq!(state.pending_confirmation_feedback, "keep this");
        assert!(
            state.chat_history[state.pending_confirmation_entry_idx.unwrap()]
                .confirmation
                .as_ref()
                .unwrap()
                .outcome
                .is_none()
        );
    }

    #[tokio::test]
    async fn arrow_selection_submits_the_requested_permission_scope() {
        for (downs, expected) in [
            (1, crate::types::ToolConfirmationOutcome::AllowSession),
            (
                2,
                crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave,
            ),
        ] {
            let mut state = ChatState::test_fixture();
            let (tx, mut rx) = mpsc::channel(4);
            handle_stream_update(&mut state, request("a"), &tx)
                .await
                .unwrap();
            for _ in 0..downs {
                handle_key_event(
                    &mut state,
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    &tx,
                    None,
                )
                .await
                .unwrap();
            }
            assert!(rx.try_recv().is_err());
            handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .unwrap();
            let AgentRequest::ConfirmTool {
                tool_call_id,
                outcome,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected approval");
            };
            assert_eq!(tool_call_id, "corr-a");
            assert_eq!(outcome, expected);
        }
    }

    #[tokio::test]
    async fn queued_requests_preserve_the_selected_scope_and_feedback() {
        for choice in [2, 3] {
            let mut state = ChatState::test_fixture();
            let (tx, mut rx) = mpsc::channel(8);
            handle_stream_update(&mut state, request("a"), &tx)
                .await
                .expect("first request");
            handle_key_event(
                &mut state,
                KeyEvent::new(
                    KeyCode::Char(char::from_digit(choice, 10).expect("choice digit")),
                    KeyModifiers::NONE,
                ),
                &tx,
                None,
            )
            .await
            .expect("select scope");
            handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("feedback mode");
            handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("feedback input");
            handle_stream_update(&mut state, request("b"), &tx)
                .await
                .expect("second request");
            handle_stream_update(&mut state, request("c"), &tx)
                .await
                .expect("third request");
            assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-a"));
            assert_eq!(
                state.pending_confirmation_originating_id.as_deref(),
                Some("call-a")
            );
            assert_eq!(state.pending_confirmation_choice, choice as usize);
            assert!(state.confirmation_feedback_mode);
            assert_eq!(state.pending_confirmation_feedback, "x");
            assert!(
                rx.try_recv().is_err(),
                "selection must not approve anything"
            );
            handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("submit original request");
            let expected = if choice == 2 {
                crate::types::ToolConfirmationOutcome::AllowSession
            } else {
                crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave
            };
            match rx.try_recv().expect("approval sent") {
                AgentRequest::ConfirmTool {
                    tool_call_id,
                    outcome,
                    feedback,
                } => {
                    assert_eq!(tool_call_id, "corr-a");
                    assert_eq!(outcome, expected);
                    assert_eq!(feedback.as_deref(), Some("x"));
                }
                other => panic!("unexpected request: {other:?}"),
            }
            assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-b"));
            state.clear_pending_confirmation();
            assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-c"));
        }
    }
}

/// 通用输入对话框（API Key / Base URL / 重命名）与 provider 多字段表单。
///
/// 由 `modal_input::handle_modal_key` 在栈顶是 [`Modal::InputModal`] 时调用。
pub(crate) async fn handle_input_modal(
    state: &mut ChatState,
    key: KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if !state.is_input_modal_open() {
        return Ok(false);
    }

    // "新增 provider" 表单：字段切换 / 类型切换 / 操作行 由这里接管。Type 字段
    // （下标 0）和操作行都是选项不是文本，普通字符键必须吃掉，否则会灌进
    // 共享的 textarea 里。
    let is_provider_form = matches!(
        state.input_context,
        Some(crate::ui::state::palette::InputContext::ProviderForm)
    );
    if is_provider_form && state.provider_form.model_picker.open {
        handle_provider_model_picker(state, key);
        return Ok(true);
    }
    let form_on_models = is_provider_form
        && !state.provider_form.on_actions
        && state.provider_form.active_field == 4;
    if form_on_models {
        match key.code {
            KeyCode::Enter => {
                crate::ui::services::provider_models::open(state);
                return Ok(true);
            }
            KeyCode::F(5) => {
                crate::ui::services::provider_models::open(state);
                crate::ui::services::provider_models::refresh(state);
                return Ok(true);
            }
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete => return Ok(true),
            _ => {}
        }
    }
    let form_on_type_field = is_provider_form && state.provider_form.active_field == 0;
    let form_on_actions = is_provider_form && state.provider_form.on_actions;

    match key.code {
        KeyCode::Tab | KeyCode::Down if is_provider_form => {
            switch_provider_form_field(state, true);
            return Ok(true);
        }
        KeyCode::BackTab | KeyCode::Up if is_provider_form => {
            switch_provider_form_field(state, false);
            return Ok(true);
        }
        KeyCode::Left if form_on_type_field => {
            state.provider_form.cycle_type(false);
            return Ok(true);
        }
        KeyCode::Right if form_on_type_field => {
            state.provider_form.cycle_type(true);
            return Ok(true);
        }
        // Type 是选项字段，回车不当提交用：确认当前类型并跳到 Name。不然焦点
        // 落在 Type 上时按回车只会去提交一个空表单，报 "Base URL is required."
        KeyCode::Enter if form_on_type_field => {
            switch_provider_form_field(state, true);
            return Ok(true);
        }
        // 操作行：←/→ 在 Back / Save 之间选
        KeyCode::Left | KeyCode::Right if form_on_actions => {
            state.provider_form.action_index = 1 - state.provider_form.action_index;
            return Ok(true);
        }
        // 操作行回车：选中项是 Save 就提交，是 Back 就取消回上一层
        KeyCode::Enter if form_on_actions => {
            if state.provider_form.action_index == 1 {
                state.input_context = Some(crate::ui::state::palette::InputContext::ProviderForm);
                return submit_provider_form(state, agent_tx).await;
            }
            cancel_provider_form(state);
            return Ok(true);
        }
        // Type 字段和操作行不接收自由文本，按键一律吞掉，避免污染共享 textarea
        KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
            if form_on_type_field || form_on_actions =>
        {
            return Ok(true);
        }
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Ok(mut clipboard) = Clipboard::new() {
                if let Ok(text) = clipboard.get_text() {
                    state.modal_textarea.insert_str(&text);
                }
            }
        }
        KeyCode::Esc => {
            // 底层还有模态（如 Plugins 弹窗）时 cancel 只关输入框，回到该模态
            cancel_provider_form(state);
            return Ok(true);
        }
        KeyCode::Enter => {
            state.input_modal_value = collect_modal_input(&state.modal_textarea);

            if let Some(ctx) = state.input_context.take() {
                match ctx {
                    crate::ui::state::palette::InputContext::ContextWindow => {
                        let input = state.input_modal_value.trim().to_string();
                        match crate::core::context_policy::ContextWindowSelection::parse(&input) {
                            Ok(selection) => {
                                state.exit_input_modal();
                                if request_runtime_settings(
                                    state,
                                    None,
                                    Some(selection),
                                    None,
                                    agent_tx,
                                )
                                .await
                                {
                                    state.current_status_line = Some(format!(
                                        "Requesting context window {}…",
                                        selection.display()
                                    ));
                                }
                            }
                            Err(error) => {
                                state.current_status_line =
                                    Some(format!("Invalid context window size: {}.", error));
                            }
                        }
                    }
                    crate::ui::state::palette::InputContext::SubagentModelRole {
                        provider_id,
                        role,
                    } => {
                        let model = state.input_modal_value.trim().to_string();
                        let saved = if model.is_empty() || model.chars().any(char::is_control) {
                            state.current_status_line =
                                Some(i18n::t1("palette.subagent.invalid_model"));
                            false
                        } else {
                            crate::ui::services::subagent_models::save(
                                state,
                                &provider_id,
                                crate::ui::services::subagent_models::SettingsEdit::Role {
                                    role: role.clone(),
                                    model: Some(model),
                                },
                            )
                            .await
                        };
                        if saved {
                            state.exit_input_modal();
                        } else {
                            // 校验/保存失败保持文本与提交上下文，以便修正或重试。
                            if let Some(message) = state.current_status_line.clone() {
                                state.input_modal_prompt = message;
                            }
                            state.input_context =
                                Some(crate::ui::state::palette::InputContext::SubagentModelRole {
                                    provider_id,
                                    role,
                                });
                        }
                    }
                    crate::ui::state::palette::InputContext::ProviderForm => {
                        // 提交校验失败时 submit 不关模态只设 error。context 被
                        // take 走又没还回来的话，show_input_modal 还开着、
                        // 渲染却退化成单字段的通用输入框（还带着别的弹窗残留的
                        // title）。先还回去，失败时表单还在原地。
                        state.input_context =
                            Some(crate::ui::state::palette::InputContext::ProviderForm);
                        return submit_provider_form(state, agent_tx).await;
                    }
                    crate::ui::state::palette::InputContext::MarketplaceSource => {
                        let source = state.input_modal_value.trim().to_string();
                        state.exit_input_modal();

                        if source.is_empty() {
                            state.input_context = None;
                            return Ok(true);
                        }

                        // add_marketplace 需要克隆仓库，可能耗时数秒：后台执行，
                        // 完成后经 StreamMessage::PluginOpResult 回填消息并刷新
                        let cwd = std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."));
                        state.plugin_op_pending = true;
                        state.plugin_message = Some(format!("Adding marketplace {}...", source));
                        let _ = agent_tx
                            .send(AgentRequest::PluginOp {
                                project_root: cwd,
                                op: crate::runtime::messages::PluginOp::AddMarketplace { source },
                            })
                            .await;
                        state.plugin_index = 0;
                        state.input_context = None;
                        return Ok(true);
                    }
                    crate::ui::state::palette::InputContext::AddWorkingDir => {
                        let path = state.input_modal_value.clone();
                        state.exit_input_modal();
                        state.input_context = None;

                        if path.trim().is_empty() {
                            return Ok(true);
                        }

                        match crate::commands::extended::add_working_dir_to_state(state, &path) {
                            Ok(msg) => {
                                state.chat_history.push(
                                    crate::types::ChatEntry::assistant(msg).with_streaming(false),
                                );
                            }
                            Err(e) => {
                                state.chat_history.push(
                                    crate::types::ChatEntry::assistant(e.to_string())
                                        .with_streaming(false),
                                );
                            }
                        }
                        return Ok(true);
                    }
                }
            } else {
                state.exit_input_modal();
            }
        }
        _ => {
            state.modal_textarea.input(key);
        }
    }
    Ok(true)
}
