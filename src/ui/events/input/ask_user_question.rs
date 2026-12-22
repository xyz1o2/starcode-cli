//! AskUserQuestion 的逐题草稿、提交检查和整包应答。
//!
//! 切题只保存草稿，Enter 才确认当前答案；多题或多选进入检查页再发送。
//! 只有运行时成功接收 `ConfirmTool` 后才清理状态，失败保留答案供重试。

use super::*;
use crate::types::{AskUserAnswer, AskUserQuestionItem, ConfirmationDetails};

fn question_data(state: &ChatState) -> Vec<AskUserQuestionItem> {
    state
        .pending_confirmation_entry_idx
        .and_then(|idx| state.chat_history.get(idx))
        .and_then(|entry| entry.confirmation.as_ref())
        .and_then(|conf| match &conf.details {
            ConfirmationDetails::AskUserQuestion { questions } => Some(questions.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn invalidate_cache(state: &mut ChatState) {
    if let Some(idx) = state.pending_confirmation_entry_idx {
        state.rendered_cache.remove(&idx);
        state.virtual_list.mark_dirty(idx);
    }
}

fn save_draft(state: &mut ChatState, count: usize) {
    if state.pending_question_index >= count {
        return;
    }
    state
        .pending_question_drafts
        .resize_with(count, || (0, Vec::new(), String::new(), false));
    state.pending_question_drafts[state.pending_question_index] = (
        state.pending_confirmation_choice,
        state.pending_question_selections.clone(),
        state.pending_other_input.clone(),
        state.pending_question_other_focused,
    );
}

fn go_to_question(state: &mut ChatState, target: usize, count: usize) {
    save_draft(state, count);
    state.pending_question_index = target.min(count);
    let (choice, selected, input, focused) = state
        .pending_question_drafts
        .get(state.pending_question_index)
        .cloned()
        .unwrap_or_default();
    state.pending_confirmation_choice = choice;
    state.pending_question_selections = selected;
    state.pending_other_input = input;
    state.pending_question_other_focused = focused;
    state.pending_question_scroll = 0;
    invalidate_cache(state);
}

/// 编辑过的答案必须重新确认，不能把检查页的旧值当作新答案提交。
fn answer_changed(state: &mut ChatState, question: &str) {
    state
        .pending_question_answers
        .retain(|answer| answer.question != question);
    state.pending_question_scroll = 0;
    invalidate_cache(state);
}

fn toggle_selection(state: &mut ChatState, index: usize) {
    if let Some(pos) = state
        .pending_question_selections
        .iter()
        .position(|&selected| selected == index)
    {
        state.pending_question_selections.remove(pos);
    } else {
        state.pending_question_selections.push(index);
    }
}

/// Tab 切题、Enter 确认、检查页整包提交；Esc 在所有页面均整体取消。
pub(super) async fn handle_ask_user_question_input(
    key: KeyEvent,
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    tool_call_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // 先处理取消，即使收到非法空题包也不能把用户困在等待态。
    if key.code == KeyCode::Esc {
        agent_tx
            .send(AgentRequest::ConfirmTool {
                tool_call_id: tool_call_id.to_string(),
                outcome: crate::types::ToolConfirmationOutcome::Cancel,
                feedback: None,
            })
            .await?;
        set_outcome(
            state,
            crate::core::i18n::t1("ui.question.cancelled"),
            crate::types::ConfirmationOutcomeState::Cancelled,
        );
        state.clear_pending_confirmation();
        return Ok(());
    }

    let questions = question_data(state);
    let count = questions.len();
    if count == 0 {
        return Ok(());
    }
    let index = state.pending_question_index.min(count);
    match key.code {
        KeyCode::PageUp => {
            state.pending_question_scroll = state.pending_question_scroll.saturating_sub(5);
            invalidate_cache(state);
            return Ok(());
        }
        KeyCode::PageDown => {
            state.pending_question_scroll = state.pending_question_scroll.saturating_add(5);
            invalidate_cache(state);
            return Ok(());
        }
        KeyCode::Tab | KeyCode::BackTab => {
            let backwards =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            let target = if backwards {
                if index == 0 {
                    count
                } else {
                    index - 1
                }
            } else {
                (index + 1) % (count + 1)
            };
            go_to_question(state, target, count);
            return Ok(());
        }
        KeyCode::Left | KeyCode::Right if !state.pending_question_other_focused => {
            let target = if key.code == KeyCode::Left {
                if index == 0 {
                    count
                } else {
                    index - 1
                }
            } else {
                (index + 1) % (count + 1)
            };
            go_to_question(state, target, count);
            return Ok(());
        }
        _ => {}
    }
    if index == count {
        if key.code == KeyCode::Enter {
            submit_answers(state, agent_tx, tool_call_id, &questions).await?;
        }
        return Ok(());
    }
    let question = &questions[index];
    let other = question.options.len();
    state.pending_confirmation_choice = state.pending_confirmation_choice.min(other);

    if state.pending_question_other_focused {
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                state.pending_question_other_focused = false;
                invalidate_cache(state);
            }
            KeyCode::Enter => {
                submit_current_question(state, agent_tx, tool_call_id, &questions).await?;
            }
            KeyCode::Backspace => {
                state.pending_other_input.pop();
                answer_changed(state, &question.question);
            }
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                state.pending_other_input.push(ch);
                answer_changed(state, &question.question);
            }
            _ => {}
        }
        return Ok(());
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            state.pending_confirmation_choice = if state.pending_confirmation_choice == 0 {
                other
            } else {
                state.pending_confirmation_choice - 1
            };
            if question.multi_select {
                state.pending_question_scroll = 0;
                invalidate_cache(state);
            } else {
                answer_changed(state, &question.question);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.pending_confirmation_choice =
                (state.pending_confirmation_choice + 1) % (other + 1);
            if question.multi_select {
                state.pending_question_scroll = 0;
                invalidate_cache(state);
            } else {
                answer_changed(state, &question.question);
            }
        }
        KeyCode::Char(ch) if ch.is_ascii_digit() && key.modifiers.is_empty() => {
            let digit = ch.to_digit(10).unwrap_or(0) as usize;
            if digit > 0 && digit <= other + 1 {
                let selected = digit - 1;
                state.pending_confirmation_choice = selected;
                if selected == other {
                    state.pending_question_other_focused = true;
                    if !question.multi_select {
                        answer_changed(state, &question.question);
                    }
                } else if question.multi_select {
                    toggle_selection(state, selected);
                    answer_changed(state, &question.question);
                } else {
                    answer_changed(state, &question.question);
                    submit_current_question(state, agent_tx, tool_call_id, &questions).await?;
                }
                invalidate_cache(state);
            }
        }
        KeyCode::Char(' ') if question.multi_select => {
            if state.pending_confirmation_choice < other {
                toggle_selection(state, state.pending_confirmation_choice);
                answer_changed(state, &question.question);
            }
        }
        KeyCode::Enter => {
            if state.pending_confirmation_choice == other {
                state.pending_question_other_focused = true;
                invalidate_cache(state);
            } else {
                submit_current_question(state, agent_tx, tool_call_id, &questions).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

async fn submit_current_question(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    tool_call_id: &str,
    questions: &[AskUserQuestionItem],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(question) = questions.get(state.pending_question_index) else {
        return Ok(());
    };
    let selected = if question.multi_select {
        let mut indices = state.pending_question_selections.clone();
        indices.sort_unstable();
        indices.dedup();
        indices
            .into_iter()
            .filter_map(|idx| question.options.get(idx).map(|option| option.label.clone()))
            .collect::<Vec<_>>()
    } else {
        question
            .options
            .get(state.pending_confirmation_choice)
            .map(|option| option.label.clone())
            .into_iter()
            .collect()
    };
    // 单选自由文本与预定义选项互斥；保留的 Other 草稿不随别的选项偷偷发送。
    let text_input = ((question.multi_select
        || state.pending_confirmation_choice == question.options.len())
        && !state.pending_other_input.trim().is_empty())
    .then(|| state.pending_other_input.trim().to_string());
    if selected.is_empty() && text_input.is_none() {
        return Ok(());
    }
    state
        .pending_question_answers
        .retain(|answer| answer.question != question.question);
    state.pending_question_answers.push(AskUserAnswer {
        question: question.question.clone(),
        selected,
        text_input,
    });
    save_draft(state, questions.len());
    if questions.len() == 1 && !question.multi_select && question.installation.is_none() {
        // 快捷单选失败时仍停留在原题，可直接重试 Enter。
        submit_answers(state, agent_tx, tool_call_id, questions).await?;
    } else {
        go_to_question(state, state.pending_question_index + 1, questions.len());
    }
    Ok(())
}

fn set_outcome(
    state: &mut ChatState,
    summary: String,
    outcome_state: crate::types::ConfirmationOutcomeState,
) {
    if let Some(conf) = state
        .pending_confirmation_entry_idx
        .and_then(|idx| state.chat_history.get_mut(idx))
        .and_then(|entry| entry.confirmation.as_mut())
    {
        conf.outcome = Some(summary);
        conf.outcome_state = outcome_state;
    }
    invalidate_cache(state);
}

async fn submit_answers(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    tool_call_id: &str,
    questions: &[AskUserQuestionItem],
) -> Result<(), Box<dyn std::error::Error>> {
    // 顺序由原始问题决定，不依赖用户回看的顺序；漏答时回到第一道未确认题。
    let mut answers = Vec::with_capacity(questions.len());
    for (index, question) in questions.iter().enumerate() {
        let Some(answer) = state.pending_question_answers.iter().find(|answer| {
            answer.question == question.question
                && (!answer.selected.is_empty()
                    || answer
                        .text_input
                        .as_ref()
                        .is_some_and(|text| !text.trim().is_empty()))
        }) else {
            go_to_question(state, index, questions.len());
            return Ok(());
        };
        answers.push(answer.clone());
    }
    let summary = answers
        .iter()
        .map(|answer| {
            let mut parts = answer.selected.clone();
            if let Some(text) = &answer.text_input {
                parts.push(text.clone());
            }
            format!("{} → {}", answer.question, parts.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ");
    agent_tx
        .send(AgentRequest::ConfirmTool {
            tool_call_id: tool_call_id.to_string(),
            outcome: crate::types::ToolConfirmationOutcome::UserAnswers { answers },
            feedback: None,
        })
        .await?;
    set_outcome(
        state,
        summary,
        crate::types::ConfirmationOutcomeState::Answered,
    );
    state.clear_pending_confirmation();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::messages::StreamMessage;
    use crate::ui::services::stream::handle_stream_update;

    fn request(id: &str, multi: &[bool]) -> StreamMessage {
        StreamMessage::ToolConfirmationRequest {
            message_id: 7,
            tool_call_id: format!("corr-{id}"),
            originating_tool_call_id: Some(format!("call-{id}")),
            confirmation: crate::types::ToolConfirmation {
                tool_name: "AskUserQuestion".into(),
                operation_type: crate::types::ConfirmationType::AskUserQuestion,
                details: ConfirmationDetails::AskUserQuestion {
                    questions: multi
                        .iter()
                        .enumerate()
                        .map(|(index, &multi_select)| AskUserQuestionItem {
                            question: format!("Question {index}"),
                            header: Some(format!("Q{}", index + 1)),
                            options: vec![
                                crate::types::AskUserQuestionOption {
                                    label: "A".into(),
                                    description: "First".into(),
                                    preview: None,
                                },
                                crate::types::AskUserQuestionOption {
                                    label: "B".into(),
                                    description: "Second".into(),
                                    preview: None,
                                },
                            ],
                            multi_select,
                            installation: None,
                        })
                        .collect(),
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            },
        }
    }

    async fn press(state: &mut ChatState, tx: &mpsc::Sender<AgentRequest>, code: KeyCode) {
        handle_key_event(state, KeyEvent::new(code, KeyModifiers::NONE), tx, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ask_user_question_navigation_preserves_per_question_drafts_and_mode() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a", &[true, false]), &tx)
            .await
            .unwrap();
        let mode = state.approval_mode.clone();
        press(&mut state, &tx, KeyCode::Char(' ')).await;
        press(&mut state, &tx, KeyCode::Char('3')).await;
        press(&mut state, &tx, KeyCode::Char('中')).await;
        press(&mut state, &tx, KeyCode::Tab).await;
        assert_eq!(state.pending_question_index, 1);
        assert!(state.pending_other_input.is_empty());
        press(&mut state, &tx, KeyCode::BackTab).await;
        assert_eq!(state.approval_mode, mode);
        assert_eq!(state.pending_question_index, 0);
        assert_eq!(state.pending_question_selections, vec![0]);
        assert_eq!(state.pending_other_input, "中");
        assert!(state.pending_question_other_focused);
        assert!(state.pending_question_answers.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn ask_user_question_review_rejects_missing_answers_and_replaces_edits() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a", &[false, false]), &tx)
            .await
            .unwrap();
        press(&mut state, &tx, KeyCode::Tab).await;
        press(&mut state, &tx, KeyCode::Enter).await; // Q2 -> review, Q1 unanswered
        assert_eq!(state.pending_question_index, 2);
        assert!(rx.try_recv().is_err());
        press(&mut state, &tx, KeyCode::Enter).await;
        assert_eq!(state.pending_question_index, 0);
        press(&mut state, &tx, KeyCode::Char('2')).await;
        press(&mut state, &tx, KeyCode::BackTab).await;
        press(&mut state, &tx, KeyCode::Char('1')).await; // replace Q1, not append
        assert_eq!(state.pending_question_answers.len(), 2);
        press(&mut state, &tx, KeyCode::Tab).await;
        press(&mut state, &tx, KeyCode::Enter).await;
        let AgentRequest::ConfirmTool {
            tool_call_id,
            outcome: crate::types::ToolConfirmationOutcome::UserAnswers { answers },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected answers");
        };
        assert_eq!(tool_call_id, "corr-a");
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].question, "Question 0");
        assert_eq!(answers[0].selected, vec!["A"]);
        assert_eq!(answers[1].question, "Question 1");
        assert!(!state.is_awaiting_confirmation);
    }

    #[tokio::test]
    async fn ask_user_question_multiselect_requires_review_and_nonempty_answer() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a", &[true]), &tx)
            .await
            .unwrap();
        press(&mut state, &tx, KeyCode::Enter).await;
        assert_eq!(state.pending_question_index, 0);
        press(&mut state, &tx, KeyCode::Char('2')).await;
        press(&mut state, &tx, KeyCode::Char(' ')).await; // toggle B off
        press(&mut state, &tx, KeyCode::Char('1')).await;
        press(&mut state, &tx, KeyCode::Char('2')).await;
        press(&mut state, &tx, KeyCode::Enter).await;
        assert_eq!(state.pending_question_index, 1);
        assert!(rx.try_recv().is_err());
        press(&mut state, &tx, KeyCode::Enter).await;
        let AgentRequest::ConfirmTool {
            outcome: crate::types::ToolConfirmationOutcome::UserAnswers { answers },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected answers");
        };
        assert_eq!(answers[0].selected, vec!["A", "B"]);
    }

    #[tokio::test]
    async fn ask_user_question_single_select_does_not_send_stale_other_text() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a", &[false]), &tx)
            .await
            .unwrap();
        press(&mut state, &tx, KeyCode::Char('3')).await;
        press(&mut state, &tx, KeyCode::Char('x')).await;
        press(&mut state, &tx, KeyCode::Up).await;
        press(&mut state, &tx, KeyCode::Char('2')).await;
        let AgentRequest::ConfirmTool {
            outcome: crate::types::ToolConfirmationOutcome::UserAnswers { answers },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected answers");
        };
        assert_eq!(answers[0].selected, vec!["B"]);
        assert_eq!(answers[0].text_input, None);
    }

    #[tokio::test]
    async fn ask_user_question_failed_submit_and_cancel_preserve_card_for_retry() {
        let mut state = ChatState::test_fixture();
        let (tx, rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a", &[false]), &tx)
            .await
            .unwrap();
        drop(rx);
        for code in [KeyCode::Enter, KeyCode::Esc] {
            assert!(handle_key_event(
                &mut state,
                KeyEvent::new(code, KeyModifiers::NONE),
                &tx,
                None
            )
            .await
            .is_err());
            assert!(state.is_awaiting_confirmation);
            assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-a"));
            assert!(
                state.chat_history[state.pending_confirmation_entry_idx.unwrap()]
                    .confirmation
                    .as_ref()
                    .unwrap()
                    .outcome
                    .is_none()
            );
            assert_eq!(state.pending_question_answers.len(), 1);
        }
        let (retry_tx, mut retry_rx) = mpsc::channel(1);
        press(&mut state, &retry_tx, KeyCode::Enter).await;
        assert!(matches!(
            retry_rx.try_recv().unwrap(),
            AgentRequest::ConfirmTool {
                outcome: crate::types::ToolConfirmationOutcome::UserAnswers { .. },
                ..
            }
        ));
        assert!(!state.is_awaiting_confirmation);
    }

    #[tokio::test]
    async fn ask_user_question_cancel_resets_drafts_before_next_queued_question() {
        let mut state = ChatState::test_fixture();
        let (tx, mut rx) = mpsc::channel(8);
        handle_stream_update(&mut state, request("a", &[false, false]), &tx)
            .await
            .unwrap();
        press(&mut state, &tx, KeyCode::Char('3')).await;
        press(&mut state, &tx, KeyCode::Char('x')).await;
        press(&mut state, &tx, KeyCode::Tab).await;
        press(&mut state, &tx, KeyCode::PageDown).await;
        handle_stream_update(&mut state, request("b", &[false]), &tx)
            .await
            .unwrap();
        press(&mut state, &tx, KeyCode::Esc).await;
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentRequest::ConfirmTool {
                outcome: crate::types::ToolConfirmationOutcome::Cancel,
                ..
            }
        ));
        assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-b"));
        assert!(state.pending_question_drafts.is_empty());
        assert!(state.pending_other_input.is_empty());
        assert!(state.pending_question_answers.is_empty());
        assert_eq!(state.pending_question_index, 0);
        assert_eq!(state.pending_question_scroll, 0);
    }
}
